//! Read-only stage-table inspection of a resolved DX equipment spec.
//!
//! [`HvacStageTable`] is the composition-resolved view of a direct-expansion
//! equipment spec: the rating-derived stage ladder, the resolved curve set,
//! the speed-control mode, and the cycling coefficient. The dwelling
//! surfaces it before a build (on the blueprint builder and the frozen
//! blueprint) and after autosizing (on the built dwelling), so a caller can
//! inspect what the defaults store and the resolver produced without
//! reaching into the raw parameter bag.
//!
//! The extraction reads the same parameter vocabulary
//! [`resolve_dx_spec_with_defaults`](crate::resolve_dx_spec_with_defaults)
//! and the HPXML resolver write, so the pre-build and post-autosize surfaces
//! cannot disagree about the ladder, the curves, or the mode. When the
//! resolution attached no stage table to a mini-split, the extraction
//! derives the runtime equipment's shared fallback ladder rather than
//! reporting an absent one.

use hares_equipment::hvac::SpeedControlMode;
use hares_equipment::hvac::heat_pump::mini_split_fallback_capacity_ratios;
use hares_equipment::{ConfigPayload, EquipmentConfig, HvacCurveSetConfig};
use hares_types::HaresError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::hpxml::resolve_hvac::{
    DxAxis, extract_stage_values, is_mini_split_spec, measured_capacity_table_is_authoritative,
    speed_control_mode_from_params,
};
use crate::hvac_rating::HvacRating;

/// The resolved stage table of one DX equipment spec.
///
/// The field names mirror the inspection surface the Python bindings expose.
/// The fields the published mapping marks optional are omitted from the
/// serialized form when absent; `stage_capacities_w`, `stage_eirs` and
/// `autosize` always serialize, matching the mapping's required keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HvacStageTable {
    /// The absolute per-stage capacities in watts. `None` while the capacity is
    /// still deferred to autosizing. A resolved single-speed scalar is a
    /// one-entry ladder. Always serialized (as `null` when absent), matching
    /// the published inspection mapping.
    #[serde(default)]
    pub stage_capacities_w: Option<Vec<f64>>,
    /// The per-stage capacity ratios the rating resolved, relative to the
    /// unit's rated capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_capacity_ratios: Option<Vec<f64>>,
    /// The per-stage energy input ratios, empty when the unit carries no
    /// explicit ladder.
    #[serde(default)]
    pub stage_eirs: Vec<f64>,
    /// The per-stage sensible heat ratios, cooling equipment only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_shrs: Option<Vec<f64>>,
    /// The resolved typed curve set, when the unit carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<HvacCurveSetConfig>,
    /// The declared speed-control mode, when the caller stated one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_control_mode: Option<SpeedControlMode>,
    /// The ISO 16358-1 cycling degradation coefficient, when a fixed-speed
    /// `CSPF` rating set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_cd: Option<f64>,
    /// The caller-declared rating, when the spec carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<HvacRating>,
    /// Whether the unit's capacity was deferred to autosizing. `true` on the
    /// pre-build surface while [`Self::stage_capacities_w`] is `None`, and
    /// still `true` after a build whose autosizing filled the ladder.
    pub autosize: bool,
}

impl HvacStageTable {
    /// Extract the stage table from a resolved DX spec, deriving `autosize`
    /// from the spec's own flag. Returns `Ok(None)` for a spec the
    /// composition-time resolver does not own.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Equipment`] if the spec carries a malformed
    /// `curves` or `rating` payload.
    pub fn from_spec(spec: &crate::EquipmentSpec) -> Result<Option<Self>, HaresError> {
        let autosize = declares_autosize(spec);
        let Some(mut table) = Self::from_spec_with_autosize(spec, autosize)? else {
            return Ok(None);
        };
        if autosize {
            // A scalar capacity may remain beside the deferral flag (the
            // Python constructor permits that shape), but autosizing will
            // overwrite it. It is not a resolved pre-build absolute ladder.
            table.stage_capacities_w = None;
        }
        Ok(Some(table))
    }

