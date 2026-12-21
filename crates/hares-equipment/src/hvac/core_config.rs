//! Config parsing helpers for HVAC equipment initialization.

use hares_types::normalize_ascii;
use hares_types::{HaresError, ScheduleSource, ScheduleSourceConfig};
use serde::{Deserialize, Serialize};

use crate::EquipmentConfig;
use crate::config::{ConfigPayload, EquipmentTypedConfig};

use super::hvac_core::{DEFAULT_BIQUADRATIC_COEFFS, HvacEquipmentType};
use super::speed_control::SpeedControlMode;

/// Serde default for `number_of_speeds` fields across all HVAC config structs.
/// Centralised here so the same function is not defined independently in
/// cooling_config, heat_pump_config, and heating_config.
pub(super) fn default_one() -> u8 {
    1
}

/// Compile-time-verified equipment type name constants.
///
/// Each constant corresponds to an `EquipmentTypedConfig::equipment_type_name()`
/// implementation. A mismatch between these constants and the trait impls is
/// caught by the test `equipment_type_names_match_constants` in each config module.
/// Adding a new equipment type without adding a constant here will be caught
/// when the matching test is updated.
pub mod equipment_type_name {
    pub const CENTRAL_AC: &str = "Central AC";
    pub const ROOM_AC: &str = "Room AC";
    pub const ASHP_HEATER: &str = "ASHP Heater";
    pub const ASHP_COOLER: &str = "ASHP Cooler";
    pub const DEHUMIDIFIER: &str = "Dehumidifier";
    pub const GAS_FURNACE: &str = "Gas Furnace";
    pub const ELECTRIC_FURNACE: &str = "Electric Furnace";
    pub const GAS_BOILER: &str = "Gas Boiler";
    pub const ELECTRIC_BOILER: &str = "Electric Boiler";
    pub const ELECTRIC_BASEBOARD: &str = "Electric Baseboard";
    pub const IDEAL_HVAC: &str = "Ideal HVAC";
}

/// Validate an explicit `plf_cd` override is a finite fraction in `[0.0, 1.0]`.
///
/// `plf_cd` overrides only the PLF cycling degradation coefficient, never the
/// Winkler startup ramp Cd; a value outside the fraction range is refused at
/// config validation rather than silently clamped.
pub(super) fn validate_plf_cd(config_name: &str, value: Option<f64>) -> crate::Result<()> {
    if let Some(v) = value
        && (!v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err(hares_types::HaresError::Equipment(format!(
            "{config_name}: plf_cd must be a finite fraction in [0.0, 1.0], got {v}"
        )));
    }
    Ok(())
}

/// Per-component power-factor overrides for a unit's secondary fan and
/// circulation pump motors.
///
/// A present field retargets that component's reactive power factor while
/// leaving its real (deep-sag) response on the physical component row. Both
/// fields are optional; every present value must be finite and strictly in
/// `(0.0, 1.0]` (`0.0` is the unit-level reactive-off sentinel and `1.0`
/// yields zero reactive power). Unknown fields are rejected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecondaryMotorPfConfig {
    /// The indoor blower / condenser fan motor's power factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fan: Option<f64>,
    /// The hydronic / ground-loop circulation pump motor's power factor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump: Option<f64>,
}

impl SecondaryMotorPfConfig {
    /// Every present power factor is finite and strictly in `(0.0, 1.0]`.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] naming the config, the component and the
    /// out-of-range value.
    pub fn validate(&self, config_name: &str) -> crate::Result<()> {
        for (component, value) in [("fan", self.fan), ("pump", self.pump)] {
            if let Some(pf) = value
                && (!pf.is_finite() || pf <= 0.0 || pf > 1.0)
            {
                return Err(HaresError::Equipment(format!(
                    "{config_name}: secondary_pf.{component} must be finite and in \
                     (0.0, 1.0], got {pf}"
                )));
            }
        }
        Ok(())
    }

    /// Validate a component set that carries only a fan: a `pump` override
    /// is refused, naming the field.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] on a range violation or an inapplicable
    /// `pump`.
    pub fn validate_fan_only(&self, config_name: &str) -> crate::Result<()> {
        self.validate(config_name)?;
        if self.pump.is_some() {
            return Err(HaresError::Equipment(format!(
                "{config_name}: secondary_pf.pump is not applicable; this equipment \
                 has no circulation pump"
            )));
        }
        Ok(())
    }

    /// Validate a component set that carries only a pump: a `fan` override
    /// is refused, naming the field.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] on a range violation or an inapplicable
    /// `fan`.
    pub fn validate_pump_only(&self, config_name: &str) -> crate::Result<()> {
        self.validate(config_name)?;
        if self.fan.is_some() {
            return Err(HaresError::Equipment(format!(
                "{config_name}: secondary_pf.fan is not applicable; this equipment \
                 has no blower fan"
            )));
        }
        Ok(())
    }

    /// The fan-only projection: the `pump` field dropped, or `None` when no
    /// fan override is present. The heat-pump cooler mappers use it to carry
    /// the fan override into the inner central-AC config while applying the
    /// pump override on the outer unit.
    pub(crate) fn fan_only(self) -> Option<Self> {
        self.fan.map(|fan| Self {
            fan: Some(fan),
            pump: None,
        })
    }
}

/// Resolve the PLF cycling degradation coefficient (Cd) from config keys and
/// equipment-type defaults. Precedence:
///   1. Explicit key: "plf_cd" > "cooling_cd" > "cd"
///   2. Derived from speed_control_mode, SEER, HSPF (equipment-type default)
///   3. Parameter `default_cd` (typically `DEFAULT_PLF_DEGRADATION_COEFF`)
///
/// The startup capacity ramp Cd is handled separately via the `"startup_cd"` key
/// and defaults to `DEFAULT_STARTUP_CD` (0.0), matching OCHRE's opt-in startup
/// degradation behaviour.
///
/// OCHRE utils/equipment.py:470-500 `calc_c_d` uses the identical decision table.
/// Variable-speed: 0.0; two-speed: 0.11; single-speed: SEER < 13 -> 0.20, else 0.07
/// (cooling) or HSPF < 7 -> 0.20, else 0.11 (heating).
pub(super) fn resolve_cd(
    config: &EquipmentConfig,
    speed_mode: SpeedControlMode,
    rated_seer: Option<f64>,
    rated_hspf: Option<f64>,
    default_cd: f64,
) -> f64 {
    if let Some(cd) = extract_numeric(config, "plf_cd")
        .or_else(|| extract_numeric(config, "cooling_cd"))
        .or_else(|| extract_numeric(config, "cd"))
    {
        return cd;
    }
    match speed_mode {
        SpeedControlMode::VariableSpeedIdeal => 0.0,
        SpeedControlMode::TwoSpeedSetpoint
        | SpeedControlMode::TwoSpeedTime
        | SpeedControlMode::TwoSpeedAlternating => 0.11,
        SpeedControlMode::SingleSpeed => {
            let from_seer = rated_seer.map(|s| if s < 13.0 { 0.20 } else { 0.07 });
            let from_hspf = rated_hspf.map(|h| if h < 7.0 { 0.20 } else { 0.11 });
            from_seer.or(from_hspf).unwrap_or(default_cd)
        }
        SpeedControlMode::MultiSpeedInterpolated => default_cd,
    }
}

