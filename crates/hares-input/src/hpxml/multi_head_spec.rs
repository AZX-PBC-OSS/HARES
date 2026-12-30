//! Shared raw `Multi Head Mini Split` parameter vocabulary, validation, and
//! the composition-time rating/defaults resolver.
//!
//! The HPXML extension parser, the manifest materializer, and the DX stage
//! table extractor all read the same raw shape through this module.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use hares_equipment::hvac::SpeedControlMode;
use hares_equipment::{
    EquipmentConfig, HeadConfig, HvacSetpointConfig, MultiHeadMiniSplitConfig,
    MultispeedOutdoorAxisConfig, OutdoorPerformanceModel, VrfSysCurveAxisConfig,
};
use hares_types::{HaresError, Warning, ZoneKey};

use super::HpxmlError;
use super::equipment::EquipmentSpec;
use super::resolve_hvac::{
    apply_multispeed_parameters_with_curve_emission, extract_hvac_controller,
    extract_setpoints_reconciled, extract_stage_values,
};
use crate::defaults::DefaultsStore;
use crate::hvac_rating::{HvacRating, HvacRatingKind, canonicalize_rating};

pub const MULTI_HEAD_MINI_SPLIT_NAME: &str = "Multi Head Mini Split";

/// The resolver-only keys a `Multi Head Mini Split` parameter bag carries
/// beside the typed config payload; the typed config builder strips them.
const RESOLVER_ONLY_KEYS: &[&str] = &[
    "fuel_type",
    "hvac_controller",
    "setpoints_reconciled",
    "autosize_heating_factor",
    "autosize_cooling_factor",
    "autosize_heating_min_w",
    "autosize_heating_max_w",
    "autosize_cooling_min_w",
    "autosize_cooling_max_w",
];

fn default_one() -> f64 {
    1.0
}

pub(crate) fn default_plf_cd() -> f64 {
    0.25
}

fn default_speed_control_mode() -> SpeedControlMode {
    SpeedControlMode::MultiSpeedInterpolated
}

/// One head declaration shared by HPXML, manifest, and programmatic specs.
#[derive(Clone, Debug, PartialEq)]
pub struct MultiHeadSpecHead {
    /// Stable head identifier.
    pub head_id: String,
    /// Canonical conditioned indoor zone key served by the head.
    pub zone_key: ZoneKey,
    /// Fraction of the zone's heating load served by the head.
    pub fraction_heat_load_served: f64,
    /// Fraction of the zone's cooling load served by the head.
    pub fraction_cool_load_served: f64,
}

/// Whether `name` is the composite multi-head mini-split class.
#[must_use]
pub fn is_multi_head_mini_split(name: &str) -> bool {
    name == MULTI_HEAD_MINI_SPLIT_NAME
}

/// Raw head entry in the multi-head parameter bag. Capacities are optional:
/// an absent axis capacity is autosized by the dwelling build.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawHead {
    pub(crate) head_id: String,
    pub(crate) zone_key: ZoneKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) heating_capacity_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cooling_capacity_w: Option<f64>,
    pub(crate) rated_shr: f64,
    pub(crate) fan_power_w: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) airflow_m3_s: Option<f64>,
    #[serde(default = "default_one")]
    pub(crate) fraction_heat_load_served: f64,
    #[serde(default = "default_one")]
    pub(crate) fraction_cool_load_served: f64,
    #[serde(default)]
    pub(crate) setpoint: HvacSetpointConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deadband_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) priority: Option<u32>,
    #[serde(default)]
    pub(crate) latent_degradation_gamma: f64,
}

impl RawHead {
    /// Validate every head field except the optional capacity presence.
    pub(crate) fn validate(&self, index: usize) -> Result<(), HpxmlError> {
        let head = HeadConfig {
            head_id: self.head_id.clone(),
            zone_key: self.zone_key.clone(),
            heating_capacity_w: self.heating_capacity_w.unwrap_or(1.0),
            cooling_capacity_w: self.cooling_capacity_w.unwrap_or(1.0),
            rated_shr: self.rated_shr,
            fan_power_w: self.fan_power_w,
            airflow_m3_s: self.airflow_m3_s,
            fraction_heat_load_served: self.fraction_heat_load_served,
            fraction_cool_load_served: self.fraction_cool_load_served,
            setpoint: self.setpoint.clone(),
            deadband_c: self.deadband_c,
            priority: self.priority,
            latent_degradation_gamma: self.latent_degradation_gamma,
        };
        head.validate(index).map_err(HpxmlError::Equipment)?;
        if let Some(capacity) = self.heating_capacity_w
            && (!capacity.is_finite() || capacity <= 0.0)
        {
            return Err(HpxmlError::Equipment(HaresError::Equipment(format!(
                "heads[{index}] ('{}'): heating_capacity_w must be finite and positive, got {capacity}",
                self.head_id
            ))));
        }
        if let Some(capacity) = self.cooling_capacity_w
            && (!capacity.is_finite() || capacity <= 0.0)
        {
            return Err(HpxmlError::Equipment(HaresError::Equipment(format!(
                "heads[{index}] ('{}'): cooling_capacity_w must be finite and positive, got {capacity}",
                self.head_id
            ))));
        }
        Ok(())
    }

    fn declaration(&self) -> MultiHeadSpecHead {
        MultiHeadSpecHead {
            head_id: self.head_id.clone(),
            zone_key: self.zone_key.clone(),
            fraction_heat_load_served: self.fraction_heat_load_served,
            fraction_cool_load_served: self.fraction_cool_load_served,
        }
    }
}