    /// Extract the stage table from a resolved DX spec with `autosize`
    /// supplied by the caller.
    ///
    /// The built dwelling retains the flag its blueprint spec declared
    /// before autosizing removed it, so its post-autosize table still
    /// reports that the capacity was deferred.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Equipment`] if the spec carries a malformed
    /// `curves` or `rating` payload.
    pub fn from_spec_with_autosize(
        spec: &crate::EquipmentSpec,
        autosize: bool,
    ) -> Result<Option<Self>, HaresError> {
        let Some(axis) = DxAxis::for_equipment(&spec.name) else {
            return Ok(None);
        };
        let display = spec.instance_name.as_deref().unwrap_or(&spec.name);
        let params = &spec.parameters;
        let stage_capacity_ratios = extract_stage_values(params, axis.stage_ratio_key())
            .or_else(|| fallback_stage_capacity_ratios(spec, axis));
        let stage_eirs = extract_stage_values(params, axis.stage_eir_key()).unwrap_or_default();
        let stage_shrs = (!axis.is_heating())
            .then(|| extract_stage_values(params, "shr"))
            .flatten();
        // The same absolute-ladder reconstruction the typed-config builders
        // run, so an autosized rebuild's ladder matches an up-front resolve
        // bit for bit (`ratio * rated`, the resolver's own multiplication).
        let rated_capacity_w = params.get(axis.capacity_key()).and_then(Value::as_f64);
        let absolute = extract_stage_values(params, axis.stage_capacity_key());
        // A one-capacity mini-split heater is not a complete measured ladder:
        // the runtime expands `stage_heating_capacities_w[0]` into the fallback
        // ladder, so use that same stage-zero base here rather than the scalar.
        let expand_single_capacity = absolute.is_some()
            && !measured_capacity_table_is_authoritative(params, axis)
            && stage_capacity_ratios.is_some();
        let expansion_base_w = if expand_single_capacity {
            absolute
                .as_ref()
                .and_then(|stages| stages.first().copied())
                .or(rated_capacity_w)
        } else {
            rated_capacity_w
        };
        let mut stage_capacities_w = if expand_single_capacity {
            None
        } else {
            absolute
        }
        .or_else(|| {
            stage_capacity_ratios
                .as_ref()
                .zip(expansion_base_w)
                .map(|(ratios, base)| ratios.iter().map(|ratio| ratio * base).collect())
        });
        if stage_capacities_w.is_none() && !is_mini_split_spec(spec) {
            // Every non-mini-split runtime falls back to its scalar capacity
            // when no measured or rating-derived ladder exists, even if a
            // caller left a contradictory legacy speed count beside it.
            stage_capacities_w = rated_capacity_w.map(|capacity| vec![capacity]);
        }
        let curves = curves_from_params(params, display)?;
        let speed_control_mode = speed_control_mode_from_params(params, axis.is_heating());
        let plf_cd = params.get("plf_cd").and_then(Value::as_f64);
        let rating = rating_from_params(params, display)?;
        Ok(Some(Self {
            stage_capacities_w,
            stage_capacity_ratios,
            stage_eirs,
            stage_shrs,
            curves,
            speed_control_mode,
            plf_cd,
            rating,
            autosize,
        }))
    }

    /// Extract the stage table from a resolved DX spec overlaid with its
    /// effective post-override [`EquipmentConfig`].
    ///
    /// Dwelling assembly applies dwelling-level overrides into a merged
    /// `EquipmentConfig` without mutating the blueprint's `EquipmentSpec`.
    /// Overlaying the typed fields that changed in `effective_config` keeps
    /// the built dwelling's stage table aligned with the curves, stage
    /// ladders, cycling coefficient, and speed-control mode the unit runs.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Equipment`] if either the spec or the effective
    /// config carries a malformed `curves` or `rating` payload.
    pub fn from_spec_and_effective_config(
        spec: &crate::EquipmentSpec,
        effective_config: &EquipmentConfig,
        autosize: bool,
    ) -> Result<Option<Self>, HaresError> {
        let Some(axis) = DxAxis::for_equipment(&spec.name) else {
            return Ok(None);
        };
        let ConfigPayload::Typed {
            data: Value::Object(merged),
            ..
        } = &effective_config.payload
        else {
            return Self::from_spec_with_autosize(spec, autosize);
        };
        let base = spec
            .typed_config
            .as_ref()
            .and_then(|cfg| match &cfg.payload {
                ConfigPayload::Typed {
                    data: Value::Object(map),
                    ..
                } => Some(map),
                _ => None,
            });
        if base == Some(merged) {
            return Self::from_spec_with_autosize(spec, autosize);
        }

        let mut effective_spec = spec.clone();
        overlay_effective_dx_fields(&mut effective_spec, axis, base, merged);
        Self::from_spec_with_autosize(&effective_spec, autosize)
    }
}