/// Shared duct configuration fields for heating/cooling equipment.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuctConfig {
    /// Heating duct distribution system efficiency (DSE), [0, 1].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "duct_dse",
        alias = "duct_distribution_efficiency"
    )]
    pub dse_heat: Option<f64>,
    /// Cooling duct distribution system efficiency (DSE), [0, 1].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dse_cool: Option<f64>,
    /// Explicit airflow in m^3/s/W for ducted heating equipment.
    ///
    /// When present, this carries the HPXML explicit airflow field through the
    /// typed furnace config so equipment init can skip nominal airflow defaults
    /// and airflow defect adjustments.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "duct_airflow_m3_s_per_w"
    )]
    pub airflow_m3_s_per_w: Option<f64>,
    /// Zone where duct losses are deposited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_zone_id: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_house_volume_m3: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_supply_leakage_frac: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_supply_area_m2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_supply_r_m2_k_w: Option<f64>,
    /// Summed supply duct conductance UA (W/K) across the distribution ducts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_supply_ua_w_k: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_return_leakage_frac: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_return_area_m2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_return_r_m2_k_w: Option<f64>,
    /// Summed return duct conductance UA (W/K) across the distribution ducts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_return_ua_w_k: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_zone_type: Option<String>,
    /// Site latitude in degrees used by the static ASHRAE 152 climate-station
    /// lookup. Absent standalone configs keep the legacy default site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_latitude_deg: Option<f64>,
    /// Site longitude in degrees paired with `duct_latitude_deg`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duct_longitude_deg: Option<f64>,
}

impl DuctConfig {
    /// Reject a zero `duct_zone_id` (zones are 1-indexed), invalid summed
    /// conductance, and a missing, non-finite, or out-of-range site coordinate
    /// pair.
    pub fn validate(&self, config_name: &str) -> crate::Result<()> {
        if self.duct_zone_id == Some(0) {
            return Err(HaresError::Equipment(format!(
                "invalid duct_zone_id value '0' for equipment '{config_name}': zone ids must be \
                 a finite integer in 1..={} (zones are 1-indexed)",
                u16::MAX
            )));
        }
        for (name, value) in [
            ("duct_supply_ua_w_k", self.duct_supply_ua_w_k),
            ("duct_return_ua_w_k", self.duct_return_ua_w_k),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || value < 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "{config_name}: {name} must be finite and non-negative, got {value}"
                )));
            }
        }
        match (self.duct_latitude_deg, self.duct_longitude_deg) {
            (None, None) => {}
            (Some(latitude_deg), Some(longitude_deg))
                if latitude_deg.is_finite()
                    && (-90.0..=90.0).contains(&latitude_deg)
                    && longitude_deg.is_finite()
                    && (-180.0..=180.0).contains(&longitude_deg) => {}
            (latitude_deg, longitude_deg) => {
                return Err(HaresError::Equipment(format!(
                    "{config_name}: duct_latitude_deg and duct_longitude_deg must be a \
                     finite coordinate pair within [-90, 90] and [-180, 180], got \
                     ({latitude_deg:?}, {longitude_deg:?})"
                )));
            }
        }
        Ok(())
    }
}

/// Read a typed JSON field value, or `None` for a raw payload or an absent
/// key. Shared by the curve-set loader and the numeric/text extractors.
pub(super) fn typed_value<'a>(
    config: &'a EquipmentConfig,
    key: &str,
) -> Option<&'a serde_json::Value> {
    match &config.payload {
        ConfigPayload::Typed { data, .. } => data
            .get(key)
            .or_else(|| data.get("setpoint").and_then(|sp| sp.get(key)))
            .or_else(|| data.get("ducts").and_then(|d| d.get(key)))
            .or_else(|| data.get("duct").and_then(|d| d.get(key))),
        ConfigPayload::Raw { .. } => None,
    }
}

/// Resolve the `{key}` schedule source from typed config. An absent key or an
/// explicit `null` is `Ok(None)`; a present payload that is not a valid
/// [`ScheduleSourceConfig`] fails naming the equipment, key, received value and
/// the serde error, so a malformed schedule cannot silently fall back to none.
fn extract_schedule_source(
    config: &EquipmentConfig,
    key: &str,
) -> crate::Result<Option<ScheduleSource>> {
    let Some(value) = typed_value(config, key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let source = serde_json::from_value::<ScheduleSourceConfig>(value.clone()).map_err(|err| {
        HaresError::Equipment(format!(
            "{}: {key} is not a valid schedule source ({value}): {err}",
            config.name
        ))
    })?;
    Ok(Some(source.into_runtime(
        &config.bldg_id.to_string(),
        &format!("{}:{key}", config.name),
    )))
}

#[cfg(not(test))]
pub(super) fn extract_numeric(config: &EquipmentConfig, key: &str) -> Option<f64> {
    typed_value(config, key).and_then(serde_json::Value::as_f64)
}

#[cfg(test)]
pub(super) fn extract_numeric(config: &EquipmentConfig, key: &str) -> Option<f64> {
    config
        .get_f64(key)
        .or_else(|| typed_value(config, key).and_then(serde_json::Value::as_f64))
}

#[cfg(not(test))]
pub(super) fn extract_text<'a>(config: &'a EquipmentConfig, key: &str) -> Option<&'a str> {
    typed_value(config, key).and_then(serde_json::Value::as_str)
}

#[cfg(test)]
pub(super) fn extract_text<'a>(config: &'a EquipmentConfig, key: &str) -> Option<&'a str> {
    config
        .get_str(key)
        .or_else(|| typed_value(config, key).and_then(serde_json::Value::as_str))
}