/// Raw resolved-but-possibly-autosized multi-speed outdoor axis.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawMultispeedAxis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stage_capacities_w: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stage_capacity_ratios: Option<Vec<f64>>,
    #[serde(default)]
    pub(crate) stage_eirs: Vec<f64>,
    #[serde(default = "default_speed_control_mode")]
    pub(crate) speed_control_mode: SpeedControlMode,
    #[serde(default = "default_plf_cd")]
    pub(crate) plf_cd: f64,
    #[serde(default)]
    pub(crate) min_plr: Option<f64>,
    #[serde(default)]
    pub(crate) curves: Option<hares_equipment::HvacCurveSetConfig>,
}

/// Raw rating declaration for one outdoor axis.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRatingAxis {
    pub(crate) rating: HvacRating,
    #[serde(default)]
    pub(crate) rated_capacity_w: Option<f64>,
}

/// Raw outdoor axis representation shared across input surfaces.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "snake_case")]
pub(crate) enum RawOutdoorAxis {
    VrfSysCurve(VrfSysCurveAxisConfig),
    MultispeedStages(RawMultispeedAxis),
    Rating(RawRatingAxis),
}

impl RawOutdoorAxis {
    pub(crate) fn validate(&self, label: &str) -> Result<(), HpxmlError> {
        match self {
            RawOutdoorAxis::VrfSysCurve(config) => {
                config.validate(label).map_err(HpxmlError::Equipment)
            }
            RawOutdoorAxis::MultispeedStages(raw) => raw.validate(label),
            RawOutdoorAxis::Rating(raw) => {
                validate_multi_head_rating_supported(raw.rating, label.contains("heating"))?;
                if raw.rating.value <= 0.0 || !raw.rating.value.is_finite() {
                    return Err(HpxmlError::Parse(
                        format!("{label}: rating value must be finite and positive").into(),
                    ));
                }
                if let Some(capacity) = raw.rated_capacity_w
                    && (!capacity.is_finite() || capacity <= 0.0)
                {
                    return Err(HpxmlError::Parse(
                        format!(
                            "{label}: rated_capacity_w must be finite and positive, got {capacity}"
                        )
                        .into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

impl RawMultispeedAxis {
    fn validate(&self, label: &str) -> Result<(), HpxmlError> {
        match (&self.stage_capacities_w, &self.stage_capacity_ratios) {
            (Some(_), Some(_)) => {
                return Err(HpxmlError::Parse(
                    format!(
                        "{label}: declare either stage_capacities_w or stage_capacity_ratios, not both"
                    )
                    .into(),
                ));
            }
            (None, None) => {
                return Err(HpxmlError::Parse(
                    format!(
                        "{label}: declare stage_capacities_w (explicit) or stage_capacity_ratios (autosized)"
                    )
                    .into(),
                ));
            }
            _ => {}
        }
        let stages = self.resolve_validation_stages(label)?;
        let config = MultispeedOutdoorAxisConfig {
            stage_capacities_w: stages,
            stage_eirs: self.stage_eirs.clone(),
            speed_control_mode: self.speed_control_mode,
            plf_cd: self.plf_cd,
            min_plr: self.min_plr,
            curves: self.curves.clone(),
        };
        config.validate(label).map_err(HpxmlError::Equipment)?;
        Ok(())
    }

    fn resolve_validation_stages(&self, label: &str) -> Result<Vec<f64>, HpxmlError> {
        if let Some(capacities) = &self.stage_capacities_w {
            return Ok(capacities.clone());
        }
        let ratios = self.stage_capacity_ratios.as_ref().ok_or_else(|| {
            HpxmlError::Parse(format!("{label}: multi-speed axis has no stage table").into())
        })?;
        if ratios.len() < 3 {
            return Err(HpxmlError::Parse(
                format!(
                    "{label}: v1 requires a variable-speed outdoor unit with at least 3 stages, got {}",
                    ratios.len()
                )
                .into(),
            ));
        }
        let mut previous = 0.0;
        for (index, ratio) in ratios.iter().enumerate() {
            if !ratio.is_finite() || *ratio <= 0.0 {
                return Err(HpxmlError::Parse(
                    format!(
                        "{label}: stage_capacity_ratios[{index}] must be finite and positive, got {ratio}"
                    )
                    .into(),
                ));
            }
            if *ratio < previous {
                return Err(HpxmlError::Parse(
                    format!(
                        "{label}: stage_capacity_ratios must be non-decreasing, stage {index} is {ratio} after {previous}"
                    )
                    .into(),
                ));
            }
            previous = *ratio;
        }
        Ok(ratios.clone())
    }

    fn into_model(self, label: &str) -> Result<MultispeedOutdoorAxisConfig, HpxmlError> {
        let capacities = self.stage_capacities_w.ok_or_else(|| {
            HpxmlError::Parse(format!("{label}: outdoor capacity is still pending autosize").into())
        })?;
        let config = MultispeedOutdoorAxisConfig {
            stage_capacities_w: capacities,
            stage_eirs: self.stage_eirs,
            speed_control_mode: self.speed_control_mode,
            plf_cd: self.plf_cd,
            min_plr: self.min_plr,
            curves: self.curves,
        };
        config.validate(label).map_err(HpxmlError::Equipment)?;
        Ok(config)
    }
}

/// Validate one rating against the closed multi-head axis-specific v1 set.
pub fn validate_multi_head_rating_supported(
    rating: HvacRating,
    is_heating: bool,
) -> Result<(), HpxmlError> {
    if !rating.value.is_finite() || rating.value <= 0.0 {
        return Err(HpxmlError::Parse(
            format!(
                "Multi Head Mini Split rating value must be finite and positive, got {}",
                rating.value
            )
            .into(),
        ));
    }
    use HvacRatingKind::{Cop, Cspf, Eer, Eer2, Hspf, Hspf2, KwPerTon, Seer, Seer2};
    let supported = if is_heating {
        matches!(rating.kind, Hspf | Hspf2 | Cop)
    } else {
        matches!(
            rating.kind,
            Seer | Seer2 | Eer | Eer2 | KwPerTon | Cop | Cspf
        )
    };
    if !supported {
        return Err(HpxmlError::Parse(
            format!(
                "Multi Head Mini Split: rating kind {} is not supported for this axis",
                rating.kind.as_str()
            )
            .into(),
        ));
    }
    Ok(())
}

pub(crate) fn raw_axis_from_value(
    value: &Value,
    label: &str,
) -> Result<RawOutdoorAxis, HpxmlError> {
    serde_json::from_value(value.clone()).map_err(|err| {
        HpxmlError::Parse(format!("{label}: invalid outdoor axis declaration: {err}").into())
    })
}

pub(crate) fn raw_heads_from_params(
    params: &Map<String, Value>,
) -> Result<Vec<RawHead>, HpxmlError> {
    let value = params.get("heads").ok_or_else(|| {
        HpxmlError::Parse("Multi Head Mini Split parameters carry no heads list".into())
    })?;
    serde_json::from_value(value.clone()).map_err(|err| {
        HpxmlError::Parse(format!("invalid Multi Head Mini Split heads: {err}").into())
    })
}

fn check_head_zone_equality(
    spec: &EquipmentSpec,
    heads: Vec<MultiHeadSpecHead>,
) -> Result<Vec<MultiHeadSpecHead>, HpxmlError> {
    let name = spec.effective_instance_name();
    if heads.len() != spec.head_zone_keys.len() {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{name}': typed head count {} does not match head_zone_keys count {}",
                heads.len(),
                spec.head_zone_keys.len()
            )
            .into(),
        ));
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut seen_zones = std::collections::BTreeSet::new();
    for (index, head) in heads.iter().enumerate() {
        if head.head_id.trim().is_empty() {
            return Err(HpxmlError::Parse(
                format!("equipment '{name}': head_id must not be empty").into(),
            ));
        }
        if !seen_ids.insert(head.head_id.clone()) {
            return Err(HpxmlError::Parse(
                format!("equipment '{name}': duplicate head id '{}'", head.head_id).into(),
            ));
        }
        if !seen_zones.insert(head.zone_key.clone()) {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{name}': duplicate head zone '{}'",
                    head.zone_key
                )
                .into(),
            ));
        }
        if spec.head_zone_keys[index] != head.zone_key {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{name}': head '{}' binds zone '{}' but head_zone_keys[{}] is '{}'",
                    head.head_id, head.zone_key, index, spec.head_zone_keys[index]
                )
                .into(),
            ));
        }
    }
    Ok(heads)
}