/// Apply typed DX fields that changed in `merged` (relative to `base`) onto
/// `spec.parameters` so [`HvacStageTable::from_spec_with_autosize`] reads the
/// exact effective configuration the runtime equipment receives.
fn overlay_effective_dx_fields(
    spec: &mut crate::EquipmentSpec,
    axis: DxAxis,
    base: Option<&Map<String, Value>>,
    merged: &Map<String, Value>,
) {
    let field_changed = |key: &str| -> bool {
        match base {
            Some(base_map) => merged.get(key) != base_map.get(key),
            None => merged.contains_key(key),
        }
    };

    for key in [
        "curves",
        "plf_cd",
        "speed_control_mode",
        "min_compressor_fraction",
        "system_type",
        "is_mini_split",
    ] {
        if field_changed(key) {
            match merged.get(key) {
                Some(value) if !value.is_null() => {
                    spec.parameters.insert(key.to_string(), value.clone());
                }
                _ => {
                    spec.parameters.remove(key);
                }
            }
        }
    }

    let standalone_ac = matches!(spec.name.as_str(), "Air Conditioner" | "Room AC");
    let typed_capacity_key = if standalone_ac {
        "capacity_w"
    } else {
        axis.capacity_key()
    };
    if field_changed(typed_capacity_key) {
        match merged.get(typed_capacity_key) {
            Some(value) if !value.is_null() => {
                spec.parameters
                    .insert(axis.capacity_key().to_string(), value.clone());
            }
            _ => {
                spec.parameters.remove(axis.capacity_key());
            }
        }
    }

    let (typed_caps_key, typed_eirs_key) = match (axis, standalone_ac) {
        (DxAxis::Cooling, true) => ("stage_capacities_w", "stage_eirs"),
        (DxAxis::Cooling, false) => ("stage_cooling_capacities_w", "stage_cooling_eirs"),
        (DxAxis::Heating, _) => ("stage_heating_capacities_w", "stage_heating_eirs"),
    };
    if field_changed(typed_caps_key) {
        remove_indexed_keys(&mut spec.parameters, axis.stage_capacity_key());
        remove_indexed_keys(&mut spec.parameters, axis.stage_ratio_key());
        insert_indexed_array(
            &mut spec.parameters,
            axis.stage_capacity_key(),
            merged.get(typed_caps_key),
        );
    }
    if field_changed(typed_eirs_key) {
        remove_indexed_keys(&mut spec.parameters, axis.stage_eir_key());
        insert_indexed_array(
            &mut spec.parameters,
            axis.stage_eir_key(),
            merged.get(typed_eirs_key),
        );
    }
    if !axis.is_heating() && field_changed("stage_shrs") {
        remove_indexed_keys(&mut spec.parameters, "shr");
        insert_indexed_array(&mut spec.parameters, "shr", merged.get("stage_shrs"));
    }
}

fn remove_indexed_keys(params: &mut Map<String, Value>, prefix: &str) {
    let prefix_with_sep = format!("{prefix}_");
    params.retain(|key, _| {
        !key.strip_prefix(&prefix_with_sep)
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
    });
}

fn insert_indexed_array(params: &mut Map<String, Value>, prefix: &str, value: Option<&Value>) {
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    for (index, item) in items.iter().enumerate() {
        if item.as_f64().is_some() {
            params.insert(format!("{prefix}_{index}"), item.clone());
        }
    }
}

/// Whether a DX spec declares its capacity deferred to autosizing.
///
/// The flag is present only before the build's autosizing runs; the built
/// dwelling captures it from the blueprint spec so its table can still
/// report the deferral.
#[must_use]
pub fn declares_autosize(spec: &crate::EquipmentSpec) -> bool {
    DxAxis::for_equipment(&spec.name).is_some_and(|axis| {
        spec.parameters
            .get(axis.autosize_key())
            .and_then(Value::as_bool)
            == Some(true)
    })
}

/// The mini-split fallback capacity ratios the runtime equipment builds when
/// the resolution attached no stage table, or `None` for a spec the fallback
/// does not cover.
///
/// A mini-split whose rating kind has no stage-table match expands its rated
/// capacity through [`mini_split_fallback_capacity_ratios`]. The inspection
/// surface reads the same shared ladder, so the reported ratios and absolute
/// capacities match the assembled unit. Every other class keeps its single
/// scalar stage.
fn fallback_stage_capacity_ratios(spec: &crate::EquipmentSpec, axis: DxAxis) -> Option<Vec<f64>> {
    let params = &spec.parameters;
    if !is_mini_split_spec(spec) {
        return None;
    }
    // A measured table with two or more stages is authoritative on both axes,
    // and every measured cooling table is authoritative. A one-capacity
    // mini-split heater is different: its runtime expands that rated capacity
    // into this same fallback ladder, so inspection must expand it too.
    if measured_capacity_table_is_authoritative(params, axis) {
        return None;
    }
    let declared_stage_count = speed_control_mode_from_params(params, axis.is_heating())
        .and_then(SpeedControlMode::declared_stage_count);
    let min_compressor_fraction = params
        .get("min_compressor_fraction")
        .and_then(Value::as_f64);
    Some(mini_split_fallback_capacity_ratios(
        axis.is_heating(),
        declared_stage_count,
        min_compressor_fraction,
    ))
}