/// Read a curve string from `key`, reading `ConfigPayload::Raw` and
/// `ConfigPayload::Typed` identically in every build. The resolver writes
/// curve fields as typed JSON strings; custom-equipment configs carry them
/// as raw text values, and both must reach the shared curve loaders.
///
/// This sits here rather than inside any `init*` body so
/// `make check-no-magic-config` (which scans built-in init bodies for raw
/// config accessors) stays green.
pub(super) fn curve_text<'a>(config: &'a EquipmentConfig, key: &str) -> Option<&'a str> {
    config
        .get_str(key)
        .or_else(|| typed_value(config, key).and_then(serde_json::Value::as_str))
}

/// The stage count an explicit typed capacity table or mini-split expansion
/// establishes before the equipment wrapper initializes it. A custom ladder,
/// rather than the declared variable-speed count, is the curve-count contract
/// when a non-empty table is present. Empty stage arrays are ignored so they
/// fall through to the owning validator instead of reporting zero speeds early.
/// Mini-split heaters expand an absent or single-entry table to their explicit
/// fixed stage count, or to four stages when no fixed mode is declared,
/// matching `HeatPumpHeaterCore::init`.
pub(super) fn configured_curve_stage_count(
    config: &EquipmentConfig,
    equipment_type: HvacEquipmentType,
    fallback: usize,
) -> usize {
    if equipment_type == HvacEquipmentType::Other {
        return fallback;
    }
    let keys: &[&str] = if equipment_type.is_heating() {
        &["stage_heating_capacities_w"]
    } else {
        &["stage_cooling_capacities_w", "stage_capacities_w"]
    };
    let explicit_len = keys
        .iter()
        .find_map(|key| {
            typed_value(config, key)
                .and_then(serde_json::Value::as_array)
                .filter(|arr| !arr.is_empty())
        })
        .map(Vec::len);
    let is_mini_split = matches!(
        equipment_type,
        HvacEquipmentType::MiniSplitHeat | HvacEquipmentType::MiniSplitCool
    ) || typed_value(config, "is_mini_split")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
        || typed_value(config, "system_type").and_then(serde_json::Value::as_str)
            == Some("mini-split");
    if is_mini_split {
        // A mini-split defaults to four stages, but an explicit one- or
        // two-stage declaration keeps its declared count so the curve count
        // matches the ladder the equipment will build. The declaration is the
        // typed `speed_control_mode`; a legacy config that leaves it absent
        // keeps the four-stage mini-split default.
        let declared = typed_declared_speed_count(config);
        if equipment_type.is_heating() {
            match explicit_len {
                Some(len) if len >= 2 => len,
                _ => declared.unwrap_or(4),
            }
        } else {
            explicit_len.or(declared).unwrap_or(4)
        }
    } else if explicit_len.is_none()
        && !equipment_type.is_heating()
        && matches!(&config.payload, ConfigPayload::Typed { .. })
        && matches!(config.ochre_class.as_str(), "Air Conditioner" | "Room AC")
    {
        // CoolingCore's typed air-conditioner path uses one scalar capacity
        // when no stage table is present, irrespective of a contradictory
        // legacy number_of_speeds declaration. Raw custom HVAC retains its
        // declared fallback count.
        1
    } else {
        explicit_len.unwrap_or(fallback)
    }
}

#[cfg(not(test))]
pub(super) fn extract_bool(config: &EquipmentConfig, key: &str) -> Option<bool> {
    typed_value(config, key)
        .and_then(serde_json::Value::as_bool)
        .or_else(|| extract_numeric(config, key).map(|v| v > 0.0))
}

#[cfg(test)]
pub(super) fn extract_bool(config: &EquipmentConfig, key: &str) -> Option<bool> {
    config
        .get_bool(key)
        .or_else(|| typed_value(config, key).and_then(serde_json::Value::as_bool))
        .or_else(|| extract_numeric(config, key).map(|v| v > 0.0))
}

/// Build a `ScheduleSource` from typed config params for the given prefix ("heating" or "cooling").
///
/// Runtime direction is typed-only: callers should populate `{prefix}_setpoint_source`
/// with a serialized `ScheduleSourceConfig`. An absent key or an explicit `null`
/// is `Ok(None)`; a present payload that is not a valid source is an error.
pub(super) fn build_setpoint_source(
    config: &EquipmentConfig,
    prefix: &str,
) -> crate::Result<Option<ScheduleSource>> {
    let source_key = format!("{prefix}_setpoint_source");
    extract_schedule_source(config, &source_key)
}

/// Extract both setpoint sources, surfacing a malformed one through
/// [`build_setpoint_source`]'s contextual error. Absent keys and explicit
/// nulls stay `Ok(())`.
fn validate_setpoint_sources(config: &EquipmentConfig) -> crate::Result<()> {
    build_setpoint_source(config, "heating")?;
    build_setpoint_source(config, "cooling")?;
    Ok(())
}

/// Deserialize a built-in HVAC typed config, surfacing a malformed
/// `{prefix}_setpoint_source` through the contextual source parser.
///
/// A malformed nested source fails the whole-config deserialization with a
/// generic unknown-field error; when the typed parse fails, this re-runs the
/// source extraction so its contextual error wins. A typed failure unrelated
/// to the source keeps its own error, and valid configs pay no extra parse.
pub(super) fn require_typed_with_source_context<T: EquipmentTypedConfig>(
    config: &EquipmentConfig,
    label: &str,
) -> crate::Result<T> {
    match config.require_typed::<T>(label) {
        Ok(typed) => Ok(typed),
        Err(typed_err) => {
            validate_setpoint_sources(config)?;
            Err(typed_err)
        }
    }
}

/// Read a bounds pair from `min_key`/`max_key`, falling back to `default`
/// per endpoint.
///
/// The resolved interval is validated fail-closed: `f64::clamp(lo, hi)`
/// panics on an inverted or `NaN` bound, so a non-finite endpoint or a
/// `lo > hi` pair is an equipment error naming both keys rather than a
/// runtime panic.
pub(super) fn load_bounds_pair(
    config: &EquipmentConfig,
    min_key: &str,
    max_key: &str,
    default: (f64, f64),
) -> crate::Result<(f64, f64)> {
    let lo = extract_numeric(config, min_key).unwrap_or(default.0);
    let hi = extract_numeric(config, max_key).unwrap_or(default.1);
    if !lo.is_finite() || !hi.is_finite() || lo > hi {
        return Err(HaresError::Equipment(format!(
            "{min_key} ({lo}) and {max_key} ({hi}) must be finite with \
             {min_key} <= {max_key}"
        )));
    }
    Ok((lo, hi))
}

