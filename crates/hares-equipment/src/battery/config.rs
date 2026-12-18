//! Typed configuration for battery storage equipment.

use serde::{Deserialize, Serialize};

use hares_types::{BmsMode, BusId, GridExportRule, HaresError, IslandTransfer};

use crate::config::EquipmentTypedConfig;
use crate::pv::config::{DcPvConfig, PV_DC_AC_RATIO_MAX, PV_DC_AC_RATIO_MIN};

/// Default PV DC -> battery cell DC/DC efficiency. NREL SAM SSC
/// `shared/lib_battery_powerflow.cpp` uses `singlePointEfficiencyDCToDC =
/// 0.99`; set 0.98 to reproduce DiOrio, Freeman, & Blair 2018 Table 1.
pub const DEFAULT_DC_DC_EFFICIENCY: f64 = 0.99;

/// Typed configuration for a residential battery storage system.
///
/// `inverter_efficiency` is the one-way charge/discharge efficiency as a
/// fraction in (0, 1]. HPXML resolvers convert round-trip efficiency to
/// one-way by applying `sqrt()` once before constructing this struct.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatteryConfig {
    // Identity
    pub equipment_id: Option<u32>,
    pub zone_id: Option<u16>,

    // Core energy / power, SI (J, W)
    pub capacity_j: f64,
    pub max_charge_w: f64,
    pub max_discharge_w: f64,

    // Pack topology
    pub n_series: Option<u32>,
    pub n_parallel: Option<u32>,
    pub ah_cell: Option<f64>,
    pub v_cell: Option<f64>,
    pub cell_resistance_ohm: Option<f64>,
    /// Target pack voltage (V). Overrides the hardcoded 350 V used for
    /// ah_cell/v_cell topology derivation.
    pub pack_voltage_v: Option<f64>,

    // Chemistry
    pub chemistry: Option<String>,

    // Standby / self-discharge
    pub standby_power_w: Option<f64>,
    pub self_discharge_pct_per_day: Option<f64>,

    // SOC bounds and initial state
    pub min_soc: Option<f64>,
    pub max_soc: Option<f64>,
    pub initial_soc: Option<f64>,
    /// Initial cell temperature (°C). When `None`, the temperature is derived
    /// from the zone or ambient environment. When `Some`, overrides the
    /// ambient derivation to allow warm-start or cold-start scenarios.
    pub initial_cell_temp_c: Option<f64>,

    // Limits
    pub import_limit_w: Option<f64>,
    pub export_limit_w: Option<f64>,

    // DC-coupled hybrid PV (DC side only). `None` = AC-coupled storage.
    // The nested block carries only DC-side array/optical fields; the AC-only
    // PV fields are unrepresentable there (`deny_unknown_fields`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_pv: Option<DcPvConfig>,
    /// The shared inverter's AC active-power limit `[W]`. Required finite and
    /// greater than 0 when `dc_pv` is set; rejected on an AC-coupled battery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inverter_ac_limit_w: Option<f64>,
    /// The PV DC -> battery cell DC/DC efficiency, in (0, 1]. Defaults to
    /// [`DEFAULT_DC_DC_EFFICIENCY`] when `dc_pv` is set; rejected on an
    /// AC-coupled battery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dc_dc_efficiency: Option<f64>,

    // Heater
    pub heater_power_w: Option<f64>,
    pub heater_threshold_c: Option<f64>,

    // Thermal model
    pub min_discharge_temp_c: Option<f64>,
    pub full_power_temp_c: Option<f64>,
    pub min_charge_temp_c: Option<f64>,
    pub cell_thermal_mass_j_per_k: Option<f64>,
    pub cell_ua_w_per_k: Option<f64>,

    // Efficiency -- one-way charge/discharge efficiency.
    // Overridden per-direction by charge_efficiency / discharge_efficiency.
    pub inverter_efficiency: Option<f64>,
    pub charge_efficiency: Option<f64>,
    pub discharge_efficiency: Option<f64>,

    // BMS / grid rules (serialised as string, parsed at init). The
    // override may carry the legacy double-encoded JSON string
    // ("\"Manual\""), a bare variant identifier ("Manual"), or the typed
    // mode object ({"SelfConsumption": {...}}); the deserializer
    // canonicalizes all three to the string the parsers read.
    #[serde(default, deserialize_with = "deserialize_json_or_string")]
    pub bms_mode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_json_or_string")]
    pub grid_export_rule: Option<String>,
    // Reactive power / smart-inverter control (VPP / RL use cases).
    // power_factor defaults to 1.0 (no reactive); inverter_capacity_va
    // defaults to inverter_ac_limit_w for a hybrid, otherwise to
    // max(max_charge_w, max_discharge_w) at init time, and may not be
    // smaller than that active-power rating.
    pub power_factor: Option<f64>,
    pub inverter_capacity_va: Option<f64>,

    /// Whether the battery inverter can form an island bus during a utility
    /// outage. `None` (default) ⇒ true (grid-forming). Set `Some(false)` for
    /// grid-following-only batteries that cannot island the home even when
    /// charged and dischargeable.
    pub grid_forming: Option<bool>,

    /// The buses this battery's inverter output feeds during a utility
    /// outage. `None` (the default) means every declared bus (whole-home
    /// backup). `Some(list)` names one output component: the entries must be
    /// non-empty, duplicate-free, and either all MAIN or all non-main. A
    /// non-empty list may name a bus with no loads attached; that is a
    /// structured init warning, not an error, so incremental equipment
    /// ordering still assembles. An empty list is rejected: it would name a
    /// source with no output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backed_buses: Option<Vec<BusId>>,

    /// Whether this battery is an inline UPS running in bypass mode: while
    /// its AC input bus is energized (utility up or an upstream island), the
    /// downstream backed loads pass through with zero pack discharge, and on
    /// input loss the UPS islands its backed buses on stored energy. A
    /// bypass UPS is a pass-through device, so it carries no automatic
    /// control mode and never discharges on command while its input is live.
    #[serde(default)]
    pub bypass_mode: bool,

    /// The continuous active-power rating of the UPS's bypass path `[W]`.
    /// The adjusted gross downstream load is checked against this before the
    /// step commits storage; a breach fails closed with a typed invariant
    /// error and no SOC mutation. `None` leaves the pass-through unbounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_through_limit_w: Option<f64>,

    /// The one-way efficiency of the UPS's bypass path, in `(0, 1]`. `None`
    /// models an ideal switch (zero pass-through loss) and raises a
    /// structured init warning; `Some(eta)` books the raw input-side loss
    /// `D_pos * (1 / eta - 1)` on the AC input bus so the solver applies the
    /// ZIP load model once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_efficiency: Option<f64>,

    /// The maximum utility AC recharge power while in bypass `[W]`. `None`
    /// recharges up to `max_charge_w`; `Some(0.0)` disables utility AC
    /// recharge (DC-coupled PV still charges the pack); `Some(w)` caps the
    /// AC leg.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bypass_charge_limit_w: Option<f64>,

    /// How the inverter transfers onto an island when the utility drops:
    /// [`IslandTransfer::StepLag`] (the default, the documented one-step
    /// lag) or [`IslandTransfer::Immediate`], which forms the island on the
    /// outage's first step after the declared `switchover_ms` delay. The
    /// declared delay must complete within one timestep; the fit is checked
    /// fail-closed at dwelling assembly, where the timestep is known.
    #[serde(default)]
    pub island_transfer: IslandTransfer,

    // Actor-level dwell: minimum steps a mode/action must persist before it can change.
    // Defaults to 0 (no dwell enforcement) for backward compatibility.
    #[serde(default)]
    pub min_dwell_steps: usize,

    /// The inverter's grid-code response: a named `grid_code` (IEEE
    /// 1547 categories I/II/III, EN 50549-1, AS/NZS 4777.2 Region A,
    /// IEC 61727) or `custom`, or the legacy `category`, whose default
    /// trip tables, frequency-droop (frequency-Watt) parameters and
    /// enter-service criteria govern, operator-settable per parameter.
    /// `None` (the default)
    /// leaves the layer unconfigured: the inverter behaves as the
    /// pre-1547 model did and the run's first grid excursion is warned
    /// with the excursion counted in `der1547_unconfigured_excursions`
    /// telemetry. The layer governs grid-connected operation: on a
    /// utility-outage step the outage model's contract governs instead
    /// (an island source is never tripped off its own island).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub der_1547: Option<crate::der1547::Der1547Settings>,
}