fn typed_config_from_spec(
    spec: &EquipmentSpec,
) -> Result<Option<MultiHeadMiniSplitConfig>, HpxmlError> {
    let Some(config) = spec.typed_config.as_ref() else {
        return Ok(None);
    };
    let hares_equipment::ConfigPayload::Typed {
        type_name, data, ..
    } = &config.payload
    else {
        return Ok(None);
    };
    if type_name != MULTI_HEAD_MINI_SPLIT_NAME {
        return Ok(None);
    }
    let parsed: MultiHeadMiniSplitConfig = serde_json::from_value(data.clone()).map_err(|err| {
        HpxmlError::Parse(
            format!(
                "equipment '{}': its Multi Head Mini Split typed payload is invalid: {err}",
                spec.effective_instance_name()
            )
            .into(),
        )
    })?;
    Ok(Some(parsed))
}

/// The head declarations of a `Multi Head Mini Split` spec: read from the
/// resolved typed payload, or from the raw pending-autosize parameters when
/// the typed config is still deferred to autosizing. Any other composite spec
/// fails closed as missing a resolved typed configuration.
pub fn multi_head_spec_heads(spec: &EquipmentSpec) -> Result<Vec<MultiHeadSpecHead>, HpxmlError> {
    if !is_multi_head_mini_split(&spec.name) {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{}' is not a Multi Head Mini Split",
                spec.effective_instance_name()
            )
            .into(),
        ));
    }
    if let Some(config) = typed_config_from_spec(spec)? {
        let heads = config
            .heads
            .iter()
            .map(|head| MultiHeadSpecHead {
                head_id: head.head_id.clone(),
                zone_key: head.zone_key.clone(),
                fraction_heat_load_served: head.fraction_heat_load_served,
                fraction_cool_load_served: head.fraction_cool_load_served,
            })
            .collect::<Vec<_>>();
        return check_head_zone_equality(spec, heads);
    }
    let pending = spec
        .parameters
        .get("autosize_heating")
        .and_then(Value::as_bool)
        == Some(true)
        || spec
            .parameters
            .get("autosize_cooling")
            .and_then(Value::as_bool)
            == Some(true);
    if !pending {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{}': a Multi Head Mini Split requires a resolved typed configuration",
                spec.effective_instance_name()
            )
            .into(),
        ));
    }
    let raw = raw_heads_from_params(&spec.parameters)?;
    let heads = raw.iter().map(RawHead::declaration).collect();
    check_head_zone_equality(spec, heads)
}