/// Fail-closed validation of an optional load fraction.
///
/// A load fraction controls metered output and, for symmetric heating,
/// delivered output, so a value that is non-finite or outside `[0.0, 1.0]`
/// is a configuration error rather than a value to clamp:
/// `f64::NAN.clamp(0.0, 1.0)` returns `NAN`, which would silently poison
/// every energy figure the fraction scales. Absent (`None`)
/// leaves the caller's default in place, and the inclusive endpoints `0.0`
/// and `1.0` are valid (HPXML `Fraction_simple` is `[0, 1]`).
///
/// `owner` names the config or equipment the field belongs to and `field`
/// names the fraction key, so the error identifies the offending input.
pub(crate) fn validate_load_fraction(
    owner: &str,
    field: &str,
    value: Option<f64>,
) -> crate::Result<()> {
    if let Some(f) = value
        && (!f.is_finite() || !(0.0..=1.0).contains(&f))
    {
        return Err(HaresError::Equipment(format!(
            "{owner}: {field} must be finite and in [0.0, 1.0], got {f}"
        )));
    }
    Ok(())
}

/// The bounds a load-fraction field publishes: inclusive `[0.0, 1.0]`,
/// matching [`validate_load_fraction`]'s acceptance. Shared by the HVAC
/// schema rows; the schema tests pin them to the runtime contract.
pub(crate) const LOAD_FRACTION_BOUNDS: Option<hares_types::Bounds> = Some(hares_types::Bounds {
    min: Some(0.0),
    max: Some(1.0),
    min_exclusive: false,
    max_exclusive: false,
});

/// Fail-closed validation of a resistance heater's energy input ratio.
///
/// EIR is electric input power divided by delivered thermal output, so a
/// non-finite or non-positive value is meaningless and, for a `NaN`, silently
/// disables the comparisons that guard the equipment's power draw. `owner`
/// names the config so the error identifies the offending input.
pub(super) fn validate_eir(owner: &str, eir: f64) -> crate::Result<()> {
    if !eir.is_finite() || eir <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "{owner}: eir must be finite and greater than 0, got {eir}"
        )));
    }
    Ok(())
}

/// Fail-closed validation of an optional non-negative physical quantity.
fn validate_non_negative_opt(owner: &str, field: &str, value: Option<f64>) -> crate::Result<()> {
    if let Some(v) = value
        && (!v.is_finite() || v < 0.0)
    {
        return Err(HaresError::Equipment(format!(
            "{owner}: {field} must be finite and non-negative, got {v}"
        )));
    }
    Ok(())
}

/// Fail-closed validation of a blower's specific fan power [W/(m^3/s)].
///
/// Specific fan power is a non-negative physical quantity, so a non-finite or
/// negative value is rejected while `0.0` stays valid: a gravity furnace has
/// no blower and must not fall back to the default. `owner` names the config
/// and `field` the key so the error identifies the offending input.
pub(crate) fn validate_specific_fan_power(
    owner: &str,
    field: &str,
    value: Option<f64>,
) -> crate::Result<()> {
    validate_non_negative_opt(owner, field, value)
}

/// Fail-closed validation of an absolute blower or circulation-pump power [W].
///
/// Auxiliary fan/pump power is a non-negative physical quantity, so a
/// non-finite or negative value is rejected while `0.0` stays valid (no
/// blower or pump draw). `owner` names the config and `field` the key so the
/// error identifies the offending input.
pub(crate) fn validate_fan_power_w(
    owner: &str,
    field: &str,
    value: Option<f64>,
) -> crate::Result<()> {
    validate_non_negative_opt(owner, field, value)
}

/// Fail-closed validation of an explicit blower design airflow [m^3/s].
///
/// An explicit design airflow must be finite and strictly positive; the
/// equipment init separately checks that it covers the unit's own maximum
/// airflow.
pub(crate) fn validate_design_airflow_m3_s(owner: &str, value: Option<f64>) -> crate::Result<()> {
    if let Some(v) = value
        && (!v.is_finite() || v <= 0.0)
    {
        return Err(HaresError::Equipment(format!(
            "{owner}: design_airflow_m3_s must be finite and positive, got {v}"
        )));
    }
    Ok(())
}

/// Resolve the blower's design airflow [m^3/s] from an optional explicit
/// override and the unit's own maximum primary-stage airflow.
///
/// An explicit value below the unit's own maximum airflow by more than a
/// small relative tolerance would push a primary stage past the design point
/// in the cubic affinity law, so it fails closed. An absent value defaults to
/// the unit's own maximum airflow, keeping a standalone unit's rated point
/// linear.
pub(crate) fn resolve_design_airflow_m3_s(
    owner: &str,
    explicit: Option<f64>,
    own_max_airflow_m3_s: f64,
) -> crate::Result<f64> {
    match explicit {
        Some(v) => {
            if !v.is_finite() || v <= 0.0 {
                return Err(HaresError::Equipment(format!(
                    "{owner}: design_airflow_m3_s must be finite and positive, got {v}"
                )));
            }
            if v < own_max_airflow_m3_s * (1.0 - 1e-6) {
                return Err(HaresError::Equipment(format!(
                    "{owner}: design_airflow_m3_s {v} is below the unit's own maximum \
                     primary-stage airflow {own_max_airflow_m3_s} m3/s; the shared \
                     design airflow must cover every primary stage"
                )));
            }
            Ok(v)
        }
        None => Ok(own_max_airflow_m3_s),
    }
}

/// Fail-closed validation that an explicit `speed_control_mode` agrees with
/// the declared stage count and any per-stage tables.
///
/// A mode that fixes the stage count ([`SpeedControlMode::SingleSpeed`] and
/// the two-speed modes) must match `number_of_speeds` and every present
/// stage table; a contradiction would otherwise let the equipment select a
/// control mode its own stage ladder cannot execute. The continuous modes
/// impose no stage-count contract beyond the equipment's own ladder.
pub(super) fn validate_speed_control_consistency(
    owner: &str,
    mode: Option<SpeedControlMode>,
    number_of_speeds: u8,
    stage_tables: &[(&str, Option<&[f64]>)],
) -> crate::Result<()> {
    let Some(expected) = mode.and_then(SpeedControlMode::declared_stage_count) else {
        return Ok(());
    };
    if number_of_speeds != expected {
        return Err(HaresError::Equipment(format!(
            "{owner}: speed_control_mode {mode:?} fixes {expected} speed stage(s) \
             but number_of_speeds is {number_of_speeds}"
        )));
    }
    for (field, table) in stage_tables {
        if let Some(table) = table
            && table.len() != expected as usize
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: speed_control_mode {mode:?} fixes {expected} speed stage(s) \
                 but {field} has {}",
                table.len()
            )));
        }
    }
    Ok(())
}