/// The deserializer of a battery control field that arrives as JSON
/// `null`, a JSON string (the legacy double-encoded spelling, e.g.
/// `"\"Manual\""`), or a typed mode object (e.g.
/// `{"SelfConsumption": {...}}`) canonicalized to its JSON text so the
/// config carries a single `Option<String>` shape. Numbers, booleans,
/// and arrays name no control policy and fail here.
fn deserialize_json_or_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(text) => Ok(Some(text)),
        payload @ serde_json::Value::Object(_) => serde_json::to_string(&payload)
            .map(Some)
            .map_err(serde::de::Error::custom),
        other => Err(serde::de::Error::custom(format!(
            "expected a JSON string, object, or null, got {other}"
        ))),
    }
}

/// Parse a `bms_mode` control field carried as text: a JSON payload (the
/// legacy double-encoded `"\"Manual\""`, or a typed mode object
/// canonicalized to JSON text at deserialization) or a bare variant
/// identifier (`Manual`). The domain validator runs after the parse, so
/// a shape-valid mode with out-of-range parameters still fails here.
///
/// # Errors
///
/// [`HaresError::Equipment`] naming `bms_mode` when the text is neither
/// a valid payload nor a bare variant identifier, or the parsed mode is
/// domain-invalid.
pub(crate) fn parse_bms_mode(text: &str) -> crate::Result<BmsMode> {
    let mode = parse_control_payload::<BmsMode>(text, "bms_mode")?;
    mode.validate()
        .map_err(|err| HaresError::Equipment(format!("invalid bms_mode: {err}")))?;
    Ok(mode)
}

/// Parse a `grid_export_rule` control field; see [`parse_bms_mode`] for
/// the accepted spellings and the error contract.
pub(crate) fn parse_grid_export_rule(text: &str) -> crate::Result<GridExportRule> {
    parse_control_payload::<GridExportRule>(text, "grid_export_rule")
}

fn parse_control_payload<T: serde::de::DeserializeOwned>(
    text: &str,
    field: &str,
) -> crate::Result<T> {
    // Only bare identifiers fall back. Every other failure retains the
    // JSON parser's cause instead of misclassifying a payload's contents.
    let parsed = match serde_json::from_str::<T>(text) {
        Ok(value) => Ok(value),
        Err(_)
            if !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') =>
        {
            serde_json::from_value(serde_json::Value::String(text.to_owned()))
        }
        Err(json_err) => Err(json_err),
    };
    parsed.map_err(|err| {
        HaresError::Equipment(format!(
            "invalid {field}: expected a JSON payload or a bare variant \
             identifier: {err}"
        ))
    })
}

impl EquipmentTypedConfig for BatteryConfig {
    fn equipment_type_name() -> &'static str {
        "Battery"
    }
}