/// Convert one raw head declaration to the typed `HeadConfig`, requiring the
/// capacities the typed model carries.
fn raw_head_into_config(head: &RawHead, display: &str) -> Result<HeadConfig, HpxmlError> {
    let heating_capacity_w = head.heating_capacity_w.ok_or_else(|| {
        HpxmlError::Parse(
            format!(
                "equipment '{display}': head '{}' has no resolved heating capacity",
                head.head_id
            )
            .into(),
        )
    })?;
    let cooling_capacity_w = head.cooling_capacity_w.ok_or_else(|| {
        HpxmlError::Parse(
            format!(
                "equipment '{display}': head '{}' has no resolved cooling capacity",
                head.head_id
            )
            .into(),
        )
    })?;
    Ok(HeadConfig {
        head_id: head.head_id.clone(),
        zone_key: head.zone_key.clone(),
        heating_capacity_w,
        cooling_capacity_w,
        rated_shr: head.rated_shr,
        fan_power_w: head.fan_power_w,
        airflow_m3_s: head.airflow_m3_s,
        fraction_heat_load_served: head.fraction_heat_load_served,
        fraction_cool_load_served: head.fraction_cool_load_served,
        setpoint: head.setpoint.clone(),
        deadband_c: head.deadband_c,
        priority: head.priority,
        latent_degradation_gamma: head.latent_degradation_gamma,
    })
}

fn raw_axis_into_model(
    axis: RawOutdoorAxis,
    label: &str,
) -> Result<OutdoorPerformanceModel, HpxmlError> {
    match axis {
        RawOutdoorAxis::VrfSysCurve(config) => {
            config.validate(label).map_err(HpxmlError::Equipment)?;
            Ok(OutdoorPerformanceModel::VrfSysCurve(config))
        }
        RawOutdoorAxis::MultispeedStages(raw) => Ok(OutdoorPerformanceModel::MultispeedStages(
            raw.into_model(label)?,
        )),
        RawOutdoorAxis::Rating(_) => Err(HpxmlError::Parse(
            format!("{label}: an unresolved rating axis cannot be converted to a typed model")
                .into(),
        )),
    }
}

/// Validate every field of a raw multi-head parameter bag except the
/// post-capacity combination ratio: head capacities and a ratios-only
/// multi-speed ladder take placeholders for the deserialization, and only
/// `validate_parts` runs, so an autosize-pending declaration still fails
/// closed on invalid mode/allocation/pan/piping/head values.
pub(crate) fn validate_raw_multi_head_config(
    display: &str,
    params: &Map<String, Value>,
) -> Result<(), HpxmlError> {
    let mut filtered = params.clone();
    for key in RESOLVER_ONLY_KEYS {
        filtered.remove(*key);
    }
    if filtered.contains_key("zone_id") {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id"
            )
            .into(),
        ));
    }
    let raw_heads = raw_heads_from_params(&filtered)?;
    let mut heads = Vec::with_capacity(raw_heads.len());
    for (index, head) in raw_heads.iter().enumerate() {
        head.validate(index)?;
        heads.push(HeadConfig {
            head_id: head.head_id.clone(),
            zone_key: head.zone_key.clone(),
            heating_capacity_w: head.heating_capacity_w.unwrap_or(1.0),
            cooling_capacity_w: head.cooling_capacity_w.unwrap_or(1.0),
            rated_shr: head.rated_shr,
            fan_power_w: head.fan_power_w,
            airflow_m3_s: head.airflow_m3_s,
            fraction_heat_load_served: head.fraction_heat_load_served,
            fraction_cool_load_served: head.fraction_cool_load_served,
            setpoint: head.setpoint.clone(),
            deadband_c: head.deadband_c,
            priority: head.priority,
            latent_degradation_gamma: head.latent_degradation_gamma,
        });
    }
    filtered.insert(
        "heads".to_string(),
        serde_json::to_value(&heads).map_err(|err| {
            HpxmlError::Parse(format!("heads serialization failed: {err}").into())
        })?,
    );
    for (key, label) in [
        ("cooling", "Multi Head Mini Split cooling"),
        ("heating", "Multi Head Mini Split heating"),
    ] {
        let value = filtered
            .remove(key)
            .ok_or_else(|| HpxmlError::Parse(format!("{label}: missing outdoor axis").into()))?;
        let raw = raw_axis_from_value(&value, label)?;
        raw.validate(label)?;
        let model = match raw {
            RawOutdoorAxis::VrfSysCurve(config) => OutdoorPerformanceModel::VrfSysCurve(config),
            RawOutdoorAxis::MultispeedStages(raw) => {
                let stages = raw.resolve_validation_stages(label)?;
                OutdoorPerformanceModel::MultispeedStages(MultispeedOutdoorAxisConfig {
                    stage_capacities_w: stages,
                    stage_eirs: raw.stage_eirs,
                    speed_control_mode: raw.speed_control_mode,
                    plf_cd: raw.plf_cd,
                    min_plr: raw.min_plr,
                    curves: raw.curves,
                })
            }
            RawOutdoorAxis::Rating(_) => {
                return Err(HpxmlError::Parse(
                    format!("{label}: an unresolved rating axis cannot be validated").into(),
                ));
            }
        };
        filtered.insert(
            key.to_string(),
            serde_json::to_value(&model).map_err(|err| {
                HpxmlError::Parse(format!("{label} serialization failed: {err}").into())
            })?,
        );
    }
    let config: MultiHeadMiniSplitConfig = serde_json::from_value(Value::Object(filtered))
        .map_err(|err| {
            HpxmlError::Parse(
                format!(
                    "equipment '{display}': invalid Multi Head Mini Split configuration: {err}"
                )
                .into(),
            )
        })?;
    config.validate_parts().map_err(HpxmlError::Equipment)?;
    Ok(())
}