/// The stage count an explicit typed `speed_control_mode` fixes, when it fixes
/// one.
///
/// `None` when the field is absent or names a continuous mode; a legacy config
/// that leaves it absent keeps its equipment's own default. The one- and
/// two-speed modes pin the stage ladder and must agree with it.
pub(super) fn typed_declared_speed_count(config: &EquipmentConfig) -> Option<usize> {
    let value = typed_value(config, "speed_control_mode")?;
    let mode: SpeedControlMode = serde_json::from_value(value.clone()).ok()?;
    mode.declared_stage_count().map(|n| n as usize)
}

pub(super) fn parse_speed_control_mode(
    config: &EquipmentConfig,
) -> crate::Result<SpeedControlMode> {
    let from_text = config.get_str("speed_control_mode").map(normalize_ascii);
    if let Some(value) = from_text {
        return match value.as_str() {
            "single" | "single_speed" | "single-speed" => Ok(SpeedControlMode::SingleSpeed),
            "two" | "two_speed" | "two-speed" | "two_speed_setpoint" => {
                Ok(SpeedControlMode::TwoSpeedSetpoint)
            }
            "two_speed_time" | "two-speed-time" | "time" => Ok(SpeedControlMode::TwoSpeedTime),
            "two_speed_alternating" | "two-speed-alternating" | "time2" | "alternating" => {
                Ok(SpeedControlMode::TwoSpeedAlternating)
            }
            "four"
            | "four_speed"
            | "four-speed"
            | "multi_speed"
            | "multi-speed"
            | "multi_speed_interpolated" => Ok(SpeedControlMode::MultiSpeedInterpolated),
            "variable" | "variable_speed" | "variable-speed" | "ideal" => {
                Ok(SpeedControlMode::VariableSpeedIdeal)
            }
            _ => Err(HaresError::Equipment(format!(
                "unrecognised speed_control_mode '{value}'; \
                 expected one of: single, single_speed, single-speed, two, two_speed, two-speed, \
                 two_speed_setpoint, two_speed_time, two-speed-time, time, two_speed_alternating, \
                 two-speed-alternating, time2, alternating, four, four_speed, four-speed, \
                 multi_speed, multi-speed, multi_speed_interpolated, variable, variable_speed, \
                 variable-speed, ideal"
            ))),
        };
    }
    match config.get_f64("speed_control_mode") {
        None => Ok(SpeedControlMode::SingleSpeed),
        Some(1.0) => Ok(SpeedControlMode::SingleSpeed),
        Some(2.0) => Ok(SpeedControlMode::TwoSpeedSetpoint),
        Some(4.0) => Ok(SpeedControlMode::MultiSpeedInterpolated),
        Some(3.0) | Some(0.0) => Ok(SpeedControlMode::VariableSpeedIdeal),
        Some(v) => Err(HaresError::Equipment(format!(
            "unrecognised numeric speed_control_mode {v}; expected one of: 0, 1, 2, 3, 4"
        ))),
    }
}

/// The two resolver-emitted curve shapes: a flat coefficient list or one
/// nested list per curve. Deserializing both through `serde_json` keeps
/// bracket balancing and trailing-garbage rejection in the established parser.
#[derive(Deserialize)]
#[serde(untagged)]
enum BracketedCoefficients {
    Flat(Vec<f64>),
    Nested(Vec<Vec<f64>>),
}

/// Parse a bracketed JSON coefficient list or a legacy comma/space-separated
/// list. Every token must be a finite float; malformed text is an equipment
/// error rather than a separator to skip.
fn parse_f64_numbers(raw: &str, nested_row_width: usize) -> crate::Result<Vec<f64>> {
    let raw = raw.trim();
    if !raw.bytes().any(|byte| byte.is_ascii_digit()) {
        return Ok(Vec::new());
    }
    let numbers = if raw.starts_with('[') {
        let curves: BracketedCoefficients = serde_json::from_str(raw).map_err(|err| {
            HaresError::Equipment(format!(
                "invalid coefficient list (coefficients must be finite): {err}"
            ))
        })?;
        match curves {
            BracketedCoefficients::Flat(numbers) => numbers,
            BracketedCoefficients::Nested(curves) => {
                for (row, curve) in curves.iter().enumerate() {
                    if curve.len() != nested_row_width {
                        return Err(HaresError::Equipment(format!(
                            "nested coefficient row {row} has {}, expected {nested_row_width}",
                            curve.len()
                        )));
                    }
                }
                curves.into_iter().flatten().collect()
            }
        }
    } else {
        raw.split(|ch: char| ch == ',' || ch.is_whitespace())
            .filter(|token| !token.is_empty())
            .map(|token| {
                token.parse::<f64>().map_err(|err| {
                    HaresError::Equipment(format!("invalid coefficient '{token}': {err}"))
                })
            })
            .collect::<crate::Result<Vec<_>>>()?
    };
    if let Some(value) = numbers.iter().find(|value| !value.is_finite()) {
        return Err(HaresError::Equipment(format!(
            "coefficient must be finite, got {value}"
        )));
    }
    Ok(numbers)
}

pub(super) fn parse_biquadratic_list(raw: &str) -> crate::Result<Vec<[f64; 6]>> {
    let numbers = parse_f64_numbers(raw, 6)?;
    if numbers.is_empty() {
        return Err(HaresError::Equipment(
            "biquadratic coefficient list contained zero parseable coefficients".to_string(),
        ));
    }
    if !numbers.len().is_multiple_of(6) {
        return Err(HaresError::Equipment(format!(
            "biquadratic coefficient count must be multiple of 6, got {}",
            numbers.len()
        )));
    }
    Ok(numbers.as_chunks::<6>().0.to_vec())
}

/// Parse a list of `[a, b, c]` quadratics, the shared shape behind the
/// per-stage PLR coefficients and the flow-fraction curves. `key` names the
/// config key in the error a malformed list produces.
pub(super) fn parse_f64_triples(raw: &str, key: &str) -> crate::Result<Vec<[f64; 3]>> {
    let numbers = parse_f64_numbers(raw, 3)?;
    if numbers.is_empty() {
        return Err(HaresError::Equipment(format!(
            "{key} contained zero parseable coefficients"
        )));
    }
    if !numbers.len().is_multiple_of(3) {
        return Err(HaresError::Equipment(format!(
            "{key} must be a multiple of 3 values, got {}",
            numbers.len()
        )));
    }
    Ok(numbers.as_chunks::<3>().0.to_vec())
}