impl BatteryConfig {
    /// Validate fields for physical plausibility.
    pub fn validate(&self) -> crate::Result<()> {
        if !self.capacity_j.is_finite() || self.capacity_j <= 0.0 {
            return Err(HaresError::Equipment(
                "battery capacity_j must be finite and > 0".to_string(),
            ));
        }
        if !self.max_charge_w.is_finite() || self.max_charge_w <= 0.0 {
            return Err(HaresError::Equipment(
                "battery max_charge_w must be finite and > 0".to_string(),
            ));
        }
        if !self.max_discharge_w.is_finite() || self.max_discharge_w <= 0.0 {
            return Err(HaresError::Equipment(
                "battery max_discharge_w must be finite and > 0".to_string(),
            ));
        }
        if let (Some(min), Some(max)) = (self.min_soc, self.max_soc)
            && min >= max
        {
            return Err(HaresError::Equipment(
                "battery min_soc must be less than max_soc".to_string(),
            ));
        }
        if let Some(n) = self.n_series
            && n == 0
        {
            return Err(HaresError::Equipment(
                "battery n_series must be > 0".to_string(),
            ));
        }
        if let Some(n) = self.n_parallel
            && n == 0
        {
            return Err(HaresError::Equipment(
                "battery n_parallel must be > 0".to_string(),
            ));
        }
        for (name, val) in [
            ("import_limit_w", self.import_limit_w),
            ("export_limit_w", self.export_limit_w),
            ("heater_power_w", self.heater_power_w),
            ("standby_power_w", self.standby_power_w),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v < 0.0)
            {
                return Err(HaresError::Equipment(format!(
                    "battery {name} must be finite and >= 0"
                )));
            }
        }
        // Temperature fields must be finite: a NaN cell temperature falls
        // through both comparison branches of `linear_temp_derate` (lib.rs)
        // into the interpolation, yielding a NaN discharge derate; a NaN
        // `min_charge_temp_c` makes `charge_allowed`'s `>=` comparison false
        // forever, silently disabling the plating-cutoff guard. Physically
        // extreme but finite temperatures are legal — the runtime
        // plausibility envelope is the degradation guard's job, not the
        // config boundary's.
        for (name, val) in [
            ("initial_cell_temp_c", self.initial_cell_temp_c),
            ("min_discharge_temp_c", self.min_discharge_temp_c),
            ("full_power_temp_c", self.full_power_temp_c),
            ("min_charge_temp_c", self.min_charge_temp_c),
            ("heater_threshold_c", self.heater_threshold_c),
        ] {
            if let Some(t) = val
                && !t.is_finite()
            {
                return Err(HaresError::Equipment(format!(
                    "battery {name} must be finite, got {t}"
                )));
            }
        }
        // Both derate ramps must be ordered: with an inverted
        // min > full pair, `linear_temp_derate`'s `temp >= temp_max`
        // branch wins everywhere above temp_max, silently returning full
        // power across the band the configuration meant to derate. Equal
        // pairs are legal — step cutoffs, not ramps.
        for (min_name, min_c, full_name, full_c) in [
            (
                "min_discharge_temp_c",
                self.min_discharge_temp_c,
                "full_power_temp_c",
                self.full_power_temp_c,
            ),
            (
                "min_charge_temp_c",
                self.min_charge_temp_c,
                "full_power_temp_c",
                self.full_power_temp_c,
            ),
        ] {
            if let (Some(lo), Some(hi)) = (min_c, full_c)
                && lo > hi
            {
                return Err(HaresError::Equipment(format!(
                    "battery {min_name} ({lo} °C) must not exceed \
                     {full_name} ({hi} °C) — the derate ramp would be \
                     inverted and return full power across the derate band"
                )));
            }
        }
        for (name, val) in [
            ("inverter_efficiency", self.inverter_efficiency),
            ("charge_efficiency", self.charge_efficiency),
            ("discharge_efficiency", self.discharge_efficiency),
        ] {
            if let Some(v) = val
                && (!v.is_finite() || v <= 0.0 || v > 1.0)
            {
                return Err(HaresError::Equipment(format!(
                    "battery {name} must be finite and within (0, 1]"
                )));
            }
        }
        if let Some(pf) = self.power_factor
            && (!pf.is_finite() || pf <= 0.0 || pf > 1.0)
        {
            return Err(HaresError::Equipment(
                "battery power_factor must be finite and within (0, 1]".to_string(),
            ));
        }
        if let Some(kva) = self.inverter_capacity_va
            && (!kva.is_finite() || kva <= 0.0)
        {
            return Err(HaresError::Equipment(
                "battery inverter_capacity_va must be finite and > 0".to_string(),
            ));
        }
        // DC-coupled hybrid PV: the nested DC-side config and the shared AC
        // inverter limit travel together. A `dc_pv` block with no positive
        // `inverter_ac_limit_w` names no inverter to share, and the
        // hybrid-only knobs on an AC-coupled battery are dead configuration.
        match (&self.dc_pv, self.inverter_ac_limit_w, self.dc_dc_efficiency) {
            (Some(dc_pv), limit, dc_eta) => {
                dc_pv.validate()?;
                let Some(limit_w) = limit else {
                    return Err(HaresError::Equipment(
                        "battery dc_pv requires inverter_ac_limit_w (the shared inverter's \
                         AC active-power limit)"
                            .to_string(),
                    ));
                };
                if !limit_w.is_finite() || limit_w <= 0.0 {
                    return Err(HaresError::Equipment(format!(
                        "battery inverter_ac_limit_w must be finite and > 0, got {limit_w}"
                    )));
                }
                if let Some(eta) = dc_eta
                    && (!eta.is_finite() || eta <= 0.0 || eta > 1.0)
                {
                    return Err(HaresError::Equipment(format!(
                        "battery dc_dc_efficiency must be finite and within (0, 1], got {eta}"
                    )));
                }
                if let Some(kva) = self.inverter_capacity_va
                    && kva < limit_w
                {
                    return Err(HaresError::Equipment(format!(
                        "battery inverter_capacity_va ({kva} VA) must be >= \
                         inverter_ac_limit_w ({limit_w} W)"
                    )));
                }
            }
            (None, None, None) => {}
            (None, _, _) => {
                return Err(HaresError::Equipment(
                    "battery inverter_ac_limit_w and dc_dc_efficiency are only valid with \
                     dc_pv; an AC-coupled battery has no shared DC/AC inverter to size"
                        .to_string(),
                ));
            }
        }
        if self.dc_pv.is_none()
            && let Some(kva) = self.inverter_capacity_va
        {
            let active_rating_w = self.max_charge_w.max(self.max_discharge_w);
            if kva < active_rating_w {
                return Err(HaresError::Equipment(format!(
                    "battery inverter_capacity_va ({kva} VA) must be >= \
                     the active-power rating ({active_rating_w} W)"
                )));
            }
        }
        let bms_mode = self.bms_mode.as_deref().map(parse_bms_mode).transpose()?;
        if let Some(text) = &self.grid_export_rule {
            parse_grid_export_rule(text)?;
        }
        // The bypass-only knobs describe the pass-through path; declaring
        // any of them without `bypass_mode` is dead configuration.
        for (name, val) in [
            ("pass_through_limit_w", self.pass_through_limit_w),
            ("bypass_efficiency", self.bypass_efficiency),
            ("bypass_charge_limit_w", self.bypass_charge_limit_w),
        ] {
            if !self.bypass_mode && val.is_some() {
                return Err(HaresError::Equipment(format!(
                    "battery {name} is only valid with bypass_mode: a non-bypass \
                     battery has no pass-through path to size"
                )));
            }
        }
        if let Some(limit_w) = self.pass_through_limit_w
            && (!limit_w.is_finite() || limit_w <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "battery pass_through_limit_w must be finite and > 0, got {limit_w}"
            )));
        }
        if let Some(eta) = self.bypass_efficiency
            && (!eta.is_finite() || eta <= 0.0 || eta > 1.0)
        {
            return Err(HaresError::Equipment(format!(
                "battery bypass_efficiency must be finite and within (0, 1], got {eta}"
            )));
        }
        if let Some(limit_w) = self.bypass_charge_limit_w
            && (!limit_w.is_finite() || limit_w < 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "battery bypass_charge_limit_w must be finite and >= 0, got {limit_w}"
            )));
        }
        self.island_transfer.validate()?;
        if self.bypass_mode && self.grid_forming == Some(false) {
            return Err(HaresError::Equipment(
                "battery grid_forming must not be false with bypass_mode: a bypass \
                 UPS must island its backed buses on input loss"
                    .to_string(),
            ));
        }
        if self.bypass_mode && bms_mode.is_some_and(|mode| !matches!(mode, BmsMode::Manual)) {
            return Err(HaresError::Equipment(
                "battery bms_mode must be absent or Manual with bypass_mode: an \
                 actor-owning control cannot dispatch a pass-through UPS"
                    .to_string(),
            ));
        }
        if let Some(buses) = &self.backed_buses {
            if buses.is_empty() {
                return Err(HaresError::Equipment(
                    "battery backed_buses must not be empty: an empty list names a \
                     source with no output; omit the field to back every declared bus"
                        .to_string(),
                ));
            }
            let has_main = buses.iter().any(|bus| bus.is_main());
            let has_non_main = buses.iter().any(|bus| !bus.is_main());
            if has_main && has_non_main {
                return Err(HaresError::Equipment(
                    "battery backed_buses must name either the main bus or non-main \
                     sub-buses, not a mix"
                        .to_string(),
                ));
            }
            let mut seen: Vec<BusId> = Vec::with_capacity(buses.len());
            for bus in buses {
                if seen.contains(bus) {
                    return Err(HaresError::Equipment(format!(
                        "battery backed_buses lists bus {bus} more than once"
                    )));
                }
                seen.push(*bus);
            }
            if self.grid_forming == Some(false) {
                return Err(HaresError::Equipment(
                    "battery grid_forming must not be false when backed_buses is set: \
                     a grid-following inverter cannot island the buses it backs"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// The the battery's config's fields as the input schema publishes them.
impl hares_types::DescribeFields for BatteryConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        let mut schemas = crate::describe_fields::field_schemas::<Self>(&[
            (
                "equipment_id",
                hares_types::FieldMeta {
                    description: Some("the explicit equipment id the assembly assigns"),
                    ..Default::default()
                },
            ),
            (
                "zone_id",
                hares_types::FieldMeta {
                    description: Some("the zone the equipment sits in"),
                    ..Default::default()
                },
            ),
            (
                "capacity_j",
                hares_types::FieldMeta {
                    description: Some("the pack's capacity, J"),
                    ..Default::default()
                },
            ),
            (
                "max_charge_w",
                hares_types::FieldMeta {
                    description: Some("the maximum charge power, watts"),
                    ..Default::default()
                },
            ),
            (
                "max_discharge_w",
                hares_types::FieldMeta {
                    description: Some("the maximum discharge power, watts"),
                    ..Default::default()
                },
            ),
            (
                "n_series",
                hares_types::FieldMeta {
                    description: Some("the series cell count"),
                    ..Default::default()
                },
            ),
            (
                "n_parallel",
                hares_types::FieldMeta {
                    description: Some("the parallel cell count"),
                    ..Default::default()
                },
            ),
            (
                "ah_cell",
                hares_types::FieldMeta {
                    description: Some("the cell's capacity, ampere-hours"),
                    ..Default::default()
                },
            ),
            (
                "v_cell",
                hares_types::FieldMeta {
                    description: Some("the cell's nominal voltage, volts"),
                    ..Default::default()
                },
            ),
            (
                "cell_resistance_ohm",
                hares_types::FieldMeta {
                    description: Some("the cell's internal resistance, ohms"),
                    ..Default::default()
                },
            ),
            (
                "pack_voltage_v",
                hares_types::FieldMeta {
                    description: Some("the pack's nominal voltage, volts"),
                    ..Default::default()
                },
            ),
            (
                "chemistry",
                hares_types::FieldMeta {
                    description: Some("the cell chemistry"),
                    ..Default::default()
                },
            ),
            (
                "standby_power_w",
                hares_types::FieldMeta {
                    description: Some("the standby draw, watts"),
                    ..Default::default()
                },
            ),
            (
                "self_discharge_pct_per_day",
                hares_types::FieldMeta {
                    description: Some("the self-discharge rate, percent per day"),
                    ..Default::default()
                },
            ),
            (
                "min_soc",
                hares_types::FieldMeta {
                    description: Some("the minimum state of charge"),
                    ..Default::default()
                },
            ),
            (
                "max_soc",
                hares_types::FieldMeta {
                    description: Some("the maximum state of charge"),
                    ..Default::default()
                },
            ),
            (
                "initial_soc",
                hares_types::FieldMeta {
                    description: Some("the initial state of charge"),
                    ..Default::default()
                },
            ),
            (
                "initial_cell_temp_c",
                hares_types::FieldMeta {
                    description: Some("the cells' initial temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "import_limit_w",
                hares_types::FieldMeta {
                    description: Some("the grid import limit, watts"),
                    ..Default::default()
                },
            ),
            (
                "export_limit_w",
                hares_types::FieldMeta {
                    description: Some("the grid export limit, watts"),
                    ..Default::default()
                },
            ),
            (
                "heater_power_w",
                hares_types::FieldMeta {
                    description: Some("the battery heater's power, watts"),
                    ..Default::default()
                },
            ),
            (
                "heater_threshold_c",
                hares_types::FieldMeta {
                    description: Some("the battery heater's threshold, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "min_discharge_temp_c",
                hares_types::FieldMeta {
                    description: Some("the minimum discharge temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "full_power_temp_c",
                hares_types::FieldMeta {
                    description: Some("the temperature above which full power flows, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "min_charge_temp_c",
                hares_types::FieldMeta {
                    description: Some("the minimum charge temperature, Celsius"),
                    ..Default::default()
                },
            ),
            (
                "cell_thermal_mass_j_per_k",
                hares_types::FieldMeta {
                    description: Some("the cell's thermal mass, J/K"),
                    ..Default::default()
                },
            ),
            (
                "cell_ua_w_per_k",
                hares_types::FieldMeta {
                    description: Some("the cell's UA, W/K"),
                    ..Default::default()
                },
            ),
            (
                "inverter_efficiency",
                hares_types::FieldMeta {
                    description: Some("the inverter's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "charge_efficiency",
                hares_types::FieldMeta {
                    description: Some("the charge path's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "discharge_efficiency",
                hares_types::FieldMeta {
                    description: Some("the discharge path's efficiency"),
                    ..Default::default()
                },
            ),
            (
                "bms_mode",
                hares_types::FieldMeta {
                    description: Some(
                        "the battery management strategy: a bare variant name \
                         (such as \"Manual\") or a typed mode object \
                         (such as {\"SelfConsumption\": {...}})",
                    ),
                    ..Default::default()
                },
            ),
            (
                "grid_export_rule",
                hares_types::FieldMeta {
                    description: Some(
                        "the grid export rule: \"Unrestricted\", \"SolarOnly\", \
                         or \"Disabled\"",
                    ),
                    ..Default::default()
                },
            ),
            (
                "power_factor",
                hares_types::FieldMeta {
                    description: Some("the power factor"),
                    ..Default::default()
                },
            ),
            (
                "inverter_capacity_va",
                hares_types::FieldMeta {
                    description: Some("the inverter's capacity, volt-amperes"),
                    ..Default::default()
                },
            ),
            (
                "backed_buses",
                hares_types::FieldMeta {
                    description: Some(
                        "the buses this battery backs during a utility outage: a \
                         non-empty, duplicate-free list of bus ids, either all MAIN \
                         or all non-main; absent means every declared bus",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bypass_mode",
                hares_types::FieldMeta {
                    description: Some(
                        "whether the unit is an inline UPS running in bypass mode: \
                         pass-through while its AC input bus is energized, \
                         stored-energy islanding on input loss",
                    ),
                    ..Default::default()
                },
            ),
            (
                "pass_through_limit_w",
                hares_types::FieldMeta {
                    description: Some(
                        "the continuous active-power rating of the bypass path, watts; \
                         the adjusted gross downstream load is checked against it \
                         before storage commits",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bypass_efficiency",
                hares_types::FieldMeta {
                    description: Some(
                        "the one-way efficiency of the bypass path in (0, 1]; absent \
                         models an ideal switch and warns at init",
                    ),
                    ..Default::default()
                },
            ),
            (
                "bypass_charge_limit_w",
                hares_types::FieldMeta {
                    description: Some(
                        "the maximum utility AC recharge power while in bypass, \
                         watts; absent recharges up to max_charge_w, zero disables \
                         utility AC recharge",
                    ),
                    ..Default::default()
                },
            ),
            (
                "island_transfer",
                hares_types::FieldMeta {
                    description: Some(
                        "how the inverter transfers onto an island: StepLag (the \
                         default one-step lag) or Immediate with a declared \
                         switchover_ms that must complete within one timestep",
                    ),
                    ..Default::default()
                },
            ),
            (
                "grid_forming",
                hares_types::FieldMeta {
                    description: Some("whether the unit is grid-forming"),
                    ..Default::default()
                },
            ),
            (
                "dc_pv",
                hares_types::FieldMeta {
                    description: Some(
                        "the DC-coupled PV block: DC-side array, geometry, soiling, \
                         shading, incidence-angle and bifacial fields only; absent for \
                         AC-coupled storage",
                    ),
                    ..Default::default()
                },
            ),
            (
                "inverter_ac_limit_w",
                hares_types::FieldMeta {
                    description: Some(
                        "the shared inverter's AC active-power limit, watts; required \
                         when dc_pv is set",
                    ),
                    ..Default::default()
                },
            ),
            (
                "dc_dc_efficiency",
                hares_types::FieldMeta {
                    description: Some(
                        "the PV DC to battery cell DC/DC efficiency in (0, 1]; defaults \
                         to 0.99 when dc_pv is set",
                    ),
                    ..Default::default()
                },
            ),
            (
                "min_dwell_steps",
                hares_types::FieldMeta {
                    description: Some("the minimum steps between setpoint changes"),
                    ..Default::default()
                },
            ),
            (
                "der_1547",
                hares_types::FieldMeta {
                    description: Some(
                        "the inverter's grid-code response: a named profile \
                         (IEEE 1547 categories I/II/III, EN 50549-1, \
                         AS/NZS 4777.2 Region A, IEC 61727) or `custom`, \
                         whose trip, frequency-Watt and enter-service \
                         settings govern, plus optional per-parameter \
                         overrides; absent means unconfigured (the pre-1547 \
                         behavior, excursions warned once and counted); the \
                         layer governs grid-connected operation only",
                    ),
                    ..Default::default()
                },
            ),
        ]);
        // Optional non-numeric fields whose null default probes as `Number`:
        // publish the exact shape the override merge and deserializer accept.
        crate::describe_fields::patch_object_field(&mut schemas, "dc_pv");
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "bms_mode",
            hares_types::ValueType::StringOrObject,
        );
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "grid_export_rule",
            hares_types::ValueType::String,
        );
        crate::describe_fields::patch_field_type(
            &mut schemas,
            "island_transfer",
            hares_types::ValueType::StringOrObject,
        );
        schemas
    }
}

/// The hybrid PV DC-to-AC ratio band that only warns at init (the nested
/// DC-side config validates the capacity itself). Outside this band the
/// hybrid still runs: it intentionally oversizes DC for clipping recovery
/// into the pack, unlike standalone PV which rejects outside the window.
#[must_use]
pub(crate) fn hybrid_dc_ac_ratio_out_of_band(dc_capacity_w: f64, inverter_ac_limit_w: f64) -> bool {
    let ratio = dc_capacity_w / inverter_ac_limit_w;
    !(PV_DC_AC_RATIO_MIN..=PV_DC_AC_RATIO_MAX).contains(&ratio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ConfigPayload, EquipmentConfig};

    fn minimal_battery_config() -> BatteryConfig {
        BatteryConfig {
            backed_buses: None,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
            der_1547: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 13.5 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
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
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: None,
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
        }
    }

    #[test]
    fn battery_config_round_trips_via_equipment_config() {
        let cfg = minimal_battery_config();
        let ec = EquipmentConfig::from_typed(
            "test_battery".to_string(),
            "Battery".to_string(),
            cfg.clone(),
        )
        .unwrap();
        assert!(ec.is_typed());
        let recovered: BatteryConfig = ec.typed().unwrap();
        assert_eq!(recovered.capacity_j, cfg.capacity_j);
        assert_eq!(recovered.max_charge_w, cfg.max_charge_w);
    }

    #[test]
    fn battery_config_rejects_unknown_fields() {
        let json = serde_json::json!({
            "capacity_j": 48600000.0,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "unknown_field": 42.0
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "Battery".to_string(),
            ConfigPayload::Typed {
                type_name: "Battery".to_string(),
                version: 1,
                data: json,
            },
        );
        let result: crate::Result<BatteryConfig> = ec.typed();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn battery_config_validate_rejects_zero_capacity() {
        let mut cfg = minimal_battery_config();
        cfg.capacity_j = 0.0;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_rejects_inverted_soc_bounds() {
        let mut cfg = minimal_battery_config();
        cfg.min_soc = Some(0.9);
        cfg.max_soc = Some(0.1);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_rejects_out_of_range_efficiency() {
        let mut cfg = minimal_battery_config();
        cfg.inverter_efficiency = Some(1.5);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_passes_for_valid_config() {
        let cfg = minimal_battery_config();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn battery_config_validate_rejects_out_of_range_power_factor() {
        let mut cfg = minimal_battery_config();
        cfg.power_factor = Some(1.5);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_rejects_zero_power_factor() {
        let mut cfg = minimal_battery_config();
        cfg.power_factor = Some(0.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_rejects_negative_inverter_capacity() {
        let mut cfg = minimal_battery_config();
        cfg.inverter_capacity_va = Some(-1.0);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn battery_config_validate_accepts_power_factor_and_inverter_capacity() {
        let mut cfg = minimal_battery_config();
        cfg.power_factor = Some(0.95);
        cfg.inverter_capacity_va = Some(7000.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn battery_config_validate_rejects_an_apparent_rating_below_the_active_rating() {
        let mut cfg = minimal_battery_config();
        cfg.inverter_capacity_va = Some(4_999.0);
        let err = cfg.validate().expect_err("below the 5 kW active rating");
        assert!(err.to_string().contains("inverter_capacity_va"), "{err}");
        cfg.inverter_capacity_va = Some(5_000.0);
        assert!(cfg.validate().is_ok());
    }

    fn dc_pv() -> DcPvConfig {
        DcPvConfig {
            capacity_w: 5000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            mount_location: crate::pv::PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            iam: None,
            bifacial: None,
            arrays: None,
        }
    }

    #[test]
    fn hybrid_config_requires_a_positive_inverter_ac_limit() {
        let mut cfg = minimal_battery_config();
        cfg.dc_pv = Some(dc_pv());
        assert!(
            cfg.validate().is_err(),
            "dc_pv without inverter_ac_limit_w must be rejected"
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            cfg.inverter_ac_limit_w = Some(bad);
            assert!(
                cfg.validate().is_err(),
                "inverter_ac_limit_w {bad} must be rejected"
            );
        }
        cfg.inverter_ac_limit_w = Some(5000.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn hybrid_config_validates_dc_dc_efficiency() {
        let mut cfg = minimal_battery_config();
        cfg.dc_pv = Some(dc_pv());
        cfg.inverter_ac_limit_w = Some(5000.0);
        for bad in [0.0, -0.1, 1.5, f64::NAN, f64::INFINITY] {
            cfg.dc_dc_efficiency = Some(bad);
            assert!(
                cfg.validate().is_err(),
                "dc_dc_efficiency {bad} must be rejected"
            );
        }
        cfg.dc_dc_efficiency = Some(0.99);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn hybrid_config_rejects_inverter_capacity_below_the_ac_limit() {
        let mut cfg = minimal_battery_config();
        cfg.dc_pv = Some(dc_pv());
        cfg.inverter_ac_limit_w = Some(7600.0);
        cfg.inverter_capacity_va = Some(7000.0);
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("inverter_capacity_va"), "{err}");
        cfg.inverter_capacity_va = Some(7600.0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn ac_coupled_battery_rejects_hybrid_only_knobs() {
        for (limit, eta) in [
            (Some(5000.0), None),
            (None, Some(0.99)),
            (Some(5000.0), Some(0.99)),
        ] {
            let mut cfg = minimal_battery_config();
            cfg.inverter_ac_limit_w = limit;
            cfg.dc_dc_efficiency = eta;
            let err = cfg.validate().unwrap_err();
            assert!(
                err.to_string().contains("only valid with"),
                "an AC-coupled battery must reject hybrid-only knobs: {err}"
            );
        }
    }

    #[test]
    fn hybrid_config_validate_propagates_the_nested_dc_side_errors() {
        let mut cfg = minimal_battery_config();
        cfg.dc_pv = Some(DcPvConfig {
            capacity_w: 0.0,
            ..dc_pv()
        });
        cfg.inverter_ac_limit_w = Some(5000.0);
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("capacity_w"), "{err}");
    }

    #[test]
    fn hybrid_config_rejects_a_non_roof_pv_roof_attachment() {
        let mut cfg = minimal_battery_config();
        cfg.dc_pv = Some(DcPvConfig {
            mount_location: crate::pv::PvMountLocation::Ground,
            attached_boundary_id: Some(11),
            ..dc_pv()
        });
        cfg.inverter_ac_limit_w = Some(5000.0);

        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("ground") && err.contains("11"), "{err}");
        assert!(
            err.contains("mount_location") && err.contains("null"),
            "{err}"
        );

        cfg.dc_pv.as_mut().unwrap().attached_boundary_id = None;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn hybrid_dc_ac_ratio_band_flags_only_the_outliers() {
        assert!(!hybrid_dc_ac_ratio_out_of_band(5000.0, 5000.0));
        assert!(!hybrid_dc_ac_ratio_out_of_band(1250.0, 5000.0));
        assert!(hybrid_dc_ac_ratio_out_of_band(600.0, 5000.0));
        assert!(hybrid_dc_ac_ratio_out_of_band(20_000.0, 5000.0));
    }

    #[test]
    fn battery_config_fields_publish_dc_pv_and_control_types_accurately() {
        use hares_types::{DescribeFields, ValueType};
        let fields = BatteryConfig::fields();
        let find = |name: &str| {
            fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the schema must publish {name}"))
        };
        assert_eq!(find("dc_pv").value_type, ValueType::Object);
        assert_eq!(find("bms_mode").value_type, ValueType::StringOrObject);
        assert_eq!(find("grid_export_rule").value_type, ValueType::String);
        for name in ["inverter_ac_limit_w", "dc_dc_efficiency"] {
            assert_eq!(find(name).value_type, ValueType::Number, "{name}");
        }
    }

    /// Temperature fields must be finite and both derate ramps ordered —
    /// the same validation class as the EV's config (a NaN temperature
    /// poisons `linear_temp_derate` and `charge_allowed` comparisons
    /// silently; an inverted min > full ramp returns full power across
    /// the derate band). Finite extremes and equal (step-cutoff) pairs
    /// stay legal.
    #[test]
    fn battery_config_validate_rejects_non_finite_or_inverted_temperature_fields() {
        let rejects = |mutate: &dyn Fn(&mut BatteryConfig)| {
            let mut cfg = minimal_battery_config();
            mutate(&mut cfg);
            cfg.validate()
        };

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                rejects(&|c| c.initial_cell_temp_c = Some(bad)).is_err(),
                "non-finite initial_cell_temp_c ({bad}) must be rejected"
            );
            assert!(
                rejects(&|c| c.min_discharge_temp_c = Some(bad)).is_err(),
                "non-finite min_discharge_temp_c ({bad}) must be rejected"
            );
            assert!(
                rejects(&|c| c.full_power_temp_c = Some(bad)).is_err(),
                "non-finite full_power_temp_c ({bad}) must be rejected"
            );
            assert!(
                rejects(&|c| c.min_charge_temp_c = Some(bad)).is_err(),
                "non-finite min_charge_temp_c ({bad}) must be rejected"
            );
            assert!(
                rejects(&|c| c.heater_threshold_c = Some(bad)).is_err(),
                "non-finite heater_threshold_c ({bad}) must be rejected"
            );
        }

        assert!(
            rejects(&|c| {
                c.min_charge_temp_c = Some(20.0);
                c.full_power_temp_c = Some(10.0);
            })
            .is_err(),
            "inverted min_charge_temp_c > full_power_temp_c must be rejected"
        );
        assert!(
            rejects(&|c| {
                c.min_discharge_temp_c = Some(-15.0);
                c.full_power_temp_c = Some(-20.0);
            })
            .is_err(),
            "inverted min_discharge_temp_c > full_power_temp_c must be rejected"
        );

        // Boundary-legal: physically extreme but finite temperatures, and
        // equal (step-cutoff) ramp pairs.
        assert!(rejects(&|c| c.initial_cell_temp_c = Some(-40.0)).is_ok());
        assert!(rejects(&|c| c.min_discharge_temp_c = Some(-25.0)).is_ok());
        assert!(rejects(&|c| c.full_power_temp_c = Some(60.0)).is_ok());
        assert!(rejects(&|c| c.heater_threshold_c = Some(45.0)).is_ok());
        assert!(
            rejects(&|c| {
                c.min_charge_temp_c = Some(10.0);
                c.full_power_temp_c = Some(10.0);
            })
            .is_ok(),
            "an equal min/full pair is a legal step cutoff"
        );
    }

    /// The bypass-only knobs describe a pass-through path; declaring any of
    /// them on a non-bypass battery is dead configuration and fails closed.
    #[test]
    fn battery_config_rejects_bypass_only_fields_without_bypass_mode() {
        let mut cfg = minimal_battery_config();
        cfg.pass_through_limit_w = Some(3000.0);
        let err = cfg
            .validate()
            .expect_err("pass_through_limit_w needs bypass_mode");
        assert!(err.to_string().contains("pass_through_limit_w"), "{err}");

        let mut cfg = minimal_battery_config();
        cfg.bypass_efficiency = Some(0.95);
        let err = cfg
            .validate()
            .expect_err("bypass_efficiency needs bypass_mode");
        assert!(err.to_string().contains("bypass_efficiency"), "{err}");

        let mut cfg = minimal_battery_config();
        cfg.bypass_charge_limit_w = Some(0.0);
        let err = cfg
            .validate()
            .expect_err("bypass_charge_limit_w needs bypass_mode");
        assert!(err.to_string().contains("bypass_charge_limit_w"), "{err}");
    }

    /// A bypass UPS must be grid-forming (it islands its backed buses on
    /// input loss), so `grid_forming: Some(false)` with `bypass_mode` fails.
    #[test]
    fn battery_config_rejects_grid_following_bypass_mode() {
        let mut cfg = minimal_battery_config();
        cfg.bypass_mode = true;
        cfg.grid_forming = Some(false);
        let err = cfg
            .validate()
            .expect_err("a grid-following bypass UPS is invalid");
        assert!(err.to_string().contains("grid_forming"), "{err}");
    }

    /// The bypass field ranges are validated: the pass-through rating is
    /// positive, the efficiency in (0, 1], and the charge cap non-negative.
    #[test]
    fn battery_config_validates_bypass_field_ranges() {
        let rejects = |mutate: &dyn Fn(&mut BatteryConfig)| {
            let mut cfg = minimal_battery_config();
            cfg.bypass_mode = true;
            mutate(&mut cfg);
            cfg.validate()
        };
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                rejects(&|c| c.pass_through_limit_w = Some(bad)).is_err(),
                "pass_through_limit_w {bad} must be rejected"
            );
        }
        for bad in [0.0, -0.1, 1.5, f64::NAN, f64::INFINITY] {
            assert!(
                rejects(&|c| c.bypass_efficiency = Some(bad)).is_err(),
                "bypass_efficiency {bad} must be rejected"
            );
        }
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            assert!(
                rejects(&|c| c.bypass_charge_limit_w = Some(bad)).is_err(),
                "bypass_charge_limit_w {bad} must be rejected"
            );
        }
        assert!(
            rejects(&|c| {
                c.pass_through_limit_w = Some(3000.0);
                c.bypass_efficiency = Some(1.0);
                c.bypass_charge_limit_w = Some(0.0);
            })
            .is_ok(),
            "a valid bypass configuration must pass"
        );
    }

    /// Bypass validation owns the control rule for both dwelling assembly
    /// and direct or dynamic equipment initialization.
    #[test]
    fn battery_config_rejects_actor_owning_bms_in_bypass_mode() {
        let mut cfg = minimal_battery_config();
        cfg.bypass_mode = true;
        cfg.bms_mode = Some(
            serde_json::json!({
                "SelfConsumption": {
                    "min_soc": 0.1,
                    "max_soc": 0.9,
                    "solar_only_charging": false,
                    "surplus_deadband_w": 0.0
                }
            })
            .to_string(),
        );
        let err = cfg
            .validate()
            .expect_err("an automatic bypass control must be rejected");
        assert!(err.to_string().contains("bms_mode"), "{err}");

        cfg.bms_mode = Some("Manual".to_string());
        cfg.validate().expect("Manual is valid on a bypass UPS");
        cfg.bms_mode = None;
        cfg.validate()
            .expect("an absent control is valid on a bypass UPS");
    }
}