/// The resolved typed curve set the resolver wrote, when the unit carries
/// one.
///
/// The payload is deserialized strictly: a malformed object fails closed with
/// a structured error rather than panicking or silently dropping the curves.
fn curves_from_params(
    params: &Map<String, Value>,
    display: &str,
) -> Result<Option<HvacCurveSetConfig>, HaresError> {
    let Some(value) = params.get("curves") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{display}': invalid 'curves' payload: {err}"
            ))
        })
}

/// The caller-declared rating, when the spec carried one. Fails closed with a
/// structured error on a malformed payload.
fn rating_from_params(
    params: &Map<String, Value>,
    display: &str,
) -> Result<Option<HvacRating>, HaresError> {
    let Some(value) = params.get("rating") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{display}': invalid 'rating' payload: {err}"
            ))
        })
}

/// Extract the read-only multi-head stage summary from a resolved
/// `Multi Head Mini Split` spec, or `None` for any other equipment class.
///
/// A concrete typed config summarizes its resolved axes and heads; a spec
/// still pending autosize summarizes the resolved ratio ladder with
/// `autosize` set on each pending axis, `rated_capacity_w = 0.0` and
/// `rated_eir = None` on a pending outdoor axis, empty `stage_capacities_w`
/// with populated `capacity_ratios`, and `0.0` placeholder head capacities
/// where the build has not sized them yet.
///
/// # Errors
///
/// Returns [`HaresError::Equipment`] when a composite spec's typed payload or
/// raw parameters are malformed.
pub fn multi_head_stage_table_from_spec(
    spec: &crate::EquipmentSpec,
) -> Result<Option<hares_equipment::MultiHeadStageTable>, HaresError> {
    use crate::hpxml::multi_head::{
        MULTI_HEAD_MINI_SPLIT_NAME, RawOutdoorAxis, raw_axis_from_value, raw_heads_from_params,
    };
    use hares_equipment::{
        MultiHeadHeadSummary, MultiHeadOutdoorAxisSummary, MultiHeadOutdoorModelKind,
        MultiHeadStageTable, OutdoorPerformanceModel,
    };
    if spec.name != MULTI_HEAD_MINI_SPLIT_NAME {
        return Ok(None);
    }
    if let Some(config) = spec.typed_config.as_ref() {
        return multi_head_stage_table_from_effective_config(spec, config);
    }
    let (autosize_heating, autosize_cooling) = composed_multi_head_autosize(spec);
    let raw_heads = raw_heads_from_params(&spec.parameters).map_err(|err| {
        HaresError::Equipment(format!(
            "equipment '{}': invalid Multi Head Mini Split heads: {err}",
            spec.effective_instance_name()
        ))
    })?;
    let heads = raw_heads
        .iter()
        .map(|head| MultiHeadHeadSummary {
            head_id: head.head_id.clone(),
            zone_key: head.zone_key.clone(),
            heating_capacity_w: head.heating_capacity_w.unwrap_or(0.0),
            cooling_capacity_w: head.cooling_capacity_w.unwrap_or(0.0),
            rated_shr: head.rated_shr,
            fan_power_w: head.fan_power_w,
            priority: head.priority,
        })
        .collect();
    let axis_summary = |key: &str,
                        autosize: bool|
     -> Result<MultiHeadOutdoorAxisSummary, HaresError> {
        let value = spec.parameters.get(key).ok_or_else(|| {
            HaresError::Equipment(format!(
                "equipment '{}': Multi Head Mini Split is missing its {key} outdoor axis",
                spec.effective_instance_name()
            ))
        })?;
        let raw =
            raw_axis_from_value(value, &format!("Multi Head Mini Split {key}")).map_err(|err| {
                HaresError::Equipment(format!(
                    "equipment '{}': {err}",
                    spec.effective_instance_name()
                ))
            })?;
        match raw {
            RawOutdoorAxis::VrfSysCurve(config) => Ok(hares_equipment::axis_summary(
                &OutdoorPerformanceModel::VrfSysCurve(config),
                autosize,
            )),
            RawOutdoorAxis::MultispeedStages(raw) => {
                if let Some(capacities) = raw.stage_capacities_w.clone() {
                    let model = hares_equipment::MultispeedOutdoorAxisConfig {
                        stage_capacities_w: capacities,
                        stage_eirs: raw.stage_eirs,
                        speed_control_mode: raw.speed_control_mode,
                        plf_cd: raw.plf_cd,
                        min_plr: raw.min_plr,
                        curves: raw.curves,
                    };
                    return Ok(hares_equipment::axis_summary(
                        &OutdoorPerformanceModel::MultispeedStages(model),
                        autosize,
                    ));
                }
                let ratios = raw.stage_capacity_ratios.unwrap_or_default();
                let top = ratios.last().copied().unwrap_or(0.0);
                let capacity_ratios = ratios
                    .iter()
                    .map(|ratio| if top > 0.0 { ratio / top } else { 0.0 })
                    .collect();
                Ok(MultiHeadOutdoorAxisSummary {
                    model: MultiHeadOutdoorModelKind::MultispeedStages,
                    rated_capacity_w: 0.0,
                    rated_eir: None,
                    stage_capacities_w: Vec::new(),
                    capacity_ratios,
                    stage_eirs: raw.stage_eirs,
                    speed_control_mode: Some(raw.speed_control_mode),
                    curve_summary: None,
                    autosize: true,
                })
            }
            RawOutdoorAxis::Rating(_) => Err(HaresError::Equipment(format!(
                "equipment '{}': {key} axis still declares an unresolved rating",
                spec.effective_instance_name()
            ))),
        }
    };
    let cooling = axis_summary("cooling", autosize_cooling)?;
    let heating = axis_summary("heating", autosize_heating)?;
    Ok(Some(MultiHeadStageTable {
        cooling,
        heating,
        heads,
    }))
}