/// Load a list of `[a, b, c]` quadratics from `key`, reading
/// `ConfigPayload::Raw` and `ConfigPayload::Typed` alike. `None` when the
/// key is absent or blank.
pub(super) fn load_triple_curves(
    config: &EquipmentConfig,
    key: &str,
) -> crate::Result<Option<Vec<[f64; 3]>>> {
    let Some(raw) = curve_text(config, key) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_f64_triples(raw, key)?))
}

pub(super) fn load_biquadratic_coeffs(
    config: &EquipmentConfig,
    key: &str,
) -> crate::Result<Vec<[f64; 6]>> {
    if let Some(raw) = curve_text(config, key) {
        return parse_biquadratic_list(raw);
    }

    let mut curves = Vec::new();
    let mut curve_index = 0usize;
    loop {
        let mut coeffs = [0.0; 6];
        let mut any = false;
        for (coeff_index, slot) in coeffs.iter_mut().enumerate() {
            let coeff_key = format!("{key}_{curve_index}_{coeff_index}");
            if let Some(value) = config.get_f64(&coeff_key) {
                any = true;
                *slot = value;
            } else if any {
                return Err(HaresError::Equipment(format!(
                    "missing coefficient {coeff_key}"
                )));
            }
        }
        if !any {
            break;
        }
        curves.push(coeffs);
        curve_index += 1;
    }

    if curves.is_empty() {
        Ok(vec![DEFAULT_BIQUADRATIC_COEFFS])
    } else {
        Ok(curves)
    }
}

/// Load the split per-stage biquadratic keys the HPXML resolver writes
/// (`capacity_biquadratic_coeffs` and `eir_biquadratic_coeffs`), interleaved
/// as `[cap_0, eir_0, cap_1, eir_1, ...]`. This is the sole implementation
/// of the split-key parse, so the equipment wrapper and the AC path cannot
/// drift apart.
///
/// Both keys must be present with the same per-speed curve count; a count
/// mismatch or a one-sided pair is a configuration error. `None` when
/// neither key carries curves.
pub(super) fn load_split_biquadratic_curves(
    config: &EquipmentConfig,
) -> crate::Result<Option<Vec<[f64; 6]>>> {
    let cap_curves = curve_text(config, "capacity_biquadratic_coeffs")
        .map(parse_biquadratic_list)
        .transpose()?
        .unwrap_or_default();
    let eir_curves = curve_text(config, "eir_biquadratic_coeffs")
        .map(parse_biquadratic_list)
        .transpose()?
        .unwrap_or_default();

    if cap_curves.is_empty() && eir_curves.is_empty() {
        return Ok(None);
    }
    if !cap_curves.is_empty() && !eir_curves.is_empty() && cap_curves.len() != eir_curves.len() {
        return Err(HaresError::Equipment(format!(
            "capacity_biquadratic_coeffs has {} speed(s) but eir_biquadratic_coeffs has {} speed(s); per-speed cap/EIR curve counts must match",
            cap_curves.len(),
            eir_curves.len()
        )));
    }
    if cap_curves.is_empty() {
        return Err(HaresError::Equipment(format!(
            "eir_biquadratic_coeffs has {} speed(s) but no capacity_biquadratic_coeffs provided; per-speed cap/EIR curves must both be present or both absent",
            eir_curves.len()
        )));
    }
    if eir_curves.is_empty() {
        return Err(HaresError::Equipment(format!(
            "capacity_biquadratic_coeffs has {} speed(s) but no eir_biquadratic_coeffs provided; per-speed cap/EIR curves must both be present or both absent",
            cap_curves.len()
        )));
    }

    let n_stages = cap_curves.len();
    let mut interleaved = Vec::with_capacity(n_stages * 2);
    for (cap, eir) in cap_curves.iter().zip(eir_curves.iter()) {
        interleaved.push(*cap);
        interleaved.push(*eir);
    }
    Ok(Some(interleaved))
}