/// Build the concrete typed config from a fully resolved parameter bag.
///
/// Reads only the parameter bag through strict `serde_json::from_value`; no
/// defaults store or rating conversion runs, so an autosize rebuild preserves
/// every resolved curve, EIR, SHR, mode, and cycling field bitwise.
pub(crate) fn build_multi_head_typed_config(
    display: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, HpxmlError> {
    let mut filtered = params.clone();
    for key in RESOLVER_ONLY_KEYS {
        filtered.remove(*key);
    }
    if filtered.contains_key("zone_id") {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id"
            )
            .into(),
        ));
    }
    let raw_heads = raw_heads_from_params(&filtered)?;
    let mut heads = Vec::with_capacity(raw_heads.len());
    for head in &raw_heads {
        heads.push(raw_head_into_config(head, display)?);
    }
    filtered.insert(
        "heads".to_string(),
        serde_json::to_value(&heads).map_err(|err| {
            HpxmlError::Parse(format!("heads serialization failed: {err}").into())
        })?,
    );
    for (key, label) in [
        ("cooling", "Multi Head Mini Split cooling"),
        ("heating", "Multi Head Mini Split heating"),
    ] {
        let value = filtered
            .remove(key)
            .ok_or_else(|| HpxmlError::Parse(format!("{label}: missing outdoor axis").into()))?;
        let raw = raw_axis_from_value(&value, label)?;
        let model = raw_axis_into_model(raw, label)?;
        filtered.insert(
            key.to_string(),
            serde_json::to_value(&model).map_err(|err| {
                HpxmlError::Parse(format!("{label} serialization failed: {err}").into())
            })?,
        );
    }
    let config: MultiHeadMiniSplitConfig = serde_json::from_value(Value::Object(filtered))
        .map_err(|err| {
            HpxmlError::Parse(
                format!(
                    "equipment '{display}': invalid Multi Head Mini Split configuration: {err}"
                )
                .into(),
            )
        })?;
    config.validate().map_err(HpxmlError::Equipment)?;
    let hvac_controller = match params.get("hvac_controller") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{display}': invalid hvac_controller metadata: {err}").into(),
            )
        })?,
        None => extract_hvac_controller(params),
    };
    let reconciled = match params.get("setpoints_reconciled") {
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{display}': invalid setpoints_reconciled payload: {err}")
                    .into(),
            )
        })?),
        None => extract_setpoints_reconciled(params),
    };
    let built = EquipmentConfig::from_typed(
        display.to_string(),
        MULTI_HEAD_MINI_SPLIT_NAME.to_string(),
        config,
    )?;
    Ok(built
        .with_hvac_controller(hvac_controller)
        .with_setpoints_reconciled(reconciled))
}

/// Append one canonicalized rating to an axis parameter map, using the
/// ductless conversion factor for SEER2/EER2/HSPF2.
fn append_canonical_rating(
    params: &mut Map<String, Value>,
    rating: HvacRating,
    is_heating: bool,
) -> Result<(), HpxmlError> {
    validate_multi_head_rating_supported(rating, is_heating)?;
    let canonical = canonicalize_rating(rating.kind, rating.value, true);
    let (generic_value_key, generic_units_key) = if is_heating {
        ("heating_efficiency", "heating_efficiency_units")
    } else {
        ("cooling_efficiency", "cooling_efficiency_units")
    };
    let specific = match canonical.kind {
        HvacRatingKind::Seer => Some("efficiency_seer"),
        HvacRatingKind::Eer => Some("efficiency_eer"),
        HvacRatingKind::Hspf => Some("efficiency_hspf"),
        HvacRatingKind::Cop => Some("efficiency_cop"),
        HvacRatingKind::Afue => Some("efficiency_afue"),
        HvacRatingKind::Percent
        | HvacRatingKind::Seer2
        | HvacRatingKind::Eer2
        | HvacRatingKind::Ceer
        | HvacRatingKind::KwPerTon
        | HvacRatingKind::Hspf2
        | HvacRatingKind::Cspf => None,
    };
    if let Some(key) = specific {
        params.insert(key.to_string(), json!(canonical.value));
    }
    params.insert(generic_value_key.to_string(), json!(canonical.value));
    params.insert(
        generic_units_key.to_string(),
        Value::String(canonical.kind.unit_label().to_string()),
    );
    if rating.kind == HvacRatingKind::Cspf {
        params.insert(generic_value_key.to_string(), json!(rating.value));
        params.insert(
            generic_units_key.to_string(),
            Value::String("CSPF".to_string()),
        );
    }
    Ok(())
}