/// Extract the multi-head stage summary from a spec's effective merged config.
///
/// # Errors
///
/// Returns [`HaresError::Equipment`] when the effective config is not a valid
/// typed `Multi Head Mini Split` payload.
pub fn multi_head_stage_table_from_effective_config(
    spec: &crate::EquipmentSpec,
    effective_config: &EquipmentConfig,
) -> Result<Option<hares_equipment::MultiHeadStageTable>, HaresError> {
    use crate::hpxml::multi_head::MULTI_HEAD_MINI_SPLIT_NAME;
    if spec.name != MULTI_HEAD_MINI_SPLIT_NAME {
        return Ok(None);
    }
    let ConfigPayload::Typed {
        type_name, data, ..
    } = &effective_config.payload
    else {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': a Multi Head Mini Split requires a typed configuration",
            spec.effective_instance_name()
        )));
    };
    if type_name != MULTI_HEAD_MINI_SPLIT_NAME {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': effective config type '{type_name}' is not Multi Head Mini Split",
            spec.effective_instance_name()
        )));
    }
    let config: hares_equipment::MultiHeadMiniSplitConfig = serde_json::from_value(data.clone())
        .map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{}': invalid Multi Head Mini Split typed payload: {err}",
                spec.effective_instance_name()
            ))
        })?;
    let mut table = hares_equipment::MultiHeadStageTable::from_config(&config);
    let (autosize_heating, autosize_cooling) = composed_multi_head_autosize(spec);
    table.heating.autosize = autosize_heating;
    table.cooling.autosize = autosize_cooling;
    Ok(Some(table))
}