/// The the duct distribution config's fields as the input schema publishes them.
impl hares_types::DescribeFields for DuctConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        crate::describe_fields::field_schemas::<Self>(&[
            (
                "dse_heat",
                hares_types::FieldMeta {
                    description: Some("the heating duct distribution system efficiency"),
                    ..Default::default()
                },
            ),
            (
                "duct_distribution_efficiency",
                hares_types::FieldMeta {
                    description: Some(
                        "the duct_distribution_efficiency setting of the duct distribution config",
                    ),
                    ..Default::default()
                },
            ),
            (
                "duct_dse",
                hares_types::FieldMeta {
                    description: Some("the duct_dse setting of the duct distribution config"),
                    ..Default::default()
                },
            ),
            (
                "dse_cool",
                hares_types::FieldMeta {
                    description: Some("the cooling duct distribution system efficiency"),
                    ..Default::default()
                },
            ),
            (
                "duct_airflow_m3_s_per_w",
                hares_types::FieldMeta {
                    description: Some("the explicit duct airflow, m3/s/W"),
                    ..Default::default()
                },
            ),
            (
                "duct_zone_id",
                hares_types::FieldMeta {
                    description: Some("the zone the duct losses deposit in"),
                    ..Default::default()
                },
            ),
            (
                "duct_house_volume_m3",
                hares_types::FieldMeta {
                    description: Some("the house volume the duct leakage normalises against, m3"),
                    ..Default::default()
                },
            ),
            (
                "duct_supply_leakage_frac",
                hares_types::FieldMeta {
                    description: Some("the supply duct's leakage fraction"),
                    ..Default::default()
                },
            ),
            (
                "duct_supply_area_m2",
                hares_types::FieldMeta {
                    description: Some("the supply duct's surface area, m2"),
                    ..Default::default()
                },
            ),
            (
                "duct_supply_r_m2_k_w",
                hares_types::FieldMeta {
                    description: Some("the supply duct's insulation R-value, m2 K/W"),
                    ..Default::default()
                },
            ),
            (
                "duct_supply_ua_w_k",
                hares_types::FieldMeta {
                    description: Some("the summed supply duct conductance, W/K"),
                    ..Default::default()
                },
            ),
            (
                "duct_return_leakage_frac",
                hares_types::FieldMeta {
                    description: Some("the return duct's leakage fraction"),
                    ..Default::default()
                },
            ),
            (
                "duct_return_area_m2",
                hares_types::FieldMeta {
                    description: Some("the return duct's surface area, m2"),
                    ..Default::default()
                },
            ),
            (
                "duct_return_r_m2_k_w",
                hares_types::FieldMeta {
                    description: Some("the return duct's insulation R-value, m2 K/W"),
                    ..Default::default()
                },
            ),
            (
                "duct_return_ua_w_k",
                hares_types::FieldMeta {
                    description: Some("the summed return duct conductance, W/K"),
                    ..Default::default()
                },
            ),
            (
                "duct_zone_type",
                hares_types::FieldMeta {
                    description: Some("the zone type the duct losses deposit in"),
                    ..Default::default()
                },
            ),
            (
                "duct_latitude_deg",
                hares_types::FieldMeta {
                    description: Some("the site latitude for the ASHRAE 152 duct lookup, degrees"),
                    ..Default::default()
                },
            ),
            (
                "duct_longitude_deg",
                hares_types::FieldMeta {
                    description: Some("the site longitude for the ASHRAE 152 duct lookup, degrees"),
                    ..Default::default()
                },
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigPayload;

    fn typed_config(data: serde_json::Value) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "unit".to_owned(),
            "Air Conditioner".to_owned(),
            ConfigPayload::Typed {
                type_name: "Air Conditioner".to_owned(),
                version: 1,
                data,
            },
        )
    }

    fn raw_config(key: &str, value: &str) -> EquipmentConfig {
        let mut cfg = EquipmentConfig::default();
        cfg.test_extras_mut().insert(key.to_string(), value.into());
        cfg
    }

    /// Both split keys present with matching counts: capacity then EIR
    /// interleave one pair per stage, lowest stage first. Typed and raw
    /// payloads carrying the same text load identically.
    #[test]
    fn split_biquadratic_curves_load_from_typed_and_raw_alike() {
        let cap = "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]";
        let eir = "[[0.5,0,0,0,0,0],[0.6,0,0,0,0,0]]";
        let typed = typed_config(serde_json::json!({
            "capacity_biquadratic_coeffs": cap,
            "eir_biquadratic_coeffs": eir,
        }));
        let raw = {
            let mut cfg = EquipmentConfig::default();
            cfg.test_extras_mut()
                .insert("capacity_biquadratic_coeffs".to_string(), cap.into());
            cfg.test_extras_mut()
                .insert("eir_biquadratic_coeffs".to_string(), eir.into());
            cfg
        };
        for cfg in [&typed, &raw] {
            let curves = load_split_biquadratic_curves(cfg)
                .expect("split curves parse")
                .expect("split curves present");
            assert_eq!(curves.len(), 4, "2 capacity + 2 EIR curves interleave");
            assert_eq!(curves[0][0], 2.0);
            assert_eq!(curves[1][0], 0.5);
            assert_eq!(curves[2][0], 3.0);
            assert_eq!(curves[3][0], 0.6);
        }
    }

    #[test]
    fn split_biquadratic_curves_absent_returns_none() {
        let cfg = EquipmentConfig::default();
        assert!(
            load_split_biquadratic_curves(&cfg).unwrap().is_none(),
            "no split keys means no curve override"
        );
    }

    #[test]
    fn split_biquadratic_curve_count_mismatch_fails_closed() {
        let cfg = typed_config(serde_json::json!({
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0],[3.0,0,0,0,0,0]]",
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0]]",
        }));
        let err = load_split_biquadratic_curves(&cfg).expect_err("mismatched counts must fail");
        assert!(
            err.to_string()
                .contains("per-speed cap/EIR curve counts must match"),
            "got: {err}"
        );
    }

    #[test]
    fn split_biquadratic_one_sided_pair_fails_closed() {
        let cap_only = typed_config(serde_json::json!({
            "capacity_biquadratic_coeffs": "[[2.0,0,0,0,0,0]]",
        }));
        let err = load_split_biquadratic_curves(&cap_only).expect_err("cap without eir must fail");
        assert!(
            err.to_string()
                .contains("no eir_biquadratic_coeffs provided"),
            "got: {err}"
        );

        let eir_only = typed_config(serde_json::json!({
            "eir_biquadratic_coeffs": "[[0.5,0,0,0,0,0]]",
        }));
        let err = load_split_biquadratic_curves(&eir_only).expect_err("eir without cap must fail");
        assert!(
            err.to_string()
                .contains("no capacity_biquadratic_coeffs provided"),
            "got: {err}"
        );
    }

    /// The PLR coefficients and the flow-fraction curves share the triple
    /// parser: a typed payload carrying them reads exactly like a raw one.
    #[test]
    fn triple_curves_load_from_typed_and_raw_alike() {
        let text = "[0.72, 0.28, 0.0, 0.8, 0.2, 0.0]";
        let typed = typed_config(serde_json::json!({ "eir_plr_coefficients": text }));
        let raw = raw_config("eir_plr_coefficients", text);
        for cfg in [&typed, &raw] {
            let curves = load_triple_curves(cfg, "eir_plr_coefficients")
                .expect("triple list parses")
                .expect("triple list present");
            assert_eq!(curves, vec![[0.72, 0.28, 0.0], [0.8, 0.2, 0.0]]);
        }
    }

    #[test]
    fn triple_curves_malformed_fails_closed() {
        let cfg = typed_config(serde_json::json!({ "cap_ff_coeffs": "[1.0, 0.0]" }));
        let err =
            load_triple_curves(&cfg, "cap_ff_coeffs").expect_err("a partial triple must fail");
        assert!(
            err.to_string().contains("must be a multiple of 3"),
            "got: {err}"
        );
    }

    #[test]
    fn triple_curves_accept_legacy_whitespace_separated_list() {
        let curves = parse_f64_triples("0.72 0.28 0.0", "eir_plr_coefficients")
            .expect("legacy whitespace-separated coefficients remain supported");
        assert_eq!(curves, vec![[0.72, 0.28, 0.0]]);
    }

    #[test]
    fn triple_curves_reject_trailing_garbage() {
        let err = parse_f64_triples("[[1.0, 0.0, 0.0]] trailing", "cap_ff_coeffs")
            .expect_err("trailing text is not a valid coefficient list");
        assert!(
            err.to_string().contains("invalid coefficient"),
            "the error must identify the malformed input, got: {err}"
        );
    }

    #[test]
    fn nested_curve_rows_reject_regrouped_coefficients() {
        let malformed = "[[1.0, 0.0], [0.0, 0.0, 0.0, 0.0]]";
        let biquadratic = parse_biquadratic_list(malformed)
            .expect_err("a nested biquadratic row must contain exactly six coefficients");
        assert!(
            biquadratic.to_string().contains("expected 6"),
            "the error must name the biquadratic row width, got: {biquadratic}"
        );

        let triple = parse_f64_triples(malformed, "cap_ff_coeffs")
            .expect_err("a nested quadratic row must contain exactly three coefficients");
        assert!(
            triple.to_string().contains("expected 3"),
            "the error must name the quadratic row width, got: {triple}"
        );
    }

    #[test]
    fn triple_curves_absent_or_blank_is_none() {
        let absent = typed_config(serde_json::json!({}));
        assert!(
            load_triple_curves(&absent, "cap_ff_coeffs")
                .unwrap()
                .is_none()
        );
        let blank = typed_config(serde_json::json!({ "cap_ff_coeffs": "  " }));
        assert!(
            load_triple_curves(&blank, "cap_ff_coeffs")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn curve_text_reads_typed_and_raw_alike() {
        let typed = typed_config(serde_json::json!({ "biquadratic_coeffs": "typed text" }));
        assert_eq!(curve_text(&typed, "biquadratic_coeffs"), Some("typed text"));
        let raw = raw_config("biquadratic_coeffs", "raw text");
        assert_eq!(curve_text(&raw, "biquadratic_coeffs"), Some("raw text"));
        assert_eq!(curve_text(&typed, "absent"), None);
    }

    /// A bounds pair with an inverted or non-finite endpoint is refused rather
    /// than reaching `f64::clamp`, which panics on such input.
    #[test]
    fn load_bounds_pair_rejects_inverted_and_non_finite_bounds() {
        let cases = [
            ("inverted", 30.0, 10.0),
            ("nan lo", f64::NAN, 10.0),
            ("nan hi", 10.0, f64::NAN),
            ("infinite hi", 10.0, f64::INFINITY),
        ];
        for (label, lo, hi) in cases {
            let mut cfg = EquipmentConfig::default();
            cfg.test_extras_mut().insert("lo".to_string(), lo.into());
            cfg.test_extras_mut().insert("hi".to_string(), hi.into());
            let err = load_bounds_pair(&cfg, "lo", "hi", (0.0, 1.0))
                .expect_err(&format!("{label} must fail closed"));
            assert!(
                err.to_string().contains("lo") && err.to_string().contains("hi"),
                "{label}: the error names both keys; got {err}"
            );
        }
    }

    /// Absent endpoints fall back to the default pair.
    #[test]
    fn load_bounds_pair_defaults_absent_endpoints() {
        let cfg = typed_config(serde_json::json!({}));
        let bounds = load_bounds_pair(&cfg, "lo", "hi", (-5.0, 5.0)).expect("defaults are valid");
        assert_eq!(bounds, (-5.0, 5.0));
    }

    /// Every present power factor is finite and strictly in `(0.0, 1.0]`:
    /// `0.0` (the reactive-off sentinel), a negative, a value above one, and
    /// a non-finite value are all refused, naming the component.
    #[test]
    fn secondary_pf_rejects_out_of_range_and_non_finite_values() {
        for (label, pf) in [
            ("zero", 0.0),
            ("negative", -0.1),
            ("above one", 1.01),
            ("nan", f64::NAN),
            ("infinite", f64::INFINITY),
        ] {
            let config = SecondaryMotorPfConfig {
                fan: Some(pf),
                pump: None,
            };
            let err = config
                .validate("TestConfig")
                .expect_err(&format!("{label} must fail closed"));
            let message = err.to_string();
            assert!(
                message.contains("secondary_pf.fan") && message.contains("TestConfig"),
                "{label}: the error names the config and the component; got {message}"
            );
        }
        for (label, pf) in [("one", 1.0), ("unity", 0.5)] {
            let config = SecondaryMotorPfConfig {
                fan: Some(pf),
                pump: None,
            };
            config
                .validate("TestConfig")
                .unwrap_or_else(|err| panic!("{label} is in range: {err}"));
        }
    }

    /// A fan-only component set refuses a `pump` override and accepts a
    /// `fan` override; a pump-only set is the mirror image.
    #[test]
    fn secondary_pf_fan_only_and_pump_only_reject_the_other_component() {
        let fan = SecondaryMotorPfConfig {
            fan: Some(0.9),
            pump: None,
        };
        let pump = SecondaryMotorPfConfig {
            fan: None,
            pump: Some(0.9),
        };
        fan.validate_fan_only("FanUnit").expect("fan accepted");
        pump.validate_pump_only("PumpUnit").expect("pump accepted");
        let err = pump
            .validate_fan_only("FanUnit")
            .expect_err("pump refused on a fan-only unit");
        assert!(err.to_string().contains("secondary_pf.pump"), "{err}");
        let err = fan
            .validate_pump_only("PumpUnit")
            .expect_err("fan refused on a pump-only unit");
        assert!(err.to_string().contains("secondary_pf.fan"), "{err}");
    }

    /// The fan-only projection drops the pump field and is `None` when no fan
    /// override is present.
    #[test]
    fn secondary_pf_fan_only_projection_drops_pump() {
        let both = SecondaryMotorPfConfig {
            fan: Some(0.9),
            pump: Some(0.8),
        };
        assert_eq!(
            both.fan_only(),
            Some(SecondaryMotorPfConfig {
                fan: Some(0.9),
                pump: None
            })
        );
        assert_eq!(
            SecondaryMotorPfConfig {
                fan: None,
                pump: Some(0.8)
            }
            .fan_only(),
            None
        );
    }

    /// An unknown nested key is a deserialization error, so a corrupt
    /// override fails closed rather than being silently dropped.
    #[test]
    fn secondary_pf_rejects_unknown_fields() {
        let err = serde_json::from_value::<SecondaryMotorPfConfig>(
            serde_json::json!({"fan": 0.9, "not_a_component": 0.5}),
        )
        .expect_err("an unknown key is rejected");
        assert!(
            err.to_string().contains("not_a_component"),
            "the error names the unknown key; got {err}"
        );
    }

    /// The duct distribution schema publishes the summed supply/return UA
    /// fields beside the per-side geometry and leakage keys.
    #[test]
    fn duct_config_schema_publishes_the_summed_ua_fields() {
        use hares_types::DescribeFields;

        let fields = DuctConfig::fields();
        for name in ["duct_supply_ua_w_k", "duct_return_ua_w_k"] {
            let field = fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the DuctConfig schema publishes {name}"));
            assert_eq!(field.default, serde_json::Value::Null);
        }
    }
}