/// Finalize one rating-based multi-speed outdoor axis from the parameter bag
/// shared by the HPXML and programmatic/manifest resolvers.
pub(crate) fn resolve_multispeed_outdoor_axis(
    axis_label: &str,
    temp: &mut Map<String, Value>,
    defaults: &DefaultsStore,
    system_id: &str,
    display: &str,
    capacity: Option<f64>,
    warnings: &mut Vec<Warning>,
) -> Result<RawOutdoorAxis, HpxmlError> {
    let is_heating = axis_label == "heating";
    let equipment_name = if is_heating {
        "MSHP Heater"
    } else {
        "MSHP Cooler"
    };
    let mut inner_warnings = Vec::new();
    apply_multispeed_parameters_with_curve_emission(
        temp,
        defaults,
        equipment_name,
        system_id,
        is_heating,
        &mut inner_warnings,
        true,
        true,
    )?;
    let ratio_prefix = if is_heating {
        "heating_capacity_ratio_stage"
    } else {
        "cooling_capacity_ratio_stage"
    };
    let eir_prefix = if is_heating {
        "heating_eir_stage"
    } else {
        "cooling_eir_stage"
    };
    let ratio_failure = || {
        let mut reason = format!(
            "its {axis_label} axis declares no usable efficiency rating for the \
             default multi-speed stage table"
        );
        if !inner_warnings.is_empty() {
            reason.push_str(" (");
            reason.push_str(
                &inner_warnings
                    .iter()
                    .map(|warning| warning.message.clone())
                    .collect::<Vec<_>>()
                    .join("; "),
            );
            reason.push(')');
        }
        HpxmlError::MissingRatedPointData {
            system: format!("Multi Head Mini Split '{system_id}'"),
            reason,
        }
    };
    let ratios = extract_stage_values(temp, ratio_prefix).ok_or_else(ratio_failure)?;
    let stage_eirs = extract_stage_values(temp, eir_prefix).ok_or_else(|| {
        HpxmlError::MissingRatedPointData {
            system: format!("Multi Head Mini Split '{system_id}'"),
            reason: format!(
                "its {axis_label} axis resolved no per-stage EIR ladder from the defaults"
            ),
        }
    })?;
    let curves: Option<hares_equipment::HvacCurveSetConfig> = temp
        .get("curves")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{display}' {axis_label} axis resolved malformed curves: {err}")
                    .into(),
            )
        })?;
    // The residential single-split MSHP proxy defaults emit identity
    // flow-fraction curves on every stage. A ductless multi-head condenser has
    // no air-handler flow fraction, so strip only identity curves and fail
    // closed if a non-identity default ever appears rather than silently
    // dropping physics the input declared.
    let curves = match curves {
        Some(mut set) => {
            for (index, stage) in set.stages.iter_mut().enumerate() {
                for (name, curve) in [
                    ("capacity_ff", &mut stage.capacity_ff),
                    ("eir_ff", &mut stage.eir_ff),
                ] {
                    if let Some(coeffs) = curve {
                        if *coeffs != [1.0, 0.0, 0.0] {
                            return Err(HpxmlError::Parse(
                                format!(
                                    "Multi Head Mini Split '{system_id}' {axis_label} axis: \
                                     stage {index} flow-fraction curve {name} is not supported \
                                     for multi-head mini-splits"
                                )
                                .into(),
                            ));
                        }
                        *curve = None;
                    }
                }
            }
            Some(set)
        }
        None => None,
    };
    let plf_cd = temp
        .get("plf_cd")
        .and_then(Value::as_f64)
        .unwrap_or_else(default_plf_cd);
    let (stage_capacities_w, stage_capacity_ratios) = match capacity {
        Some(capacity) => (
            Some(ratios.iter().map(|ratio| capacity * ratio).collect()),
            None,
        ),
        None => (None, Some(ratios)),
    };
    let axis = RawOutdoorAxis::MultispeedStages(RawMultispeedAxis {
        stage_capacities_w,
        stage_capacity_ratios,
        stage_eirs,
        speed_control_mode: SpeedControlMode::MultiSpeedInterpolated,
        plf_cd,
        min_plr: None,
        curves,
    });
    axis.validate(&format!("Multi Head Mini Split {axis_label}"))?;
    let mut message = format!(
        "equipment '{display}' {axis_label} axis resolved from the single-split MSHP \
         defaults as a multi-head inverter proxy: the stage table and curve set are the \
         residential single-split MSHP proxy rather than manufacturer VRF system curves"
    );
    if !inner_warnings.is_empty() {
        message.push_str("; ");
        message.push_str(
            &inner_warnings
                .iter()
                .map(|warning| warning.message.clone())
                .collect::<Vec<_>>()
                .join("; "),
        );
    }
    warnings.push(Warning::new("hpxml", message));
    Ok(axis)
}

fn resolve_rating_axis(
    axis_label: &str,
    raw: &RawRatingAxis,
    defaults: &DefaultsStore,
    system_id: &str,
    display: &str,
    warnings: &mut Vec<Warning>,
) -> Result<RawOutdoorAxis, HpxmlError> {
    let is_heating = axis_label == "heating";
    let mut temp = Map::new();
    append_canonical_rating(&mut temp, raw.rating, is_heating)?;
    temp.insert("number_of_speeds".to_string(), json!(4));
    temp.insert(
        "speed_control_mode".to_string(),
        Value::String("multi_speed_interpolated".to_string()),
    );
    let capacity_key = if is_heating {
        "heating_capacity_w"
    } else {
        "cooling_capacity_w"
    };
    let autosize_key = if is_heating {
        "autosize_heating"
    } else {
        "autosize_cooling"
    };
    let explicit_capacity = raw
        .rated_capacity_w
        .filter(|capacity| capacity.is_finite() && *capacity > 0.0);
    if let Some(capacity) = explicit_capacity {
        temp.insert(capacity_key.to_string(), json!(capacity));
    } else {
        temp.insert(autosize_key.to_string(), json!(true));
    }
    resolve_multispeed_outdoor_axis(
        axis_label,
        &mut temp,
        defaults,
        system_id,
        display,
        explicit_capacity,
        warnings,
    )
}

/// Whether one raw outdoor axis still defers its rated capacity to autosizing.
pub fn multi_head_axis_pending(axis: &Value, label: &str) -> Result<bool, HpxmlError> {
    let raw = raw_axis_from_value(axis, label)?;
    raw.validate(label)?;
    match raw {
        RawOutdoorAxis::VrfSysCurve(_) => Ok(false),
        RawOutdoorAxis::MultispeedStages(raw) => Ok(raw.stage_capacities_w.is_none()),
        RawOutdoorAxis::Rating(_) => Err(HpxmlError::Parse(
            format!("{label}: axis still declares an unresolved rating").into(),
        )),
    }
}

/// Read the concrete rated capacity of one resolved outdoor axis.
pub fn multi_head_axis_rated_capacity(axis: &Value, label: &str) -> Result<f64, HpxmlError> {
    let raw = raw_axis_from_value(axis, label)?;
    raw.validate(label)?;
    match raw {
        RawOutdoorAxis::VrfSysCurve(config) => Ok(config.rated_capacity_w),
        RawOutdoorAxis::MultispeedStages(raw) => raw
            .stage_capacities_w
            .and_then(|stages| stages.last().copied())
            .filter(|capacity| capacity.is_finite() && *capacity > 0.0)
            .ok_or_else(|| {
                HpxmlError::Parse(
                    format!("{label}: multi-speed axis has no positive top stage capacity").into(),
                )
            }),
        RawOutdoorAxis::Rating(_) => Err(HpxmlError::Parse(
            format!("{label}: an unresolved rating has no concrete outdoor capacity").into(),
        )),
    }
}