/// The multi-head autosize provenance the composition recorded, as
/// `(autosize_heating, autosize_cooling)`.
///
/// Autosize provenance belongs to the composition that ran before the
/// dwelling-level override merge: the pre-override typed payload is the
/// source when the composition built one, and the pending raw parameter
/// flags otherwise. Dwelling-level overrides merge only into the separate
/// effective config, so they cannot rewrite it.
fn composed_multi_head_autosize(spec: &crate::EquipmentSpec) -> (bool, bool) {
    let typed = spec
        .typed_config
        .as_ref()
        .and_then(|config| match &config.payload {
            ConfigPayload::Typed {
                type_name,
                data: Value::Object(map),
                ..
            } if type_name == crate::hpxml::multi_head::MULTI_HEAD_MINI_SPLIT_NAME => Some(map),
            _ => None,
        });
    let flag = |key: &str| match typed {
        Some(map) => map.get(key).and_then(Value::as_bool),
        None => spec.parameters.get(key).and_then(Value::as_bool),
    };
    (
        flag("autosize_heating").unwrap_or(false),
        flag("autosize_cooling").unwrap_or(false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::FuelType;
    use serde_json::json;

    fn spec(name: &str, params: Map<String, Value>) -> crate::EquipmentSpec {
        crate::EquipmentSpec {
            distribution_system_idref: None,
            name: name.to_string(),
            instance_name: None,
            fuel_type: FuelType::Electric,
            parameters: params,
            typed_overrides: Map::new(),
            zip_params: None,
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// A unit the composition-time resolver does not own has no stage table.
    #[test]
    fn non_dx_equipment_has_no_stage_table() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        assert!(
            HvacStageTable::from_spec(&spec("Gas Furnace", params))
                .expect("non-DX extraction succeeds")
                .is_none()
        );
    }

    /// A fully populated multi-speed spec reports its rating, mode, cycling
    /// coefficient, curves, and ladder.
    #[test]
    fn from_spec_reports_the_resolved_fields() {
        let curves = json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }]
        });
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_capacity_w_stage_0".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
        params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
        params.insert("cooling_eir_stage_1".to_string(), json!(0.3));
        params.insert("shr_0".to_string(), json!(0.71));
        params.insert("shr_1".to_string(), json!(0.82));
        params.insert("speed_control_mode".to_string(), json!("two_speed"));
        params.insert("plf_cd".to_string(), json!(0.25));
        params.insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
        params.insert("curves".to_string(), curves.clone());

        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("extraction succeeds")
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0, 24_000.0]));
        assert_eq!(table.stage_capacity_ratios, None, "no ratio channel here");
        assert_eq!(table.stage_eirs, vec![0.25, 0.3]);
        assert_eq!(table.stage_shrs, Some(vec![0.71, 0.82]));
        assert_eq!(
            table.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint),
            "the cooling two-speed token maps to the setpoint mode"
        );
        assert_eq!(table.plf_cd, Some(0.25));
        assert_eq!(
            table.rating,
            Some(HvacRating {
                kind: crate::HvacRatingKind::Seer,
                value: 16.0
            })
        );
        assert_eq!(table.curves.map(|set| set.stages.len()), Some(1));
        assert!(!table.autosize);
    }

    /// With no absolute stage ladder, the table reconstructs it from the
    /// capacity ratios and the scalar capacity, bit for bit.
    #[test]
    fn autosize_reconstruction_multiplies_ratios_by_the_scalar_capacity() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(1_000.0));
        params.insert("cooling_capacity_ratio_stage_0".to_string(), json!(0.5));
        params.insert("cooling_capacity_ratio_stage_1".to_string(), json!(1.2));
        params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
        params.insert("cooling_eir_stage_1".to_string(), json!(0.3));

        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("extraction succeeds")
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacity_ratios, Some(vec![0.5, 1.2]));
        let capacities = table
            .stage_capacities_w
            .expect("the scalar capacity reconstructs the ladder");
        assert_eq!(capacities.len(), 2);
        for (reconstructed, (ratio, rated)) in capacities
            .iter()
            .zip([(0.5_f64, 1_000.0_f64), (1.2, 1_000.0)])
        {
            assert_eq!(
                reconstructed.to_bits(),
                (ratio * rated).to_bits(),
                "the reconstructed capacity is bit-identical to ratio * rated"
            );
        }
    }

    /// A single-speed unit exposes its resolved scalar capacity as a
    /// one-entry absolute ladder. It has no fabricated ratio or stage-EIR
    /// ladder, and the post-autosize entry point retains the same capacity
    /// view while recording the deferral.
    #[test]
    fn single_speed_reports_its_scalar_capacity_as_one_stage() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("eir".to_string(), json!(0.3));
        let spec = spec("Room AC", params);
        let table = HvacStageTable::from_spec(&spec)
            .expect("extraction succeeds")
            .expect("a DX spec has a stage table");
        assert!(table.stage_capacity_ratios.is_none());
        assert!(table.stage_eirs.is_empty());
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0]));

        let post_autosize = HvacStageTable::from_spec_with_autosize(&spec, true)
            .expect("extraction succeeds")
            .expect("a post-autosize DX spec has a stage table");
        assert!(post_autosize.autosize);
        assert_eq!(post_autosize.stage_capacities_w, Some(vec![12_000.0]));
    }

    /// The explicit-autosize entry point overrides the spec's own flag, so a
    /// post-autosize spec can still report the deferral.
    #[test]
    fn from_spec_with_autosize_overrides_the_derived_flag() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("eir".to_string(), json!(0.3));
        let spec = spec("Air Conditioner", params);
        assert!(
            !HvacStageTable::from_spec(&spec)
                .expect("extraction succeeds")
                .expect("table")
                .autosize
        );
        assert!(
            HvacStageTable::from_spec_with_autosize(&spec, true)
                .expect("extraction succeeds")
                .expect("table")
                .autosize,
            "the caller-supplied flag wins"
        );
    }

    /// The autosize flag is read only for the DX classes the resolver owns.
    #[test]
    fn declares_autosize_is_scoped_to_dx_classes() {
        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        assert!(declares_autosize(&spec("Air Conditioner", params.clone())));
        assert!(
            !declares_autosize(&spec("Gas Furnace", params)),
            "a non-DX class never reports an autosize deferral"
        );
    }

    /// A mini-split whose resolution attached no stage table reports the
    /// shared runtime fallback ladder instead of no ratios, so the inspection
    /// surface and the assembled equipment agree on the stages.
    #[test]
    fn mini_split_without_a_stage_table_reports_the_fallback_ladder() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("speed_control_mode".to_string(), json!("variable_speed"));
        let table = HvacStageTable::from_spec(&spec("MSHP Cooler", params))
            .expect("extraction succeeds")
            .expect("a mini-split has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(
                hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS
                    .to_vec()
            )
        );
        assert_eq!(
            table.stage_capacities_w.as_ref().map(Vec::len),
            Some(4),
            "the fallback ratios reconstruct the absolute ladder"
        );
    }

    /// An `Air Conditioner` declared as a mini-split uses the same shared
    /// fallback ladder as the runtime equipment.
    #[test]
    fn mini_split_air_conditioner_reports_the_fallback_ladder() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("system_type".to_string(), json!("mini-split"));
        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("extraction succeeds")
            .expect("a DX spec has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(
                hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS
                    .to_vec()
            )
        );
    }

    /// A mini-split heater with a declared minimum compressor fraction is
    /// reported with that even family, not the shipped heating table.
    #[test]
    fn mini_split_heater_reports_the_declared_minimum_fraction_family() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("heating_eir".to_string(), json!(0.35));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("min_compressor_fraction".to_string(), json!(0.25));
        let table = HvacStageTable::from_spec(&spec("MSHP Heater", params))
            .expect("extraction succeeds")
            .expect("a mini-split heater has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(vec![0.25, 0.5, 0.75, 1.0])
        );
    }

    /// A one-capacity mini-split heater expands to the runtime fallback
    /// ladder using the stage-zero capacity as base (matching runtime
    /// `HeatPumpHeater::init_from_typed`), even when the declared scalar
    /// capacity differs from stage zero.
    #[test]
    fn mini_split_heater_one_capacity_reports_the_expanded_fallback_ladder() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("heating_capacity_w_stage_0".to_string(), json!(9_000.0));
        params.insert("heating_eir".to_string(), json!(0.35));
        params.insert("number_of_speeds".to_string(), json!(1));
        let table = HvacStageTable::from_spec(&spec("MSHP Heater", params))
            .expect("extraction succeeds")
            .expect("a mini-split heater has a stage table");
        let ratios = hares_equipment::hvac::heat_pump::constants::MSHP_DEFAULT_STAGE_RATIOS;
        assert_eq!(table.stage_capacity_ratios, Some(ratios.to_vec()));
        let expected: Vec<f64> = ratios.iter().map(|r| 9_000.0 * r).collect();
        assert_eq!(
            table.stage_capacities_w,
            Some(expected),
            "inspection ladder must expand from stage-zero capacity (9000 W), not scalar (10000 W)"
        );
    }

    #[test]
    fn ashp_wrapper_with_mini_split_flag_reports_the_runtime_fallback_ladder() {
        let mut sp = spec("ASHP Heater", Map::new());
        let typed = hares_equipment::HeatPumpHeaterConfig {
            common: hares_equipment::HeatPumpCommonConfig {
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(5_000.0),
                is_mini_split: true,
                speed_control_mode: Some(SpeedControlMode::VariableSpeedIdeal),
                ..Default::default()
            },
            ..Default::default()
        };
        sp.typed_config = Some(
            EquipmentConfig::from_typed("ASHP".to_string(), "ASHP Heater".to_string(), typed)
                .expect("typed ASHP config"),
        );
        let mut warnings = Vec::new();
        crate::resolve_dx_spec_with_defaults(
            &mut sp,
            &crate::defaults::DefaultsStore::empty(),
            &mut warnings,
        )
        .expect("typed mini-split wrapper resolves");

        assert!(
            sp.typed_config
                .as_ref()
                .expect("resolved typed config")
                .require_typed::<hares_equipment::HeatPumpHeaterConfig>("ASHP Heater")
                .expect("typed heater config")
                .common
                .is_mini_split,
            "the variable-speed rebuild must preserve the wrapper's mini-split flag"
        );
        let table = HvacStageTable::from_spec(&sp)
            .expect("extraction succeeds")
            .expect("a mini-split wrapper has a stage table");
        let ratios = hares_equipment::hvac::heat_pump::constants::MSHP_DEFAULT_STAGE_RATIOS;
        assert_eq!(table.stage_capacity_ratios, Some(ratios.to_vec()));
        assert_eq!(
            table.stage_capacities_w,
            Some(ratios.iter().map(|ratio| 10_000.0 * ratio).collect())
        );
    }

    /// A measured absolute stage table is authoritative: the fallback does
    /// not replace it, and no ratio channel is fabricated.
    #[test]
    fn mini_split_measured_stage_table_suppresses_the_fallback() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_capacity_w_stage_0".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
        let table = HvacStageTable::from_spec(&spec("MSHP Cooler", params))
            .expect("extraction succeeds")
            .expect("a mini-split has a stage table");
        assert_eq!(table.stage_capacity_ratios, None);
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0, 24_000.0]));
    }

    /// A non-mini-split without a resolved stage table keeps its scalar stage
    /// and reports no fabricated ratio ladder.
    #[test]
    fn non_mini_split_without_a_stage_table_has_no_fallback_ratios() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(2));
        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("extraction succeeds")
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacity_ratios, None);
        assert_eq!(table.stage_capacities_w, Some(vec![24_000.0]));
    }

    /// Malformed `curves` or `rating` payloads fail closed with a structured
    /// error instead of panicking on direct public `from_spec` calls.
    #[test]
    fn malformed_curves_and_rating_payloads_return_errors_without_panicking() {
        let mut bad_curves = Map::new();
        bad_curves.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        bad_curves.insert("curves".to_string(), json!({"stages": "not an array"}));
        let err = HvacStageTable::from_spec(&spec("Air Conditioner", bad_curves))
            .expect_err("malformed curves must return Err rather than panicking");
        assert!(
            err.to_string().contains("curves"),
            "error must name curves: {err}"
        );

        let mut bad_rating = Map::new();
        bad_rating.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        bad_rating.insert(
            "rating".to_string(),
            json!({"kind": "NOT_A_METRIC", "value": 16.0}),
        );
        let err = HvacStageTable::from_spec(&spec("Air Conditioner", bad_rating))
            .expect_err("malformed rating must return Err rather than panicking");
        assert!(
            err.to_string().contains("rating"),
            "error must name rating: {err}"
        );
    }

    #[test]
    fn effective_mini_split_override_expands_the_stage_ladder() {
        let typed = |is_mini_split| hares_equipment::HeatPumpHeaterConfig {
            common: hares_equipment::HeatPumpCommonConfig {
                heating_capacity_w: Some(10_000.0),
                heating_eir: Some(0.35),
                backup_capacity_w: Some(5_000.0),
                is_mini_split,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut sp = spec("ASHP Heater", Map::new());
        sp.parameters
            .insert("heating_capacity_w".to_string(), json!(10_000.0));
        sp.parameters.insert("heating_eir".to_string(), json!(0.35));
        sp.typed_config = Some(
            EquipmentConfig::from_typed(
                "ASHP".to_string(),
                "ASHP Heater".to_string(),
                typed(false),
            )
            .expect("base typed config"),
        );
        let effective =
            EquipmentConfig::from_typed("ASHP".to_string(), "ASHP Heater".to_string(), typed(true))
                .expect("effective typed config");

        let table = HvacStageTable::from_spec_and_effective_config(&sp, &effective, false)
            .expect("extraction succeeds")
            .expect("a mini-split override has a stage table");
        let ratios = hares_equipment::hvac::heat_pump::constants::MSHP_DEFAULT_STAGE_RATIOS;
        assert_eq!(table.stage_capacity_ratios, Some(ratios.to_vec()));
        assert_eq!(
            table.stage_capacities_w,
            Some(ratios.iter().map(|ratio| 10_000.0 * ratio).collect())
        );
    }

    /// `from_spec_and_effective_config` reflects overridden curves, stage
    /// ladders, and speed-control mode from the merged runtime config.
    #[test]
    fn from_spec_and_effective_config_reflects_overridden_curves_and_mode() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("eir".to_string(), json!(0.3));
        let base_cfg = hares_equipment::hvac::cooling_config::CentralAirConditionerConfig {
            design_airflow_m3_s: None,
            capacity_w: 24_000.0,
            eir: 0.3,
            ..serde_json::from_value(json!({"capacity_w": 24_000.0, "eir": 0.3}))
                .expect("base AC config")
        };
        let mut sp = spec("Air Conditioner", params);
        sp.typed_config = Some(
            EquipmentConfig::from_typed("AC".to_string(), "Air Conditioner".to_string(), base_cfg)
                .expect("base typed config"),
        );

        let custom_curves: HvacCurveSetConfig = serde_json::from_value(json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [0.9, 0.0, 0.0, 0.0, 0.0, 0.0],
                "bounds": {"ff_min": 0.6, "ff_max": 1.4}
            }]
        }))
        .expect("custom curves");
        let overridden_cfg: hares_equipment::hvac::cooling_config::CentralAirConditionerConfig =
            serde_json::from_value(json!({
                "capacity_w": 24_000.0,
                "eir": 0.3,
                "speed_control_mode": "SingleSpeed",
                "plf_cd": 0.2,
                "curves": custom_curves,
            }))
            .expect("overridden AC config");
        let effective = EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            overridden_cfg,
        )
        .expect("effective typed config");

        let table = HvacStageTable::from_spec_and_effective_config(&sp, &effective, false)
            .expect("extraction succeeds")
            .expect("DX table");
        assert_eq!(table.curves, Some(custom_curves));
        assert_eq!(
            table.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(table.plf_cd, Some(0.2));
    }
}