/// Pending-autosize axes of a raw multi-head parameter bag: true when any
/// head lacks that axis's capacity or the outdoor axis is ratios-only.
pub fn multi_head_pending_axes(params: &Map<String, Value>) -> Result<(bool, bool), HpxmlError> {
    let heads = raw_heads_from_params(params)?;
    let mut pending_heating = heads.iter().any(|head| head.heating_capacity_w.is_none());
    let mut pending_cooling = heads.iter().any(|head| head.cooling_capacity_w.is_none());
    if let Some(value) = params.get("heating") {
        pending_heating |= multi_head_axis_pending(value, "Multi Head Mini Split heating")?;
    }
    if let Some(value) = params.get("cooling") {
        pending_cooling |= multi_head_axis_pending(value, "Multi Head Mini Split cooling")?;
    }
    Ok((pending_heating, pending_cooling))
}

/// Resolve a `Multi Head Mini Split` spec's raw outdoor rating declarations,
/// validate its explicit parts, and build its typed config once every capacity
/// is resolved.
///
/// Idempotent on an already-resolved concrete spec: no parameters are
/// rewritten and no warnings are repeated.
pub fn resolve_multi_head_spec_with_defaults(
    spec: &mut EquipmentSpec,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    if !is_multi_head_mini_split(&spec.name) {
        return Ok(());
    }
    let display = spec
        .instance_name
        .clone()
        .unwrap_or_else(|| spec.name.clone());
    if spec.zone_key.is_some() || spec.parameters.contains_key("zone_id") {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id"
            )
            .into(),
        ));
    }
    if !spec.parameters.contains_key("heads")
        && let Some(config) = spec.typed_config.as_ref()
        && let hares_equipment::ConfigPayload::Typed {
            type_name,
            data: Value::Object(map),
            ..
        } = &config.payload
        && type_name == MULTI_HEAD_MINI_SPLIT_NAME
    {
        for (key, value) in map {
            if !RESOLVER_ONLY_KEYS.contains(&key.as_str()) {
                spec.parameters
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
        }
    }
    let raw_heads = raw_heads_from_params(&spec.parameters)?;
    for (index, head) in raw_heads.iter().enumerate() {
        head.validate(index)?;
    }
    let declarations = raw_heads.iter().map(RawHead::declaration).collect();
    check_head_zone_equality(spec, declarations)?;

    let system_id = spec.system_id.clone().unwrap_or_else(|| display.clone());
    let mut changed = false;
    for (key, axis_label) in [("cooling", "cooling"), ("heating", "heating")] {
        let value = spec.parameters.get(key).cloned().ok_or_else(|| {
            HpxmlError::Parse(
                format!("equipment '{display}': Multi Head Mini Split has no {key} outdoor axis")
                    .into(),
            )
        })?;
        let raw = raw_axis_from_value(&value, &format!("Multi Head Mini Split {axis_label}"))?;
        raw.validate(&format!("Multi Head Mini Split {axis_label}"))?;
        if let RawOutdoorAxis::Rating(rating_axis) = raw {
            let resolved = resolve_rating_axis(
                axis_label,
                &rating_axis,
                defaults,
                &system_id,
                &display,
                warnings,
            )?;
            let serialized = serde_json::to_value(&resolved).map_err(|err| {
                HpxmlError::Parse(
                    format!("equipment '{display}': axis serialization failed: {err}").into(),
                )
            })?;
            spec.parameters.insert(key.to_string(), serialized);
            changed = true;
        }
    }
    let (pending_heating, pending_cooling) = multi_head_pending_axes(&spec.parameters)?;
    let unbuilt = spec.typed_config.is_none();
    for (axis_label, key, pending) in [
        ("heating", "autosize_heating", pending_heating),
        ("cooling", "autosize_cooling", pending_cooling),
    ] {
        let declared = spec.parameters.get(key).and_then(Value::as_bool);
        if unbuilt
            && let Some(declared) = declared
            && declared != pending
        {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{display}': {axis_label} autosize flag {declared} contradicts \
                     the declared capacities (pending autosize: {pending})"
                )
                .into(),
            ));
        }
        if pending && declared != Some(true) {
            spec.parameters.insert(key.to_string(), json!(true));
            changed = true;
        }
    }
    if pending_heating || pending_cooling {
        validate_raw_multi_head_config(&display, &spec.parameters)?;
        spec.typed_config = None;
        return Ok(());
    }
    if changed || spec.typed_config.is_none() {
        let built = build_multi_head_typed_config(&display, &spec.parameters)?;
        spec.typed_config = Some(built);
    } else if let Some(config) = typed_config_from_spec(spec)? {
        config.validate().map_err(HpxmlError::Equipment)?;
    } else {
        let built = build_multi_head_typed_config(&display, &spec.parameters)?;
        spec.typed_config = Some(built);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::FuelType;
    use serde_json::json;

    fn repo_defaults() -> DefaultsStore {
        DefaultsStore::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
        )
        .expect("shipped defaults load")
    }

    fn programmatic_spec(cooling: Value, heating: Value) -> EquipmentSpec {
        let params = json!({
            "heads": [
                {
                    "head_id": "h_bed",
                    "zone_key": "bedroom",
                    "heating_capacity_w": 3000.0,
                    "cooling_capacity_w": 3500.0,
                    "rated_shr": 0.8,
                    "fan_power_w": 20.0,
                    "fraction_heat_load_served": 1.0,
                    "fraction_cool_load_served": 1.0
                },
                {
                    "head_id": "h_liv",
                    "zone_key": "living",
                    "heating_capacity_w": 3200.0,
                    "cooling_capacity_w": 3800.0,
                    "rated_shr": 0.82,
                    "fan_power_w": 25.0,
                    "fraction_heat_load_served": 1.0,
                    "fraction_cool_load_served": 1.0
                }
            ],
            "cooling": cooling,
            "heating": heating,
            "piping_correction_factor_cooling": 1.0,
            "piping_correction_factor_heating": 1.0,
            "design_combination_ratio": 1.0
        });
        EquipmentSpec {
            name: MULTI_HEAD_MINI_SPLIT_NAME.to_string(),
            instance_name: Some("Programmatic-MSH".to_string()),
            fuel_type: FuelType::Electric,
            parameters: params.as_object().expect("object").clone(),
            typed_overrides: Map::new(),
            zip_params: None,
            typed_config: None,
            system_id: Some("Programmatic-MSH".to_string()),
            zone_key: None,
            head_zone_keys: vec![ZoneKey::from("bedroom"), ZoneKey::from("living")],
            distribution_system_idref: None,
            related_hvac_idref: None,
            primary_role: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
        }
    }

    #[test]
    fn append_canonical_rating_applies_ductless_seer2_eer2_hspf2_factors() {
        let mut cooling = Map::new();
        append_canonical_rating(
            &mut cooling,
            HvacRating::new(HvacRatingKind::Seer2, 19.0),
            false,
        )
        .expect("SEER2 canonicalizes");
        assert_eq!(cooling.get("efficiency_seer"), Some(&json!(19.0)));
        assert_eq!(cooling.get("cooling_efficiency"), Some(&json!(19.0)));
        assert_eq!(
            cooling.get("cooling_efficiency_units"),
            Some(&Value::String("SEER".to_string()))
        );

        let mut cooling = Map::new();
        append_canonical_rating(
            &mut cooling,
            HvacRating::new(HvacRatingKind::Eer2, 15.0),
            false,
        )
        .expect("EER2 canonicalizes");
        assert_eq!(cooling.get("efficiency_eer"), Some(&json!(15.0)));
        assert_eq!(cooling.get("cooling_efficiency"), Some(&json!(15.0)));
        assert_eq!(
            cooling.get("cooling_efficiency_units"),
            Some(&Value::String("EER".to_string()))
        );

        let mut heating = Map::new();
        append_canonical_rating(
            &mut heating,
            HvacRating::new(HvacRatingKind::Hspf2, 9.0),
            true,
        )
        .expect("HSPF2 canonicalizes");
        assert_eq!(heating.get("efficiency_hspf"), Some(&json!(10.0)));
        assert_eq!(heating.get("heating_efficiency"), Some(&json!(10.0)));
        assert_eq!(
            heating.get("heating_efficiency_units"),
            Some(&Value::String("HSPF".to_string()))
        );
    }

    #[test]
    fn programmatic_resolution_canonicalizes_dedups_proxy_warning_and_is_idempotent() {
        let mut spec = programmatic_spec(
            json!({"model": "rating", "rating": {"kind": "SEER2", "value": 20.0}, "rated_capacity_w": 8000.0}),
            json!({"model": "rating", "rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0}),
        );
        let defaults = repo_defaults();
        let mut warnings = Vec::new();
        crate::resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
            .expect("the programmatic spec resolves");
        assert_eq!(
            warnings.len(),
            2,
            "one proxy warning per outdoor axis: {warnings:?}"
        );
        assert!(warnings.iter().any(|w| w.message.contains("cooling axis")));
        assert!(warnings.iter().any(|w| w.message.contains("heating axis")));
        let config = typed_config_from_spec(&spec)
            .expect("typed config reads")
            .expect("typed config present");
        assert_eq!(config.heads[0].head_id, "h_bed");
        assert_eq!(config.heads[1].head_id, "h_liv");
        let resolved_before = spec.clone();
        let mut second_warnings = Vec::new();
        crate::resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut second_warnings)
            .expect("the resolved spec resolves idempotently");
        assert!(
            second_warnings.is_empty(),
            "no proxy warning repeats on an already-resolved spec: {second_warnings:?}"
        );
        assert_eq!(spec, resolved_before, "resolution is idempotent");
    }

    #[test]
    fn programmatic_resolution_rejects_non_positive_rated_capacity() {
        for capacity in [0.0, -1.0] {
            let mut spec = programmatic_spec(
                json!({"model": "rating", "rating": {"kind": "SEER2", "value": 20.0}, "rated_capacity_w": capacity}),
                json!({"model": "rating", "rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0}),
            );
            let err =
                crate::resolve_dx_spec_with_defaults(&mut spec, &repo_defaults(), &mut Vec::new())
                    .expect_err("an invalid explicit outdoor capacity fails closed");
            assert!(
                err.to_string().contains("rated_capacity_w"),
                "capacity {capacity}: got {err}"
            );
        }
    }

    #[test]
    fn composite_is_not_in_the_legacy_dx_axes_or_mini_split_classifier() {
        let spec = programmatic_spec(
            json!({"model": "rating", "rating": {"kind": "SEER2", "value": 20.0}, "rated_capacity_w": 8000.0}),
            json!({"model": "rating", "rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0}),
        );
        assert!(crate::hpxml::resolve_hvac::DxAxis::for_equipment(&spec.name).is_none());
        assert!(!crate::hpxml::resolve_hvac::is_mini_split_spec(&spec));
    }
}
