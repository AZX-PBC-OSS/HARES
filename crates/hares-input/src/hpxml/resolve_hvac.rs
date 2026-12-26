//! HVAC equipment resolution from HPXML into canonical equipment specs.
// Invariant: HVAC typed configs are built from typed/defaults-derived fields
// (including curve metadata), not from ad-hoc string-key translation logic.

use serde_json::{Map, Value, json};

use hares_equipment::hvac::SpeedControlMode;
use hares_equipment::hvac::ThermalSetpoints;
use hares_equipment::hvac::cooling_config::{
    CentralAirConditionerConfig, DehumidifierConfig, DehumidifierType, RoomAcConfig,
};
use hares_equipment::hvac::crankcase::{
    ASHP_CRANKCASE_HEATER_THRESHOLD_C, DEFAULT_CRANKCASE_HEATER_THRESHOLD_C,
    DEFAULT_CRANKCASE_HEATER_W, DEFAULT_MSHP_CRANKCASE_HEATER_W,
    HPXML_CRANKCASE_HEATER_THRESHOLD_C, MSHP_CRANKCASE_HEATER_THRESHOLD_C,
};
use hares_equipment::hvac::heat_pump::CapacityRetention;
use hares_equipment::hvac::heat_pump::constants::DEFAULT_DEFROST_TIME_FRACTION;
use hares_equipment::hvac::heat_pump::defrost::{DefrostConfig, DefrostControl, DefrostStrategy};
use hares_equipment::hvac::heat_pump_config::{
    HeatPumpCommonConfig, HeatPumpCoolerConfig, HeatPumpHeaterConfig,
};
use hares_equipment::hvac::heating_config::{
    DuctConfig, ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig,
    GasBoilerConfig, GasFurnaceConfig, HvacSetpointConfig, IdealHvacConfig,
    validate_combustion_fuel,
};
use hares_equipment::{ConfigPayload, EquipmentConfig, SetpointReconciliation};
use hares_types::{FuelType, HaresError, HvacControllerMetadata, ScheduleSourceConfig, Warning};

use super::HpxmlError;
use super::building::{
    Boundary, BoundaryType, Building, DefrostModelType, DuctLocation, DuctSystem, ValueKind,
    XmlNode, Zone, parse_value_with_units,
};
use super::equipment::{EquipmentSpec, build_spec, fuel_type_label};
use super::hvac_sequence::{
    compute_hvac_sequence_ranks, distribution_idref, heat_pump_backup_ids,
    is_ducted_electric_resistance, is_heat_pump_backup, is_ideal_hvac_heating_type,
    validate_aggregate_load_fraction,
};
use super::hvac_values::{EfficiencyChannel, HvacEfficiency, HvacSystem, HvacSystemKind};
use super::validation::ValidationError;
use super::xml_helpers::{
    child_f64, child_f64_in_system, child_text, descendants_named, element_id, param_fuel,
    parse_named_type,
};
use hares_physics::constants::{
    BOILER_AUXILIARY_HOURS_PER_YEAR, BTU_PER_HR_PER_W, CFM_TO_M3_S,
    HEATING_AUXILIARY_HOURS_PER_YEAR, KW_TO_W, W_PER_TON,
};
use hares_physics::hvac_ratings::{
    ISO16358_FSD_CD, PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI, PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI,
    ashp_single_speed_hspf_to_eir_47, park_2020_ductless_vsd_cspf_to_seer_si,
};
use hares_physics::units as conv;

use super::elements::*;
use crate::defaults::DefaultsStore;
use crate::hvac_rating::{
    CEER_TO_EER_FACTOR, HvacRatingKind, MultispeedMatch, MultispeedQuery, MultispeedResolveError,
    RatingConversion, RatingMatch, ResolvedMultispeed, SpeedMatch, canonicalize_cspf_ductless_vsd,
    canonicalize_rating, percent_to_fraction,
};
use crate::schedule_resolve::validate_setpoint_profile;

fn zone_id_from_params(params: &Map<String, Value>) -> Option<u16> {
    // The rebuild entry has already validated this value through the shared
    // zone parser, so an integral JSON float is as valid as an integer.
    params
        .get("zone_id")
        .and_then(Value::as_f64)
        .map(|v| v as u16)
}

/// The boiler spec's assigned fluid loop id, written into its raw parameters
/// by the loop wiring pass and the loop allocator. The post-autosize
/// typed-config rebuild reads the parameters, so the id a boiler was wired
/// or allocated survives the rebuild.
fn loop_id_from_params(params: &Map<String, Value>) -> Option<u16> {
    params
        .get("loop_id")
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
}

fn airflow_defect_multiplier(params: &Map<String, Value>) -> f64 {
    params
        .get("airflow_defect_ratio")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| 1.0 + v)
        .unwrap_or(1.0)
}

fn airflow_m3_s_per_w_from_params(
    params: &Map<String, Value>,
    key: &str,
    capacity_w: f64,
) -> Option<f64> {
    if let Some(value) = params
        .get("airflow_m3_s_per_w")
        .or_else(|| params.get("duct_airflow_m3_s_per_w"))
        .and_then(Value::as_f64)
    {
        return Some(value);
    }
    if !capacity_w.is_finite() || capacity_w <= 0.0 {
        return None;
    }
    let cfm = params.get(key).and_then(Value::as_f64)?;
    if !cfm.is_finite() || cfm <= 0.0 {
        return None;
    }
    Some(cfm * CFM_TO_M3_S / capacity_w)
}

#[derive(Debug, Clone, Default)]
pub struct DuctDseParams {
    zone_id: Option<u16>,
    zone_type: Option<String>,
    house_volume_m3: f64,
    /// Sum of the explicit dimensionless leakage fractions parsed on supply
    /// ducts, or `None` when no supply duct declared a Percent/Fraction
    /// measurement. An explicit `Some(0.0)` is distinct from absent.
    supply_leakage_frac: Option<f64>,
    /// Raw supply-side CFM25 leakage (volumetric flow at 25 Pa).
    /// Converted to fraction in `compute_duct_config` once fan airflow
    /// is available, then added to `supply_leakage_frac` from independent
    /// Percent/Fraction ducts.
    supply_leakage_cfm25: f64,
    /// Whether any supply-side duct carried an explicit CFM25 measurement.
    /// An explicit `Some(0.0)` (tight ducts) is present, not absent, so it
    /// suppresses the zone type's default leakage class; the numeric total
    /// alone cannot tell the two apart.
    supply_cfm25_present: bool,
    supply_area_m2: f64,
    supply_r_m2_k_w: f64,
    /// Summed supply conductance across the distribution ducts, `area / R_eff`
    /// per duct, or `None` when any participating duct lacks an effective
    /// R-value or the ducts span more than one unconditioned zone.
    supply_ua_w_k: Option<f64>,
    return_leakage_frac: Option<f64>,
    /// Raw return-side CFM25 leakage (volumetric flow at 25 Pa).
    /// See `supply_leakage_cfm25` for conversion semantics.
    return_leakage_cfm25: f64,
    /// Whether any return-side duct carried an explicit CFM25 measurement.
    /// See `supply_cfm25_present`.
    return_cfm25_present: bool,
    return_area_m2: f64,
    return_r_m2_k_w: f64,
    /// Summed return conductance across the distribution ducts, `area / R_eff`
    /// per duct, or `None` when any participating duct lacks an effective
    /// R-value or the ducts span more than one unconditioned zone.
    return_ua_w_k: Option<f64>,
    latitude_deg: f64,
    longitude_deg: f64,
}

impl DuctDseParams {
    /// Whether a duct zone type is configured, so a rebuild carries the
    /// building's resolved duct geometry through the autosized capacity.
    #[must_use]
    pub fn has_duct_zone_type(&self) -> bool {
        self.zone_type.is_some()
    }

    fn insert_into_map(&self, params: &mut Map<String, Value>) {
        let Some(zone_type) = &self.zone_type else {
            return;
        };
        if let Some(zone_id) = self.zone_id {
            params.insert("duct_zone_id".to_string(), json!(zone_id));
        }
        params.insert(
            "duct_zone_type".to_string(),
            Value::String(zone_type.clone()),
        );
        params.insert(
            "duct_house_volume_m3".to_string(),
            json!(self.house_volume_m3),
        );
        if let Some(frac) = self.supply_leakage_frac {
            params.insert("duct_supply_leakage_frac".to_string(), json!(frac));
        }
        params.insert(
            "duct_supply_area_m2".to_string(),
            json!(self.supply_area_m2),
        );
        params.insert(
            "duct_supply_r_m2_k_w".to_string(),
            json!(self.supply_r_m2_k_w),
        );
        if let Some(ua) = self.supply_ua_w_k {
            params.insert("duct_supply_ua_w_k".to_string(), json!(ua));
        }
        if let Some(frac) = self.return_leakage_frac {
            params.insert("duct_return_leakage_frac".to_string(), json!(frac));
        }
        params.insert(
            "duct_return_area_m2".to_string(),
            json!(self.return_area_m2),
        );
        params.insert(
            "duct_return_r_m2_k_w".to_string(),
            json!(self.return_r_m2_k_w),
        );
        if let Some(ua) = self.return_ua_w_k {
            params.insert("duct_return_ua_w_k".to_string(), json!(ua));
        }
        params.insert("duct_latitude_deg".to_string(), json!(self.latitude_deg));
        params.insert("duct_longitude_deg".to_string(), json!(self.longitude_deg));
    }
}

/// Running totals for one side (supply or return) of the unconditioned duct
/// systems.
#[derive(Default)]
struct DuctSideTotals {
    leakage_fraction: f64,
    leakage_fraction_present: bool,
    leakage_cfm25: f64,
    cfm25_present: bool,
    area_m2: f64,
    r_area_product: f64,
    ua_w_k: f64,
    ua_incomplete: bool,
    count: u32,
}

impl DuctSideTotals {
    /// Fold one duct into this side, scaled by `weight` (0.5 for each half of
    /// a duct whose supply/return type is unknown).
    ///
    /// A duct carrying an explicit CFM25 measurement contributes only that
    /// measurement: its static `leakage_fraction`, when present, is a stale
    /// nominal value for the same leak and is excluded so the two cannot
    /// double-count.
    fn add(&mut self, duct: &DuctSystem, weight: f64) {
        let area_opt = duct.surface_area_m2;
        let area = area_opt.unwrap_or(0.0) * weight;
        self.area_m2 += area;
        self.r_area_product += area * duct.insulation_r_value_m2_k_w.unwrap_or(0.0);
        self.count += 1;
        match (area_opt, duct.effective_r_value_m2_k_w) {
            (Some(duct_area), Some(r_eff))
                if duct_area.is_finite()
                    && duct_area >= 0.0
                    && r_eff.is_finite()
                    && r_eff > 0.0 =>
            {
                self.ua_w_k += (duct_area * weight) / r_eff;
            }
            _ => self.ua_incomplete = true,
        }
        match duct.leakage_cfm25 {
            Some(cfm25) => {
                self.leakage_cfm25 += cfm25 * weight;
                self.cfm25_present = true;
            }
            None => {
                if let Some(fraction) = duct.leakage_fraction {
                    self.leakage_fraction += fraction * weight;
                    self.leakage_fraction_present = true;
                }
            }
        }
    }

    /// Area-weighted mean nominal insulation R-value, or `0.0` when no area
    /// was recorded.
    fn r_m2_k_w(&self) -> f64 {
        if self.area_m2 > 0.0 {
            self.r_area_product / self.area_m2
        } else {
            0.0
        }
    }

    fn leakage_fraction(&self) -> Option<f64> {
        self.leakage_fraction_present
            .then_some(self.leakage_fraction)
    }

    /// Summed per-duct `area / R_eff` conductance, or `None` when the side has
    /// no participating ducts or any duct lacks complete geometry.
    fn ua_w_k(&self) -> Option<f64> {
        (self.count > 0 && !self.ua_incomplete).then_some(self.ua_w_k)
    }
}

/// Reject a programmatic `CFM25` measurement that no HPXML parse produces.
/// Validation covers every duct, including one that does not participate in
/// DSE, so invalid public `Building` input cannot be silently accepted.
fn validate_duct_cfm25(duct: &DuctSystem, cfm25: f64) -> std::result::Result<(), HpxmlError> {
    if cfm25.is_finite() && cfm25 >= 0.0 {
        return Ok(());
    }
    Err(HpxmlError::InvalidField {
        path: "Ducts/DuctLeakage",
        system_kind: "Ducts",
        system_id: if duct.id.is_empty() {
            "unknown".to_string()
        } else {
            duct.id.clone()
        },
        value_received: cfm25.to_string(),
        reason: "duct leakage CFM25 must be finite and non-negative".into(),
    })
}

/// Reject a programmatic effective R-value that is non-positive or non-finite.
/// The HPXML parser validates the same range at the element boundary.
fn validate_duct_effective_r(duct: &DuctSystem, r_eff: f64) -> std::result::Result<(), HpxmlError> {
    if r_eff.is_finite() && r_eff > 0.0 {
        return Ok(());
    }
    Err(HpxmlError::InvalidField {
        path: "Ducts/DuctEffectiveRValue",
        system_kind: "Ducts",
        system_id: if duct.id.is_empty() {
            "unknown".to_string()
        } else {
            duct.id.clone()
        },
        value_received: r_eff.to_string(),
        reason: "DuctEffectiveRValue must be a finite, positive R-value".into(),
    })
}

fn compute_duct_dse_params_inner(
    building: &Building,
    site: Option<&crate::SiteLocation>,
) -> std::result::Result<(DuctDseParams, Option<Vec<String>>), HpxmlError> {
    use super::building::DuctType;
    // Aggregate supply vs return duct data from unconditioned zones.
    let mut supply = DuctSideTotals::default();
    let mut return_side = DuctSideTotals::default();
    let mut duct_zone_indices: Vec<usize> = Vec::new();
    let mut duct_zone_type_str: Option<String> = None;

    for (zone_idx, zone) in building.zones.iter().enumerate() {
        let mut zone_has_unconditioned_duct = false;
        for duct in &zone.duct_systems {
            if let Some(cfm25) = duct.leakage_cfm25 {
                validate_duct_cfm25(duct, cfm25)?;
            }
            if let Some(r_eff) = duct.effective_r_value_m2_k_w {
                validate_duct_effective_r(duct, r_eff)?;
            }

            if matches!(zone.kind, hares_types::SpaceKind::Indoor)
                || matches!(duct.location, DuctLocation::InsideConditionedSpace)
            {
                continue;
            }

            if !zone_has_unconditioned_duct {
                zone_has_unconditioned_duct = true;
                let zone_str = zone_type_to_ashrae152_str(zone, building)?;
                if duct_zone_type_str.is_none() {
                    duct_zone_type_str = Some(zone_str);
                }
                duct_zone_indices.push(zone_idx);
            }

            match duct.duct_type {
                DuctType::Supply => supply.add(duct, 1.0),
                DuctType::Return => return_side.add(duct, 1.0),
                DuctType::Unknown => {
                    // Unknown type: split evenly between supply and return.
                    supply.add(duct, 0.5);
                    return_side.add(duct, 0.5);
                }
            }
        }
    }

    if supply.count == 0 && return_side.count == 0 {
        return Ok((DuctDseParams::default(), None));
    }

    let house_volume_m3 = building.conditioned_volume_m3;
    // The site latitude and longitude the duct lookup reads, in one form:
    // the caller's resolved site (the blueprint's resolution of the HPXML
    // site, the weather header and the config's override; the pipeline's,
    // never absent), or the building's own `Site` (a direct resolve's).
    // Neither carries one and the resolve is the strict error: no silent
    // default stands in for the site.
    let (latitude_deg, longitude_deg) = site
        .map(|resolved| (resolved.latitude_deg, resolved.longitude_deg))
        .or_else(|| {
            building
                .site
                .latitude_deg
                .zip(building.site.longitude_deg)
        })
        .ok_or_else(|| {
            HpxmlError::MissingField {
                path: "Site/Latitude",
                system_kind: "Building",
                system_id: "site".to_string(),
                reason:
                    "site latitude (°) is required for ASHRAE 152 duct DSE; no silent default permitted",
            }
        })?;

    let multiple_duct_zones = duct_zone_indices.len() > 1;
    let zone_id = if multiple_duct_zones {
        None
    } else {
        duct_zone_indices.first().map(|&idx| (idx as u16) + 1)
    };
    let (supply_ua_w_k, return_ua_w_k) = if multiple_duct_zones {
        (None, None)
    } else {
        (supply.ua_w_k(), return_side.ua_w_k())
    };
    let multi_zone_locations = multiple_duct_zones.then(|| {
        duct_zone_indices
            .iter()
            .map(|&idx| {
                let zone = &building.zones[idx];
                zone.hpxml_location.clone().unwrap_or_else(|| {
                    match zone.kind {
                        hares_types::SpaceKind::Indoor => "Conditioned",
                        hares_types::SpaceKind::Attic => "Attic",
                        hares_types::SpaceKind::Garage => "Garage",
                        hares_types::SpaceKind::Foundation => "Foundation",
                    }
                    .to_string()
                })
            })
            .collect::<Vec<_>>()
    });
    Ok((
        DuctDseParams {
            zone_id,
            zone_type: duct_zone_type_str,
            house_volume_m3,
            supply_leakage_frac: supply.leakage_fraction(),
            supply_leakage_cfm25: supply.leakage_cfm25,
            supply_cfm25_present: supply.cfm25_present,
            supply_area_m2: supply.area_m2,
            supply_r_m2_k_w: supply.r_m2_k_w(),
            supply_ua_w_k,
            return_leakage_frac: return_side.leakage_fraction(),
            return_leakage_cfm25: return_side.leakage_cfm25,
            return_cfm25_present: return_side.cfm25_present,
            return_area_m2: return_side.area_m2,
            return_r_m2_k_w: return_side.r_m2_k_w(),
            return_ua_w_k,
            latitude_deg,
            longitude_deg,
        },
        multi_zone_locations,
    ))
}

/// Extract raw duct parameters for ASHRAE 152 DSE calculation.
///
/// Scans `building.zones` for non-conditioned duct systems and passes through
/// the raw parameters needed by `hares_physics::ashrae152::calculate_dse()`.
/// The HVAC equipment `init` function computes DSE from these at init time,
/// when capacity and fan flow are known.
///
/// Returns `Ok(DuctDseParams::default())` when all measurements are valid and
/// no ducts lie outside conditioned space. Returns `Err(HpxmlError::InvalidField)`
/// for any invalid measurement. Returns `Err(HpxmlError::MissingField)` when
/// ducts do exist outside conditioned space but the building lacks any of the
/// three inputs that drive ASHRAE 152 DSE: conditioned volume, site latitude,
/// site longitude.
pub fn compute_duct_dse_params(
    building: &Building,
    site: Option<&crate::SiteLocation>,
) -> std::result::Result<DuctDseParams, HpxmlError> {
    compute_duct_dse_params_inner(building, site).map(|(params, _)| params)
}

/// Compute the duct parameters and report the multi-location fallback as a
/// structured warning naming the unconditioned zones whose ducts cannot be
/// assigned to one modeled duct zone.
fn compute_duct_dse_params_with_warnings(
    building: &Building,
    site: Option<&crate::SiteLocation>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<DuctDseParams, HpxmlError> {
    let (params, multi_zone_locations) = compute_duct_dse_params_inner(building, site)?;
    if let Some(locations) = multi_zone_locations {
        let locations_text = locations.join(", ");
        let message = format!(
            "ducts are declared in multiple unconditioned zones ({locations_text}); \
             combined duct losses cannot be assigned to one modeled duct zone, so \
             the static ASHRAE 152 Credit fallback discards the duct loss outdoors \
             with no modeled duct zone"
        );
        tracing::warn!(
            locations = %locations_text,
            "ducts span multiple unconditioned zones; using static ASHRAE 152 Credit fallback"
        );
        warnings.push(Warning::new("hpxml", message));
    }
    Ok(params)
}

/// Rebuild an HVAC equipment typed config using updated parameters.
///
/// Called after autosizing to replace placeholder capacities with computed
/// values. Matches on the canonical equipment name to select the correct
/// config builder. A builder failure is an error naming the equipment and
/// the failure: a rebuild that silently left the raw spec (placeholder
/// capacities) in place would run autosized numbers through un-autosized
/// equipment.
///
/// # Errors
///
/// The matched builder's own error, or the unrecognized-name error.
pub fn rebuild_hvac_typed_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    super::xml_helpers::validate_rebuild_zone_id(name, params)?;
    validate_rebuild_hvac_controller(name, params)?;
    let mut config = match name {
        "Gas Furnace" => try_build_gas_furnace_config(name, params, duct_params),
        "Electric Furnace" => try_build_electric_furnace_config(name, params, duct_params),
        "Gas Boiler" => try_build_gas_boiler_config(name, params),
        "Electric Boiler" => try_build_electric_boiler_config(name, params),
        "Electric Baseboard" => try_build_electric_baseboard_config(name, params),
        "Ideal HVAC" => try_build_ideal_hvac_config(name, params),
        "Air Conditioner" => try_build_central_ac_config(name, params, duct_params),
        "Room AC" => try_build_room_ac_config(name, params),
        "ASHP Heater" | "MSHP Heater" => {
            let is_mini_split = name.starts_with("MSHP")
                || params.get("is_mini_split").and_then(Value::as_bool) == Some(true);
            try_build_heat_pump_heater_config(name, params, duct_params, is_mini_split)
        }
        "ASHP Cooler" | "MSHP Cooler" => {
            let is_mini_split = name.starts_with("MSHP")
                || params.get("is_mini_split").and_then(Value::as_bool) == Some(true);
            try_build_heat_pump_cooler_config(name, params, duct_params, is_mini_split)
        }
        "GSHP Heater" | "WSHP Heater" => {
            try_build_heat_pump_heater_config(name, params, duct_params, false)
        }
        "GSHP Cooler" | "WSHP Cooler" => {
            try_build_heat_pump_cooler_config(name, params, duct_params, false)
        }
        "Dehumidifier" => try_build_dehumidifier_config(name, params),
        other => Err(HpxmlError::Parse(
            format!("rebuild_hvac_typed_config called with unrecognized equipment name '{other}'")
                .into(),
        )),
    }?;
    // The shared heat-pump builders encode only the air-source/mini-split
    // distinction; a ground- or water-source rebuild keeps the registry class
    // its spec name names so post-autosize construction reaches the right
    // variant.
    if matches!(
        name,
        "GSHP Heater" | "WSHP Heater" | "GSHP Cooler" | "WSHP Cooler"
    ) {
        config.ochre_class = name.to_string();
    }
    Ok(config)
}

/// The operating axis of a programmatic DX equipment spec.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DxAxis {
    Cooling,
    Heating,
}

/// Whether the runtime treats this spec as a mini-split.
pub(crate) fn is_mini_split_spec(spec: &EquipmentSpec) -> bool {
    matches!(spec.name.as_str(), "MSHP Cooler" | "MSHP Heater")
        || spec
            .parameters
            .get("is_mini_split")
            .and_then(Value::as_bool)
            == Some(true)
        || (spec.name == "Air Conditioner"
            && spec.parameters.get("system_type").and_then(Value::as_str) == Some("mini-split"))
}

/// Whether a measured capacity table already describes the runtime ladder.
/// Every cooling table and every multi-entry heating table is authoritative.
/// A one-capacity mini-split heater instead expands through the fallback.
pub(crate) fn measured_capacity_table_is_authoritative(
    params: &Map<String, Value>,
    axis: DxAxis,
) -> bool {
    extract_stage_values(params, axis.stage_capacity_key())
        .is_some_and(|stages| !axis.is_heating() || stages.len() > 1)
}

impl DxAxis {
    /// The axis a programmatic DX equipment family resolves, or `None` for a
    /// spec the composition-time resolver does not own.
    pub(crate) fn for_equipment(name: &str) -> Option<Self> {
        match name {
            "Air Conditioner" | "Room AC" | "ASHP Cooler" | "MSHP Cooler" => Some(Self::Cooling),
            "ASHP Heater" | "MSHP Heater" => Some(Self::Heating),
            _ => None,
        }
    }

    pub(crate) fn is_heating(self) -> bool {
        matches!(self, Self::Heating)
    }

    pub(crate) fn autosize_key(self) -> &'static str {
        if self.is_heating() {
            "autosize_heating"
        } else {
            "autosize_cooling"
        }
    }

    pub(crate) fn capacity_key(self) -> &'static str {
        if self.is_heating() {
            "heating_capacity_w"
        } else {
            "cooling_capacity_w"
        }
    }

    pub(crate) fn stage_capacity_key(self) -> &'static str {
        if self.is_heating() {
            "heating_capacity_w_stage"
        } else {
            "cooling_capacity_w_stage"
        }
    }

    pub(crate) fn stage_eir_key(self) -> &'static str {
        if self.is_heating() {
            "heating_eir_stage"
        } else {
            "cooling_eir_stage"
        }
    }

    /// The per-stage capacity-ratio key prefix the resolver writes beside
    /// the absolute stage capacities.
    pub(crate) fn stage_ratio_key(self) -> &'static str {
        if self.is_heating() {
            "heating_capacity_ratio_stage"
        } else {
            "cooling_capacity_ratio_stage"
        }
    }
}

/// Resolve a programmatic or Python DX equipment spec's rating, stage table,
/// curves, and speed metadata into the same typed config the HPXML resolver
/// produces.
///
/// This is the composition-time seam: a `hares-core` blueprint builder calls
/// it once per added spec, after the spec's bag has landed on its typed
/// config, so a programmatic DX unit shares the shipped defaults store's
/// rating lookup, interpolation, downsampling, `CSPF` handling, and curve
/// selection instead of duplicating that logic.
///
/// Caller-declared inputs win: an explicit curve set suppresses only default
/// curve emission, while a measured stage table bypasses rating-based stage
/// fabrication. Otherwise the axis resolves from the spec's rating through
/// `apply_multispeed_parameters`. The typed config is rebuilt when the
/// resolve changed the parameters and the spec is not autosized.
///
/// # Errors
///
/// A malformed `rating` payload, an autosized spec that also declares an
/// absolute stage-capacity table, an invalid fixed-speed `CSPF` cycling
/// coefficient, or a stage-table resolution failure.
pub fn resolve_dx_spec_with_defaults(
    spec: &mut EquipmentSpec,
    defaults: &DefaultsStore,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let Some(axis) = DxAxis::for_equipment(&spec.name) else {
        return Ok(());
    };
    let name = spec.name.clone();
    let display = spec.instance_name.clone().unwrap_or_else(|| name.clone());
    let is_ductless = matches!(name.as_str(), "Room AC" | "MSHP Cooler" | "MSHP Heater");

    materialize_typed_dx_parameters(spec, axis);
    let scalar_eir_key = dx_scalar_eir_key(axis, &name);
    let explicit_scalar_eir = spec
        .parameters
        .get(scalar_eir_key)
        .and_then(Value::as_f64)
        .is_some();
    normalize_dx_speed_control_mode(&mut spec.parameters, &display)?;
    let mut changed = fold_declared_rating(
        &mut spec.parameters,
        &name,
        is_ductless,
        axis.is_heating(),
        &display,
    )?;

    let autosized = spec
        .parameters
        .get(axis.autosize_key())
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let declared_stage_caps = extract_stage_values(&spec.parameters, axis.stage_capacity_key());
    let declared_stage_eirs = extract_stage_values(&spec.parameters, axis.stage_eir_key());
    let declared_stage_shrs = (axis == DxAxis::Cooling)
        .then(|| extract_stage_values(&spec.parameters, "shr"))
        .flatten();

    // Room AC is scalar regardless of the rating kind. A multi-speed
    // declaration or stage table would be silently discarded by the scalar
    // `RoomAcConfig`, so it fails closed here exactly as the HPXML path does.
    if name == "Room AC" {
        let declared_count = spec
            .parameters
            .get("number_of_speeds")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let declared_mode = spec
            .parameters
            .get("speed_control_mode")
            .and_then(Value::as_str);
        if declared_count != 1
            || declared_stage_caps.is_some()
            || declared_stage_eirs.is_some()
            || extract_stage_values(&spec.parameters, "shr").is_some()
            || declared_mode.is_some_and(|mode| mode != "single_speed")
        {
            return Err(HpxmlError::MissingRatedPointData {
                system: display.clone(),
                reason: "Room AC is scalar in HARES; a multi-speed declaration or stage \
                         table cannot be applied to it"
                    .to_string(),
            });
        }
    }

    if autosized && declared_stage_caps.is_some() {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}': autosize is true and an absolute \
                 stage-capacity table is declared; an autosized capacity has no \
                 scaling reference for absolute stages, so supply a rated \
                 capacity or drop the stage table"
            )
            .into(),
        ));
    }

    // A fixed-stage mode is itself a count declaration. Materialize that
    // count so the raw builders do not mistake its serde default for a
    // contradictory one-speed declaration.
    if spec.parameters.get("number_of_speeds").is_none()
        && let Some(mode) = spec
            .parameters
            .get("speed_control_mode")
            .and_then(Value::as_str)
    {
        let count = match mode {
            "single_speed" => Some(1),
            "two_speed" | "two_speed_setpoint" | "two_speed_time" | "two_speed_alternating" => {
                Some(2)
            }
            "variable_speed" | "multi_speed_interpolated" => Some(4),
            _ => None,
        };
        if let Some(count) = count {
            spec.parameters
                .insert("number_of_speeds".to_string(), json!(count));
            changed = true;
        }
    }

    // Infer the stage count only when the caller declared neither a control
    // mode nor a speed count: from an explicit table's length, else the
    // mini-split four-speed default, else the rated cooling efficiency's
    // SEER/EER threshold. A declared value always wins.
    if spec.parameters.get("number_of_speeds").is_none()
        && spec.parameters.get("speed_control_mode").is_none()
    {
        if let Some(caps) = &declared_stage_caps {
            spec.parameters
                .insert("number_of_speeds".to_string(), json!(caps.len()));
            changed = true;
        } else if matches!(name.as_str(), "MSHP Cooler" | "MSHP Heater") {
            set_speed_fallback(&mut spec.parameters, 4);
            changed = true;
        } else if !explicit_scalar_eir
            && (seer_from_params(&spec.parameters).is_some()
                || eer_from_params(&spec.parameters).is_some()
                || cspf_from_params(&spec.parameters).is_some())
        {
            apply_default_hvac_speed_fallback(
                &mut spec.parameters,
                &name,
                "EquipmentSpec",
                "DX equipment",
                &display,
            )?;
            changed = true;
        }
    }

    // A declared curve set or measured stage table is authoritative; only an
    // otherwise-unresolved axis with a resolvable efficiency is fabricated
    // from the rating. An `eir`-only spec keeps its caller-built typed config
    // rather than being routed through the efficiency-derived builder. Parse
    // every declared typed set here, including one on an unchanged typed
    // config that needs no rebuild: composition stores only payloads the
    // read-only stage-table extractor can deserialize without panicking.
    let declared_curve_set = curves_from_params(&spec.parameters, &display)?;
    let declared_curves = declared_curve_set.is_some()
        || [
            "capacity_biquadratic_coeffs",
            "eir_biquadratic_coeffs",
            "eir_plr_coefficients",
            "cap_ff_coeffs",
            "eir_ff_coeffs",
        ]
        .iter()
        .any(|key| spec.parameters.get(*key).and_then(Value::as_str).is_some());
    let has_efficiency = [
        "efficiency_seer",
        "efficiency_eer",
        "efficiency_hspf",
        "efficiency_cop",
        "cooling_efficiency",
        "heating_efficiency",
    ]
    .iter()
    .any(|key| spec.parameters.get(*key).and_then(Value::as_f64).is_some());
    if declared_stage_caps.is_none() && declared_stage_eirs.is_none() && has_efficiency {
        apply_multispeed_parameters_with_curve_emission(
            &mut spec.parameters,
            defaults,
            &name,
            &display,
            axis.is_heating(),
            warnings,
            !declared_curves,
            !explicit_scalar_eir,
        )?;
        changed = true;
    }
    if let Some(shrs) = &declared_stage_shrs {
        for (index, shr) in shrs.iter().enumerate() {
            spec.parameters.insert(format!("shr_{index}"), json!(shr));
        }
    }

    if axis == DxAxis::Cooling {
        changed |= apply_fixed_speed_cspf_plf_cd(&mut spec.parameters, &display)?;
    }

    if !autosized {
        changed |= derive_capacity_from_final_stage(&mut spec.parameters, axis);
    }
    // EIR is not autosized: deriving it now keeps the deferred rebuild
    // identical to an up-front resolve, including when no rating remains.
    changed |= derive_eir_from_final_stage(&mut spec.parameters, axis, &name);
    validate_runtime_stage_ladders(spec, axis)?;

    // A measured capacity ladder bypasses rating fabrication, but it must
    // not strand a multi-speed CSPF unit on the fixed-speed analytical EIR
    // conversion. Native/bridged resolution or a measured EIR must supply
    // the efficiency instead.
    if axis == DxAxis::Cooling
        && n_speeds_from_params(&display, &spec.parameters)? > 1
        && cspf_from_params(&spec.parameters).is_some()
        && extract_stage_values(&spec.parameters, axis.stage_eir_key()).is_none()
        && spec
            .parameters
            .get(scalar_eir_key)
            .and_then(Value::as_f64)
            .is_none()
    {
        return Err(HpxmlError::MissingRatedPointData {
            system: display.clone(),
            reason: "a multi-speed CSPF cooling rating needs resolved or measured stage EIRs; \
                     the fixed-speed CSPF-to-EIR conversion does not apply"
                .to_string(),
        });
    }

    if autosized {
        validate_autosized_dx_parameters(spec, axis)?;
    } else if changed || spec.typed_config.is_none() {
        let resolved = rebuild_dx_typed_config(spec, axis)?;
        validate_dx_typed_config(&resolved)?;
        spec.typed_config = Some(resolved);
    }
    Ok(())
}

/// Materialize the typed config spellings used by programmatic specs into the
/// resolver's raw channel. Rating mathematics remains in the shared resolver;
/// this adapter only renames scalars and expands typed stage arrays.
fn materialize_typed_dx_parameters(spec: &mut EquipmentSpec, axis: DxAxis) {
    let typed_fields = spec
        .typed_config
        .as_ref()
        .and_then(|config| match &config.payload {
            ConfigPayload::Typed {
                data: Value::Object(fields),
                ..
            } => Some(fields.clone()),
            _ => None,
        });
    let fields = typed_fields.as_ref();
    let standalone_ac = matches!(spec.name.as_str(), "Air Conditioner" | "Room AC");
    let typed_capacity = if standalone_ac {
        "capacity_w"
    } else {
        axis.capacity_key()
    };
    let typed_eir = if standalone_ac {
        "eir"
    } else if axis.is_heating() {
        "heating_eir"
    } else {
        "cooling_eir"
    };
    copy_typed_parameter(
        &mut spec.parameters,
        fields,
        &spec.typed_overrides,
        typed_capacity,
        axis.capacity_key(),
    );
    // `eir` on standalone AC typed configs is a required non-optional struct
    // field. When the raw parameter bag already states a rating or seasonal
    // efficiency and `typed_overrides` did not override `eir`, do not mistake
    // the struct's placeholder scalar for a caller-declared measured EIR.
    let has_rating_or_efficiency = spec.parameters.get("rating").is_some_and(|v| !v.is_null())
        || [
            "efficiency_seer",
            "efficiency_eer",
            "efficiency_hspf",
            "efficiency_cop",
            "cooling_efficiency",
            "heating_efficiency",
        ]
        .iter()
        .any(|key| spec.parameters.get(*key).and_then(Value::as_f64).is_some());
    if spec.typed_overrides.contains_key(typed_eir) || !has_rating_or_efficiency {
        copy_typed_parameter(
            &mut spec.parameters,
            fields,
            &spec.typed_overrides,
            typed_eir,
            typed_eir,
        );
    }
    // `number_of_speeds` is a non-optional typed field with a serde default
    // of one. An explicit override or a non-default typed value is a real
    // declaration; an unoverridden default of one remains eligible for
    // rating-based inference. Constructors that serialize the typed fields
    // into `parameters` already supply their count directly.
    if spec.typed_overrides.contains_key("number_of_speeds")
        || fields
            .and_then(|fields| fields.get("number_of_speeds"))
            .and_then(Value::as_u64)
            .is_some_and(|count| count != 1)
    {
        copy_typed_parameter(
            &mut spec.parameters,
            fields,
            &spec.typed_overrides,
            "number_of_speeds",
            "number_of_speeds",
        );
    }
    for key in [
        "curves",
        "plf_cd",
        "speed_control_mode",
        "min_compressor_fraction",
        "system_type",
        "is_mini_split",
        "compressor_pair_id",
        "design_airflow_m3_s",
        "crankcase_heater_w",
        "crankcase_heater_threshold_c",
        "crankcase_capacity_curve_coeffs",
        "min_oat_cooling_c",
        "shr",
        "biquadratic_x1_min",
        "biquadratic_x1_max",
        "biquadratic_x2_min",
        "biquadratic_x2_max",
        "ff_min",
        "ff_max",
        "plf_min",
        "plf_max",
        "capacity_biquadratic_coeffs",
        "eir_biquadratic_coeffs",
        "eir_plr_coefficients",
        "cap_ff_coeffs",
        "eir_ff_coeffs",
    ] {
        copy_typed_parameter(
            &mut spec.parameters,
            fields,
            &spec.typed_overrides,
            key,
            key,
        );
    }

    let (typed_caps, typed_eirs) = match (axis, standalone_ac) {
        (DxAxis::Cooling, true) => ("stage_capacities_w", "stage_eirs"),
        (DxAxis::Cooling, false) => ("stage_cooling_capacities_w", "stage_cooling_eirs"),
        (DxAxis::Heating, _) => ("stage_heating_capacities_w", "stage_heating_eirs"),
    };
    copy_typed_stage_array(
        &mut spec.parameters,
        fields,
        &spec.typed_overrides,
        typed_caps,
        axis.stage_capacity_key(),
    );
    copy_typed_stage_array(
        &mut spec.parameters,
        fields,
        &spec.typed_overrides,
        typed_eirs,
        axis.stage_eir_key(),
    );
    if axis == DxAxis::Cooling {
        copy_typed_stage_array(
            &mut spec.parameters,
            fields,
            &spec.typed_overrides,
            "stage_shrs",
            "shr",
        );
    }
}

/// Normalize the raw and typed spellings of the public speed-control field.
/// Unknown values are rejected before the resolver can mistake them for an
/// absent mode and silently select a one-speed default.
fn normalize_dx_speed_control_mode(
    params: &mut Map<String, Value>,
    display: &str,
) -> std::result::Result<(), HpxmlError> {
    let Some(value) = params.get("speed_control_mode").cloned() else {
        return Ok(());
    };
    let normalized = if let Some(mode) = value.as_str() {
        match mode {
            "single" | "single_speed" | "single-speed" | "SingleSpeed" => "single_speed",
            "two" | "two_speed" | "two-speed" => "two_speed",
            "two_speed_setpoint" | "TwoSpeedSetpoint" => "two_speed_setpoint",
            "two_speed_time" | "two-speed-time" | "time" | "TwoSpeedTime" => "two_speed_time",
            "two_speed_alternating"
            | "two-speed-alternating"
            | "time2"
            | "alternating"
            | "TwoSpeedAlternating" => "two_speed_alternating",
            "variable" | "variable_speed" | "variable-speed" | "ideal" | "VariableSpeedIdeal" => {
                "variable_speed"
            }
            "four"
            | "four_speed"
            | "four-speed"
            | "multi_speed"
            | "multi-speed"
            | "multi_speed_interpolated"
            | "MultiSpeedInterpolated" => "multi_speed_interpolated",
            _ => {
                return Err(HpxmlError::Parse(
                    format!("equipment '{display}': unrecognized speed_control_mode '{mode}'")
                        .into(),
                ));
            }
        }
    } else if let Some(mode) = value.as_u64() {
        match mode {
            1 => "single_speed",
            2 => "two_speed",
            4 => "multi_speed_interpolated",
            0 | 3 => "variable_speed",
            _ => {
                return Err(HpxmlError::Parse(
                    format!(
                        "equipment '{display}': unrecognized numeric speed_control_mode {mode}"
                    )
                    .into(),
                ));
            }
        }
    } else {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}': speed_control_mode must be a string or supported integer"
            )
            .into(),
        ));
    };
    if value.as_str() != Some(normalized) {
        params.insert(
            "speed_control_mode".to_string(),
            Value::String(normalized.to_string()),
        );
    }
    Ok(())
}

fn copy_typed_parameter(
    params: &mut Map<String, Value>,
    typed_fields: Option<&Map<String, Value>>,
    typed_overrides: &Map<String, Value>,
    typed_key: &str,
    raw_key: &str,
) {
    if typed_overrides.contains_key(typed_key) {
        if let Some(value) = typed_fields
            .and_then(|fields| fields.get(typed_key))
            .cloned()
        {
            params.insert(raw_key.to_string(), value);
        } else {
            params.remove(raw_key);
        }
        return;
    }
    if params.contains_key(raw_key) {
        return;
    }
    let value = params.get(typed_key).cloned().or_else(|| {
        typed_fields
            .and_then(|fields| fields.get(typed_key))
            .cloned()
    });
    if let Some(value) = value {
        params.insert(raw_key.to_string(), value);
    }
}

fn copy_typed_stage_array(
    params: &mut Map<String, Value>,
    typed_fields: Option<&Map<String, Value>>,
    typed_overrides: &Map<String, Value>,
    typed_key: &str,
    raw_prefix: &str,
) {
    let overridden = typed_overrides.contains_key(typed_key);
    if overridden {
        // Replace the whole old ladder, including any trailing entries the
        // landed array no longer carries.
        for index in 0..32 {
            params.remove(&format!("{raw_prefix}_{index}"));
        }
    } else if extract_stage_values(params, raw_prefix).is_some() {
        return;
    }
    let value = if overridden {
        typed_fields
            .and_then(|fields| fields.get(typed_key))
            .cloned()
    } else {
        params.get(typed_key).cloned().or_else(|| {
            typed_fields
                .and_then(|fields| fields.get(typed_key))
                .cloned()
        })
    };
    let Some(stages) = value.as_ref().and_then(Value::as_array) else {
        return;
    };
    for (index, value) in stages.iter().enumerate() {
        if value.as_f64().is_some() {
            params.insert(format!("{raw_prefix}_{index}"), value.clone());
        }
    }
}

/// Write a numeric parameter, returning whether it changed.
fn set_param_f64(params: &mut Map<String, Value>, key: &str, value: f64) -> bool {
    if params.get(key).and_then(Value::as_f64) == Some(value) {
        return false;
    }
    params.insert(key.to_string(), json!(value));
    true
}

/// Write a string parameter, returning whether it changed.
fn set_param_str(params: &mut Map<String, Value>, key: &str, value: &str) -> bool {
    if params.get(key).and_then(Value::as_str) == Some(value) {
        return false;
    }
    params.insert(key.to_string(), Value::String(value.to_string()));
    true
}

/// Fold a declared `rating` payload into the efficiency keys the resolver and
/// typed builders read, mirroring [`insert_efficiency_params`]'s channel
/// spelling: the metric's specific key plus the axis's generic
/// `*_efficiency` value and units channel that the multi-speed resolver's
/// speed and startup-degradation fallbacks read. Returns whether any key
/// changed.
fn fold_declared_rating(
    params: &mut Map<String, Value>,
    equipment_name: &str,
    is_ductless: bool,
    is_heating: bool,
    display: &str,
) -> std::result::Result<bool, HpxmlError> {
    let Some(value) = params.get("rating") else {
        return Ok(false);
    };
    if value.is_null() {
        return Ok(false);
    }
    let rating: crate::hvac_rating::HvacRating =
        serde_json::from_value(value.clone()).map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{display}': its 'rating' payload is invalid: {err}").into(),
            )
        })?;
    if !rating.value.is_finite() || rating.value <= 0.0 {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}': its 'rating' value must be finite and positive, got {}",
                rating.value
            )
            .into(),
        ));
    }
    use HvacRatingKind::{Ceer, Cop, Cspf, Eer, Eer2, Hspf, Hspf2, KwPerTon, Seer, Seer2};
    let supported = if is_heating {
        matches!(rating.kind, Hspf | Hspf2 | Cop)
    } else if equipment_name == "Room AC" {
        matches!(rating.kind, Eer | Eer2 | Ceer | KwPerTon | Cop | Cspf)
    } else {
        matches!(
            rating.kind,
            Seer | Seer2 | Eer | Eer2 | KwPerTon | Cop | Cspf
        )
    };
    if !supported {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{display}': rating kind {} is not supported for {equipment_name}",
                rating.kind.as_str()
            )
            .into(),
        ));
    }
    let canonical = canonicalize_rating(rating.kind, rating.value, is_ductless);
    let mut changed = false;
    // The declared rating is the current efficiency declaration. Remove every
    // older channel before writing it: the multi-speed lookup prefers SEER or
    // HSPF over the generic channel, so a stale alternate would otherwise win
    // over an EER/COP rating and silently resolve the wrong equipment.
    let (generic_value_key, generic_units_key) = if is_heating {
        ("heating_efficiency", "heating_efficiency_units")
    } else {
        ("cooling_efficiency", "cooling_efficiency_units")
    };
    for key in [
        "efficiency_seer",
        "efficiency_eer",
        "efficiency_hspf",
        "efficiency_cop",
        "efficiency_afue",
        generic_value_key,
        generic_units_key,
    ] {
        changed |= params.remove(key).is_some();
    }
    let specific = match canonical.kind {
        HvacRatingKind::Seer => Some("efficiency_seer"),
        HvacRatingKind::Eer => Some("efficiency_eer"),
        HvacRatingKind::Hspf => Some("efficiency_hspf"),
        HvacRatingKind::Cop => Some("efficiency_cop"),
        HvacRatingKind::Afue => Some("efficiency_afue"),
        HvacRatingKind::Percent => None,
        HvacRatingKind::Seer2
        | HvacRatingKind::Eer2
        | HvacRatingKind::Ceer
        | HvacRatingKind::KwPerTon
        | HvacRatingKind::Hspf2
        | HvacRatingKind::Cspf => None,
    };
    if let Some(key) = specific {
        changed |= set_param_f64(params, key, canonical.value);
    }
    changed |= set_param_f64(params, generic_value_key, canonical.value);
    changed |= set_param_str(params, generic_units_key, canonical.kind.unit_label());
    // A raw CSPF keeps its own generic channel so the multi-speed path can
    // query native CSPF rows rather than the converted EER.
    if rating.kind == HvacRatingKind::Cspf {
        changed |= set_param_f64(params, generic_value_key, rating.value);
        changed |= set_param_str(params, generic_units_key, "CSPF");
    }
    Ok(changed)
}

/// Apply the ISO 16358-1 fixed-speed `CSPF` cycling coefficient.
///
/// A fixed-speed `CSPF` unit governs cycling through `plf_cd = 0.25`; any
/// other declared value invalidates the conversion and is refused. Returns
/// whether the coefficient was set.
fn apply_fixed_speed_cspf_plf_cd(
    params: &mut Map<String, Value>,
    display: &str,
) -> std::result::Result<bool, HpxmlError> {
    if cspf_from_params(params).is_none() || n_speeds_from_params(display, params)? != 1 {
        return Ok(false);
    }
    match params.get("plf_cd").and_then(Value::as_f64) {
        Some(value) if value != ISO16358_FSD_CD => Err(HpxmlError::Parse(
            format!(
                "equipment '{display}': a fixed-speed CSPF rating requires the ISO \
                 16358-1 cycling coefficient plf_cd = {ISO16358_FSD_CD}, got {value}"
            )
            .into(),
        )),
        Some(_) => Ok(false),
        None => {
            params.insert("plf_cd".to_string(), json!(ISO16358_FSD_CD));
            Ok(true)
        }
    }
}

/// The top-level typed fields DX resolution owns. Shared by the deferred
/// resolver rebuild and the autosize merge so caller-supplied fields outside
/// this set survive both rebuilds.
pub const DX_RESOLVED_FIELDS: &[&str] = &[
    "capacity_w",
    "eir",
    "heating_capacity_w",
    "heating_eir",
    "cooling_capacity_w",
    "cooling_eir",
    "stage_capacities_w",
    "stage_eirs",
    "stage_shrs",
    "stage_heating_capacities_w",
    "stage_heating_eirs",
    "stage_cooling_capacities_w",
    "stage_cooling_eirs",
    "number_of_speeds",
    "speed_control_mode",
    "min_compressor_fraction",
    "curves",
    "plf_cd",
    "shr",
    "biquadratic_x1_min",
    "biquadratic_x1_max",
    "biquadratic_x2_min",
    "biquadratic_x2_max",
    "ff_min",
    "ff_max",
    "plf_min",
    "plf_max",
    "capacity_biquadratic_coeffs",
    "eir_biquadratic_coeffs",
    "eir_plr_coefficients",
    "cap_ff_coeffs",
    "eir_ff_coeffs",
];

/// The subset of `DX_RESOLVED_FIELDS` owned by a single DX operating axis.
/// Fields belonging exclusively to the companion heat-pump axis are omitted so
/// resolving one axis never deletes the other axis's configuration from a
/// previous typed payload.
fn dx_resolved_fields_for_axis(axis: DxAxis) -> Vec<&'static str> {
    const HEATING_FIELDS: &[&str] = &[
        "heating_capacity_w",
        "heating_eir",
        "stage_heating_capacities_w",
        "stage_heating_eirs",
    ];
    const COOLING_FIELDS: &[&str] = &[
        "capacity_w",
        "eir",
        "cooling_capacity_w",
        "cooling_eir",
        "stage_capacities_w",
        "stage_eirs",
        "stage_shrs",
        "stage_cooling_capacities_w",
        "stage_cooling_eirs",
        "shr",
    ];
    DX_RESOLVED_FIELDS
        .iter()
        .copied()
        .filter(|field| {
            if HEATING_FIELDS.contains(field) {
                axis == DxAxis::Heating
            } else if COOLING_FIELDS.contains(field) {
                axis == DxAxis::Cooling
            } else {
                true
            }
        })
        .collect()
}

/// The DX resolved fields whose rebuild an autosized equipment class deferred
/// until autosizing, restricted to the axis that class's resolver owns. Fields
/// belonging only to the companion heat-pump axis remain on the previous config.
#[must_use]
pub fn deferred_dx_resolved_fields(
    name: &str,
    needs_heating: bool,
    needs_cooling: bool,
) -> Option<Vec<&'static str>> {
    let axis = match name {
        "Air Conditioner" | "Room AC" | "ASHP Cooler" | "MSHP Cooler" if needs_cooling => {
            DxAxis::Cooling
        }
        "ASHP Heater" | "MSHP Heater" if needs_heating => DxAxis::Heating,
        _ => return None,
    };
    Some(dx_resolved_fields_for_axis(axis))
}

/// Merge resolver-owned fields from a rebuilt typed config onto a previous
/// typed payload.
///
/// Top-level `resolved_fields` follow insert-or-remove: a key present in the
/// rebuilt payload replaces the previous value and a key the rebuild omitted
/// is removed, so no stale placeholder survives. Listed nested `duct_fields`
/// follow the same insert-or-remove rule, including optional geometry whose
/// absence selects a safe fallback. Unlisted caller-supplied duct fields stay
/// intact. Metadata carried outside the typed payload (`setpoints_reconciled`,
/// `hvac_controller`, `zip`, `electrical_bus_id`) comes from `previous`;
/// `rebuilt` supplies the name and payload envelope.
///
/// # Errors
///
/// The merged payload fails its registered typed schema validation.
pub fn merge_rebuilt_typed_config(
    previous: &EquipmentConfig,
    rebuilt: &EquipmentConfig,
    resolved_fields: &[&str],
    duct_fields: &[&str],
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let with_previous_metadata = |mut config: EquipmentConfig| {
        config.setpoints_reconciled = previous.setpoints_reconciled.clone();
        config.hvac_controller = previous.hvac_controller;
        config.zip = previous.zip;
        config.electrical_bus_id = previous.electrical_bus_id;
        config
    };
    let ConfigPayload::Typed {
        data: Value::Object(previous_fields),
        ..
    } = &previous.payload
    else {
        return Ok(with_previous_metadata(rebuilt.clone()));
    };
    let ConfigPayload::Typed {
        type_name,
        version,
        data: Value::Object(resolved),
    } = &rebuilt.payload
    else {
        return Ok(with_previous_metadata(rebuilt.clone()));
    };
    let mut merged = previous_fields.clone();
    for key in resolved_fields {
        if let Some(value) = resolved.get(*key) {
            merged.insert((*key).to_string(), value.clone());
        } else {
            merged.remove(*key);
        }
    }
    for container in ["duct", "ducts"] {
        let Some(Value::Object(rebuilt_duct)) = resolved.get(container) else {
            continue;
        };
        if !merged.contains_key(container) {
            merged.insert(container.to_string(), Value::Object(Map::new()));
        }
        let Some(Value::Object(previous_duct)) = merged.get_mut(container) else {
            continue;
        };
        for key in duct_fields {
            if let Some(value) = rebuilt_duct.get(*key)
                && !value.is_null()
            {
                previous_duct.insert((*key).to_string(), value.clone());
            } else {
                previous_duct.remove(*key);
            }
        }
    }
    let data = Value::Object(merged);
    hares_equipment::validate_typed_payload_detailed(type_name, &data).map_err(|err| {
        HpxmlError::Parse(
            format!(
                "equipment '{}': its resolved typed config is invalid: {err}",
                rebuilt.name
            )
            .into(),
        )
    })?;
    let mut merged_config = rebuilt.clone();
    merged_config.payload = ConfigPayload::Typed {
        type_name: type_name.clone(),
        version: *version,
        data,
    };
    Ok(with_previous_metadata(merged_config))
}

/// Rebuild only the fields DX resolution owns for `axis`, retaining every
/// unrelated typed field, companion heat-pump axis fields, and the landed
/// values of caller overrides.
fn rebuild_dx_typed_config(
    spec: &EquipmentSpec,
    axis: DxAxis,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let display = spec.instance_name.as_deref().unwrap_or(&spec.name);
    let mut rebuilt =
        rebuild_hvac_typed_config(&spec.name, &spec.parameters, &DuctDseParams::default())?;
    rebuilt.name = display.to_string();
    let Some(previous_config) = spec.typed_config.as_ref() else {
        return Ok(rebuilt);
    };
    let resolved_fields = dx_resolved_fields_for_axis(axis);
    merge_rebuilt_typed_config(previous_config, &rebuilt, &resolved_fields, &[])
}

/// Run the owning typed config's semantic validation after resolution. Serde
/// checks shape; these validators own stage-count and mode consistency.
fn validate_dx_typed_config(config: &EquipmentConfig) -> std::result::Result<(), HpxmlError> {
    match config.ochre_class.as_str() {
        "Air Conditioner" => config.typed::<CentralAirConditionerConfig>()?.validate()?,
        "Room AC" => config.typed::<RoomAcConfig>()?.validate()?,
        "ASHP Heater" | "MSHP Heater" => config.typed::<HeatPumpHeaterConfig>()?.validate()?,
        "ASHP Cooler" | "MSHP Cooler" => config.typed::<HeatPumpCoolerConfig>()?.validate()?,
        other => {
            return Err(HpxmlError::Parse(
                format!("DX resolution produced unrecognized equipment class '{other}'").into(),
            ));
        }
    }
    Ok(())
}

/// Validate an autosized axis without publishing a placeholder capacity. The
/// discarded build reuses the owning config's stage/mode validator, so
/// contradictory declarations fail at composition rather than after autosize.
fn validate_autosized_dx_parameters(
    spec: &EquipmentSpec,
    axis: DxAxis,
) -> std::result::Result<(), HpxmlError> {
    let mut params = spec.parameters.clone();
    params
        .entry(axis.capacity_key().to_string())
        .or_insert_with(|| json!(1.0));
    let config = rebuild_hvac_typed_config(&spec.name, &params, &DuctDseParams::default())?;
    validate_dx_typed_config(&config)
}

/// Derive an omitted scalar capacity from the final declared stage capacity.
/// Returns whether the scalar was set.
fn derive_capacity_from_final_stage(params: &mut Map<String, Value>, axis: DxAxis) -> bool {
    if params
        .get(axis.capacity_key())
        .and_then(Value::as_f64)
        .is_some()
    {
        return false;
    }
    let Some(last) = extract_stage_values(params, axis.stage_capacity_key())
        .and_then(|stages| stages.last().copied())
    else {
        return false;
    };
    params.insert(axis.capacity_key().to_string(), json!(last));
    true
}

/// The scalar EIR key a DX builder reads on this axis.
fn dx_scalar_eir_key(axis: DxAxis, equipment_name: &str) -> &'static str {
    if matches!(equipment_name, "Air Conditioner" | "Room AC") {
        "eir"
    } else if axis.is_heating() {
        "heating_eir"
    } else {
        "cooling_eir"
    }
}

/// Check measured EIR/SHR tables against the capacity ladder the equipment
/// will actually build. This includes ratio-derived ladders and the shared
/// mini-split fallback, rather than only the declared `number_of_speeds`.
fn validate_runtime_stage_ladders(
    spec: &EquipmentSpec,
    axis: DxAxis,
) -> std::result::Result<(), HpxmlError> {
    let params = &spec.parameters;
    let absolute = extract_stage_values(params, axis.stage_capacity_key());
    let ratios = extract_stage_values(params, axis.stage_ratio_key());
    let is_mini_split = is_mini_split_spec(spec);
    let fallback_len = || {
        let declared = speed_control_mode_from_params(params, axis.is_heating())
            .and_then(SpeedControlMode::declared_stage_count);
        hares_equipment::hvac::heat_pump::mini_split_fallback_capacity_ratios(
            axis.is_heating(),
            declared,
            params
                .get("min_compressor_fraction")
                .and_then(Value::as_f64),
        )
        .len()
    };
    // A one-capacity mini-split heater expands to its fallback ladder. Every
    // other explicit absolute table is authoritative, followed by a resolved
    // ratio table, then the fallback, then the ordinary scalar stage.
    let capacity_stages = if is_mini_split
        && axis.is_heating()
        && absolute.is_some()
        && !measured_capacity_table_is_authoritative(params, axis)
    {
        fallback_len()
    } else if let Some(stages) = absolute {
        stages.len()
    } else if let Some(stages) = ratios {
        stages.len()
    } else if is_mini_split {
        fallback_len()
    } else {
        1
    };
    let display = spec.instance_name.as_deref().unwrap_or(&spec.name);
    let check = |field: &str, values: Option<Vec<f64>>| -> std::result::Result<(), HpxmlError> {
        if let Some(values) = values
            && values.len() != capacity_stages
        {
            return Err(HpxmlError::Parse(
                format!(
                    "equipment '{display}': {field} has {} stage(s) but the runtime capacity \
                     ladder has {capacity_stages}; supply matching stage tables or none",
                    values.len()
                )
                .into(),
            ));
        }
        Ok(())
    };
    check(
        "stage_eirs",
        extract_stage_values(params, axis.stage_eir_key()),
    )?;
    if axis == DxAxis::Cooling {
        check("stage_shrs", extract_stage_values(params, "shr"))?;
    }
    Ok(())
}

/// Derive an omitted scalar EIR from the final declared stage EIR.
fn derive_eir_from_final_stage(
    params: &mut Map<String, Value>,
    axis: DxAxis,
    equipment_name: &str,
) -> bool {
    let key = dx_scalar_eir_key(axis, equipment_name);
    if params.get(key).and_then(Value::as_f64).is_some() {
        return false;
    }
    let Some(last) = extract_stage_values(params, axis.stage_eir_key())
        .and_then(|stages| stages.last().copied())
    else {
        return false;
    };
    params.insert(key.to_string(), json!(last));
    true
}

/// Resolve one side's leakage fraction from its explicit Percent/Fraction
/// component and any explicit `CFM25` measurement.
///
/// An explicit `Some(0.0)` stays distinct from an absent measurement (`None`)
/// so the caller can suppress the zone type's default leakage class or mark
/// the geometry incomplete for the dynamic duct model. Independent
/// Percent/Fraction and CFM25 ducts describe distinct leak paths, so their
/// resolved fractions add. Each component is validated on its own first, then
/// the sum: a programmatic `Building` can carry either out of range, and a
/// CFM25 measurement at or above the fan flow is invalid input. Both fail
/// closed with a typed physics error in every build profile rather than being
/// clamped.
fn resolve_side_leakage(
    side: &str,
    static_fraction: Option<f64>,
    cfm25: f64,
    cfm25_present: bool,
    fan_flow_m3_s: f64,
) -> std::result::Result<Option<f64>, HpxmlError> {
    if let Some(fraction) = static_fraction
        && (!fraction.is_finite() || !(0.0..1.0).contains(&fraction))
    {
        return Err(HpxmlError::from(HaresError::Physics(format!(
            "static {side} leakage fraction must be in [0, 1), got {fraction}"
        ))));
    }
    if !cfm25_present {
        return Ok(static_fraction);
    }
    let fan_flow_cfm = fan_flow_m3_s / CFM_TO_M3_S;
    let cfm25_fraction = cfm25 / fan_flow_cfm;
    let base = static_fraction.unwrap_or(0.0);
    let resolved = base + cfm25_fraction;
    if !resolved.is_finite() || !(0.0..1.0).contains(&resolved) {
        return Err(HpxmlError::from(HaresError::Physics(format!(
            "combined {side} leakage fraction {resolved} outside [0,1): \
             CFM25 leakage ({cfm25}) over fan flow ({fan_flow_cfm} CFM) \
             plus static fraction {base}"
        ))));
    }
    #[cfg(feature = "observe")]
    tracing::info!(
        target: "observe",
        column = "duct_cfm25_conversion",
        side,
        cfm25_raw = cfm25,
        fan_flow_m3_s,
        fan_flow_cfm,
        cfm25_fraction,
        static_fraction = base,
        resolved_fraction = resolved,
        "converted duct CFM25 to leakage fraction"
    );
    Ok(Some(resolved))
}

/// The effective fraction on one thermostat axis, matching runtime and
/// autosizing: an absent or null axis-specific value falls back to the
/// generic load fraction.
fn effective_axis_load_fraction(
    params: &Map<String, Value>,
    axis_fraction_key: &str,
) -> Option<f64> {
    params
        .get(axis_fraction_key)
        .and_then(Value::as_f64)
        .or_else(|| params.get("fraction_load_served").and_then(Value::as_f64))
}

/// The capacity a duct configuration may use on one thermostat axis.
///
/// A resolved axis load fraction of zero leaves only the positive-capacity
/// placeholder the equipment constructor requires. The runtime holds that unit
/// in `Standby` and it serves no flow, so its duct geometry is undefined:
/// deriving it from the placeholder turns any absolute `CFM25` leakage into a
/// fail-closed out-of-range fraction (a 1 Btu/h fan flow against a 75 `CFM25`
/// measurement is 2250). Returning zero makes [`compute_duct_config`] take its
/// documented no-duct path.
fn duct_config_capacity(axis_fraction: Option<f64>, capacity_w: f64) -> f64 {
    if axis_fraction.is_some_and(|fraction| fraction <= 0.0) {
        0.0
    } else {
        capacity_w
    }
}

/// Compute a `DuctConfig` from the duct parameter bundle produced by
/// `compute_duct_dse_params`.
///
/// The returned config carries the resolved geometry inputs (zone type, summed
/// duct UA, areas, nominal R-values, explicit or absent leakage fractions, and
/// house volume) rather than a pre-computed static DSE so equipment init can
/// select the dynamic duct model when the geometry is complete and fall back to
/// the corrected static ASHRAE 152 split otherwise. `CFM25` leakage is
/// converted to a fraction here because the equipment's airflow is known.
///
/// Returns `DuctConfig::default()` when no duct zone type was recorded (i.e.,
/// ducts are in conditioned space or absent) or the capacity is non-positive.
fn compute_duct_config(
    duct_params: &DuctDseParams,
    capacity_w: f64,
    is_heating: bool,
    explicit_airflow_m3_s_per_w: Option<f64>,
) -> std::result::Result<DuctConfig, HpxmlError> {
    use hares_physics::constants::{CFM_TO_M3_S, W_PER_TON};

    let Some(zone_type_str) = duct_params.zone_type.as_deref() else {
        return Ok(DuctConfig::default());
    };
    match zone_type_str {
        "attic_vented"
        | "attic_vented_radiant_barrier"
        | "attic_unvented"
        | "attic_unvented_radiant_barrier"
        | "garage"
        | "unvent_unins_crawlspace"
        | "unvent_crawlspace_ins_floor_wall"
        | "unvent_crawlspace_ins_floor"
        | "vent_unins_crawlspace"
        | "vent_crawlspace_ins_floor_wall"
        | "vent_crawlspace_ins_floor"
        | "unins_basement"
        | "basement_ins_walls"
        | "basement_ins_ceiling"
        | "under_slab"
        | "ext_walls" => {}
        other => {
            return Err(HpxmlError::InvalidField {
                path: "Ducts/zone type",
                system_kind: "Ducts",
                system_id: duct_params.zone_type.clone().unwrap_or_default(),
                value_received: other.to_string(),
                reason: "unrecognized duct zone type for the ASHRAE 152 duct DSE \
                         calculation; no default zone model may be substituted"
                    .into(),
            });
        }
    }

    if capacity_w <= 0.0 {
        return Ok(DuctConfig::default());
    }

    let cfm_per_ton = if is_heating { 350.0_f64 } else { 400.0_f64 };
    let fan_flow_m3_s = explicit_airflow_m3_s_per_w
        .map(|airflow| capacity_w * airflow)
        .unwrap_or_else(|| capacity_w * (cfm_per_ton * CFM_TO_M3_S / W_PER_TON));

    let supply_leak = resolve_side_leakage(
        "supply",
        duct_params.supply_leakage_frac,
        duct_params.supply_leakage_cfm25,
        duct_params.supply_cfm25_present,
        fan_flow_m3_s,
    )?;
    let return_leak = resolve_side_leakage(
        "return",
        duct_params.return_leakage_frac,
        duct_params.return_leakage_cfm25,
        duct_params.return_cfm25_present,
        fan_flow_m3_s,
    )?;

    Ok(DuctConfig {
        duct_zone_id: duct_params.zone_id,
        duct_zone_type: Some(zone_type_str.to_string()),
        duct_house_volume_m3: Some(duct_params.house_volume_m3),
        duct_supply_leakage_frac: supply_leak,
        duct_supply_area_m2: Some(duct_params.supply_area_m2),
        duct_supply_r_m2_k_w: Some(duct_params.supply_r_m2_k_w),
        duct_supply_ua_w_k: duct_params.supply_ua_w_k,
        duct_return_leakage_frac: return_leak,
        duct_return_area_m2: Some(duct_params.return_area_m2),
        duct_return_r_m2_k_w: Some(duct_params.return_r_m2_k_w),
        duct_return_ua_w_k: duct_params.return_ua_w_k,
        duct_latitude_deg: Some(duct_params.latitude_deg),
        duct_longitude_deg: Some(duct_params.longitude_deg),
        ..DuctConfig::default()
    })
}

/// Extract AFUE from the params map, trying both the bare AFUE tag path
/// and the AnnualHeatingEfficiency path.
///
/// Returns `Err(HpxmlError::MissingField)` if no AFUE value is found.
/// Returns `Err(HpxmlError::InvalidField)` if the value is outside [0.0, 1.0]
/// or non-finite. AFUE > 1.0 violates the Second Law of Thermodynamics;
/// AFUE < 0.0 is physically meaningless.
fn afue_from_params(
    params: &Map<String, Value>,
    name: &str,
    system_kind: &'static str,
) -> std::result::Result<f64, HpxmlError> {
    let value = params
        .get("efficiency_afue")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("heating_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("AFUE") || units.eq_ignore_ascii_case("PERCENT") {
                params.get("heating_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
        .ok_or_else(|| HpxmlError::MissingField {
            path: "HeatingSystem/AnnualHeatingEfficiency[AFUE]",
            system_kind,
            system_id: name.to_string(),
            reason: "AFUE is required to model combustion efficiency; no silent default permitted",
        })?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(HpxmlError::InvalidField {
            path: "HeatingSystem/AnnualHeatingEfficiency[AFUE]",
            system_kind,
            system_id: name.to_string(),
            value_received: format!("{value}"),
            reason:
                "AFUE must be in [0.0, 1.0]; AFUE > 1.0 violates the Second Law of Thermodynamics"
                    .into(),
        });
    }
    Ok(value)
}

/// Resolve the electric resistance energy input ratio (EIR) from the params map.
///
/// An explicit `eir` is authoritative and passes through verbatim: a direct EIR
/// already states electric input divided by delivered thermal output. Otherwise
/// the stated appliance efficiency (`heating_efficiency`, else `efficiency_cop`)
/// is inverted, `eir = 1.0 / eta`. Electric resistance heating converts all
/// electrical input to heat at the appliance, so the conventional efficiency is
/// 1.0 (EIR 1.0) per ASHRAE Handbook, HVAC Systems and Equipment 2020, Ch. 33
/// "Furnaces". HARES requires the input to state the efficiency explicitly
/// rather than silently defaulting: a misspelled key or absent field must fail
/// loudly. Every branch fails closed on a non-finite or out-of-domain value.
fn resistance_eir_from_params(
    params: &Map<String, Value>,
    name: &str,
    system_kind: &'static str,
) -> std::result::Result<f64, HpxmlError> {
    if let Some(raw) = params.get("eir") {
        let Some(value) = raw
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
        else {
            return Err(HpxmlError::InvalidField {
                path: "HeatingSystem/AnnualHeatingEfficiency",
                system_kind,
                system_id: name.to_string(),
                value_received: raw.to_string(),
                reason: "EIR must be a finite number greater than 0.0 (electric input \
                         divided by delivered thermal output)"
                    .into(),
            });
        };
        return Ok(value);
    }
    let raw = params
        .get("heating_efficiency")
        .or_else(|| params.get("efficiency_cop"))
        .ok_or_else(|| HpxmlError::MissingField {
            path: "HeatingSystem/AnnualHeatingEfficiency",
            system_kind,
            system_id: name.to_string(),
            reason: "Electric resistance efficiency must be specified explicitly; \
                     value 1.0 (100% appliance efficiency) per ASHRAE HVAC Systems \
                     & Equipment 2020 Ch. 33 is the conventional choice",
        })?;
    let invalid = |value_received: String| HpxmlError::InvalidField {
        path: "HeatingSystem/AnnualHeatingEfficiency",
        system_kind,
        system_id: name.to_string(),
        value_received,
        reason: "Electric resistance efficiency must be finite and in range (0.0, 1.0]; \
                 value 1.0 (100%) is the conventional choice"
            .into(),
    };
    let Some(value) = raw.as_f64() else {
        return Err(invalid(raw.to_string()));
    };
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(invalid(format!("{value}")));
    }
    Ok(1.0 / value)
}

/// Extract SEER from the params map.
fn seer_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("efficiency_seer")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("cooling_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("SEER") {
                params.get("cooling_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
}

/// Extract EER from the params map.
fn eer_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("efficiency_eer")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("cooling_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("EER") {
                params.get("cooling_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
}

/// Extract HSPF from the params map.
fn hspf_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("efficiency_hspf")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("heating_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("HSPF") {
                params.get("heating_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
}

/// Extract the cooling COP from the params map. Air-source heat pumps may
/// state a COP rating rather than SEER/EER; the cooling EIR is its reciprocal.
fn cooling_cop_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("efficiency_cop")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("cooling_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("COP") {
                params.get("cooling_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
}

/// Extract the heating COP from the params map. Ground-source and water-loop
/// heat pumps state a COP rating rather than HSPF; the heating EIR is its
/// reciprocal, exactly as the rated unit documents it.
fn heating_cop_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("efficiency_cop")
        .and_then(Value::as_f64)
        .or_else(|| {
            let units = params
                .get("heating_efficiency_units")
                .and_then(Value::as_str)?;
            if units.eq_ignore_ascii_case("COP") {
                params.get("heating_efficiency").and_then(Value::as_f64)
            } else {
                None
            }
        })
}

/// Extract number_of_speeds from params (defaults to 1).
///
/// An absent or JSON-null parameter is the default 1. A present value must
/// be a JSON unsigned integer in `1..=u8::MAX`; a zero, negative, fractional,
/// string, boolean, or out-of-range value is a parse error naming the
/// equipment, key, and received value.
fn n_speeds_from_params(name: &str, params: &Map<String, Value>) -> Result<u8, HpxmlError> {
    let Some(value) = params.get("number_of_speeds") else {
        return Ok(1);
    };
    if value.is_null() {
        return Ok(1);
    }
    let n = serde_json::from_value::<u8>(value.clone()).map_err(|err| {
        super::xml_helpers::malformed_rebuild_param(name, "number_of_speeds", value, err)
    })?;
    if n == 0 {
        return Err(super::xml_helpers::malformed_rebuild_param(
            name,
            "number_of_speeds",
            value,
            "expected an integer from 1 to 255",
        ));
    }
    Ok(n)
}

/// Map the resolver's `speed_control_mode` parameter onto the typed
/// [`SpeedControlMode`].
///
/// The two-speed token is axis-specific: cooling stages by setpoint error,
/// heating by elapsed time, matching the equipment layer's own conventions.
/// An absent or unrecognized token yields `None`, leaving the typed config to
/// derive its mode from the declared stage count.
pub(crate) fn speed_control_mode_from_params(
    params: &Map<String, Value>,
    is_heating: bool,
) -> Option<SpeedControlMode> {
    match params.get("speed_control_mode").and_then(Value::as_str)? {
        "single_speed" | "SingleSpeed" => Some(SpeedControlMode::SingleSpeed),
        "two_speed" => Some(if is_heating {
            SpeedControlMode::TwoSpeedTime
        } else {
            SpeedControlMode::TwoSpeedSetpoint
        }),
        "two_speed_setpoint" | "TwoSpeedSetpoint" => Some(SpeedControlMode::TwoSpeedSetpoint),
        "two_speed_time" | "TwoSpeedTime" => Some(SpeedControlMode::TwoSpeedTime),
        "two_speed_alternating" | "TwoSpeedAlternating" => {
            Some(SpeedControlMode::TwoSpeedAlternating)
        }
        "variable_speed" | "VariableSpeedIdeal" => Some(SpeedControlMode::VariableSpeedIdeal),
        "multi_speed_interpolated" | "MultiSpeedInterpolated" => {
            Some(SpeedControlMode::MultiSpeedInterpolated)
        }
        _ => None,
    }
}

fn schedule_source_from_params(
    name: &str,
    params: &Map<String, Value>,
    prefix: &str,
) -> Result<Option<ScheduleSourceConfig>, HpxmlError> {
    let source_key = format!("{prefix}_setpoint_source");
    match params.get(&source_key) {
        None | Some(Value::Null) => Ok(None),
        Some(source) => serde_json::from_value::<ScheduleSourceConfig>(source.clone())
            .map(Some)
            .map_err(|err| {
                super::xml_helpers::malformed_rebuild_param(name, &source_key, source, err)
            }),
    }
}

fn setpoint_source_value(source: ScheduleSourceConfig) -> Value {
    serde_json::to_value(source).expect("ScheduleSourceConfig serialization must succeed")
}

fn daily_profile_source(weekday: [f64; 24], weekend: [f64; 24]) -> Value {
    setpoint_source_value(ScheduleSourceConfig::DailyProfile {
        weekday,
        weekend,
        month_multipliers: [1.0; 12],
        max_value: 1.0,
    })
}

fn static_setpoint_from_source(source: &Option<ScheduleSourceConfig>) -> Option<f64> {
    match source {
        Some(ScheduleSourceConfig::Constant(v)) => Some(*v),
        Some(ScheduleSourceConfig::DailyProfile { weekday, .. }) => Some(weekday[0]),
        _ => None,
    }
}

pub(crate) fn extract_stage_values(params: &Map<String, Value>, prefix: &str) -> Option<Vec<f64>> {
    let mut out = Vec::new();
    for i in 0..32 {
        let key = format!("{prefix}_{i}");
        let Some(v) = params.get(&key).and_then(Value::as_f64) else {
            break;
        };
        out.push(v);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// The absolute per-stage capacities a builder publishes: the resolver writes
/// them directly when the rated capacity is known, and only the
/// capacity-independent ratios otherwise. Reconstructing `ratio * rated` here
/// keeps an autosized rebuild bit-for-bit identical to an up-front resolve:
/// the resolver computes the absolute value as `rated * ratio`, and IEEE
/// multiplication is commutative.
fn stage_capacities_from_params(
    params: &Map<String, Value>,
    stage_prefix: &str,
    ratio_prefix: &str,
    rated_capacity_w: Option<f64>,
) -> Option<Vec<f64>> {
    if let Some(absolute) = extract_stage_values(params, stage_prefix) {
        return Some(absolute);
    }
    let ratios = extract_stage_values(params, ratio_prefix)?;
    let rated = rated_capacity_w?;
    Some(ratios.iter().map(|ratio| ratio * rated).collect())
}

/// The curve text a builder publishes to a typed config: the resolver writes
/// each curve key as a JSON string, so an absent or non-string key is `None`
/// and the equipment layer keeps its default.
fn curve_string_from_params(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The typed curve set a builder publishes to a typed config.
///
/// The resolver writes `curves` as a JSON object. Parsing is strict: a
/// malformed object is an error naming the equipment rather than a silently
/// dropped curve set, so the post-autosize rebuild and the direct build agree
/// bit for bit and a corrupt payload fails loudly.
fn curves_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<hares_equipment::HvacCurveSetConfig>, HpxmlError> {
    let Some(value) = params.get("curves") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{name}': its 'curves' payload is invalid: {err}").into(),
            )
        })
}

/// The typed secondary-motor power-factor override a builder publishes to a
/// typed config.
///
/// The resolver writes `secondary_pf` as a JSON object. Parsing is strict: a
/// malformed object (an unknown nested key or a non-numeric value) is an error
/// naming the equipment rather than a silently dropped override, so the
/// post-autosize rebuild and the direct build agree bit for bit and a corrupt
/// payload fails loudly. Component applicability and range are enforced by the
/// owning config's `validate` at init.
fn secondary_pf_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<hares_equipment::SecondaryMotorPfConfig>, HpxmlError> {
    let Some(value) = params.get("secondary_pf") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| {
            HpxmlError::Parse(
                format!("equipment '{name}': its 'secondary_pf' payload is invalid: {err}").into(),
            )
        })
}

/// Reject negative or non-finite HPXML fan/auxiliary power inputs fail-closed,
/// preserving `0.0` (for gravity furnaces or equipment without auxiliary draw).
fn validate_non_negative_hpxml_power(
    value: f64,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> std::result::Result<(), HpxmlError> {
    if !value.is_finite() || value < 0.0 {
        return Err(HpxmlError::InvalidField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            value_received: value.to_string(),
            reason: "must be finite and non-negative".into(),
        });
    }
    Ok(())
}

/// Read the optional crankcase capacity curve without dropping a malformed
/// declaration during a typed-config rebuild.
fn crankcase_capacity_curve_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<[f64; 3]>, HpxmlError> {
    let Some(value) = params.get("crankcase_capacity_curve_coeffs") else {
        return Ok(None);
    };
    serde_json::from_value(value.clone()).map_err(|err| {
        HpxmlError::Parse(
            format!(
                "equipment '{name}': its crankcase_capacity_curve_coeffs payload is invalid: {err}"
            )
            .into(),
        )
    })
}

/// Extract fan power from params. Preference order within this function:
/// 1. `fan_power_w` (from HPXML `<extension>/<FanPowerWatts>`)
/// 2. `auxiliary_power_w` (from `ElectricAuxiliaryEnergy` divided by an
///    equipment-specific hours divisor, an average-watts approximation;
///    see the conversion site for details)
///
/// Note: `FanPowerWattsPerCFM` (highest priority overall) is handled separately,
/// because it needs airflow data to convert to watts and cannot be resolved
/// here. Furnaces convert it to the SI `fan_power_w_per_m3_s` field through
/// [`furnace_fan_power_from_params`]; the DX classes keep the `fan_power_w_per_cfm`
/// struct field their own builders read.
fn fan_power_from_params(params: &Map<String, Value>) -> Option<f64> {
    params
        .get("fan_power_w")
        .and_then(Value::as_f64)
        .or_else(|| params.get("auxiliary_power_w").and_then(Value::as_f64))
}

/// Resolve a furnace's two fan-power channels from the resolved params.
///
/// Precedence: `FanPowerWattsPerCFM` (converted to SI `W/(m^3/s)` at the
/// HPXML boundary) over `FanPowerWatts` over the `ElectricAuxiliaryEnergy`
/// average watts. Exactly one channel comes back set: a present specific SI
/// value clears the absolute `fan_power_w` so the two cannot disagree. Typed
/// config validation rejects a negative specific value, and typed config
/// serialization rejects a non-finite one. Explicit null is absent, matching
/// the optional typed fields. Any other non-numeric value is invalid and
/// cannot fall through to a lower-precedence channel.
fn furnace_fan_power_from_params(
    params: &Map<String, Value>,
    name: &str,
    system_kind: &'static str,
) -> std::result::Result<(Option<f64>, Option<f64>), HpxmlError> {
    for key in [
        "fan_power_w_per_m3_s",
        "fan_power_w_per_cfm",
        "fan_power_w",
        "auxiliary_power_w",
    ] {
        let Some(raw) = params.get(key) else {
            continue;
        };
        if raw.is_null() {
            continue;
        }
        let Some(value) = raw.as_f64() else {
            return Err(HpxmlError::InvalidField {
                path: key,
                system_kind,
                system_id: name.to_string(),
                value_received: raw.to_string(),
                reason: "fan power must be a JSON number or null; a present non-numeric \
                         value is not absent"
                    .into(),
            });
        };
        return match key {
            "fan_power_w_per_m3_s" => Ok((None, Some(value))),
            "fan_power_w_per_cfm" => Ok((None, Some(value / CFM_TO_M3_S))),
            _ => {
                validate_non_negative_hpxml_power(value, key, system_kind, name)?;
                Ok((Some(value), None))
            }
        };
    }
    Ok((None, None))
}

/// Extract `SetpointReconciliation` records from the resolved params map,
/// if any strictly inverted hours reconciled to their midpoint during parsing.
fn extract_setpoints_reconciled(
    params: &Map<String, Value>,
) -> Option<Vec<SetpointReconciliation>> {
    params
        .get("setpoints_reconciled")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// Validate the controller sidecar before a public rebuild reads it. The
/// resolver serializes this channel itself, but callers can also provide a
/// parameter map directly, so malformed metadata must not silently become the
/// legacy unspecified controller.
fn validate_rebuild_hvac_controller(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<(), HpxmlError> {
    let Some(value) = params.get("hvac_controller") else {
        return Ok(());
    };
    serde_json::from_value::<HvacControllerMetadata>(value.clone())
        .map(|_| ())
        .map_err(|err| {
            super::xml_helpers::malformed_rebuild_param(name, "hvac_controller", value, err)
        })
}

/// Extract the dwelling's parsed HVAC controller metadata from the resolved
/// params map. The resolver serializes its own `HvacControllerMetadata` into
/// this channel, so a malformed value cannot occur; a programmatic or
/// non-HPXML rebuild that never carries the key resolves to the fully
/// unspecified default.
fn extract_hvac_controller(params: &Map<String, Value>) -> HvacControllerMetadata {
    params
        .get("hvac_controller")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, Default)]
struct CurveBounds {
    x1_min: Option<f64>,
    x1_max: Option<f64>,
    x2_min: Option<f64>,
    x2_max: Option<f64>,
    ff_min: Option<f64>,
    ff_max: Option<f64>,
    plf_min: Option<f64>,
    plf_max: Option<f64>,
}

fn extract_curve_bounds(params: &Map<String, Value>) -> CurveBounds {
    CurveBounds {
        x1_min: params.get("biquadratic_x1_min").and_then(Value::as_f64),
        x1_max: params.get("biquadratic_x1_max").and_then(Value::as_f64),
        x2_min: params.get("biquadratic_x2_min").and_then(Value::as_f64),
        x2_max: params.get("biquadratic_x2_max").and_then(Value::as_f64),
        ff_min: params.get("ff_min").and_then(Value::as_f64),
        ff_max: params.get("ff_max").and_then(Value::as_f64),
        plf_min: params.get("plf_min").and_then(Value::as_f64),
        plf_max: params.get("plf_max").and_then(Value::as_f64),
    }
}

/// Build a `GasFurnaceConfig` typed config from the resolved params map.
///
/// Returns `Err(HpxmlError::MissingField)` when `heating_capacity_w` is absent
/// (caller catches this when `autosize_heating` is set and assigns `None`
/// typed_config until autosizing computes the real capacity).
/// The heating capacity the resistance and combustion builders require: a
/// missing one is `MissingField` naming the element. The resolver maps a
/// capacity `MissingField` to "typed config pending autosizing" only when
/// the spec is flagged `autosize_heating`; a builder outcome is never
/// silently a raw spec.
fn heating_capacity_w_from_params(
    params: &Map<String, Value>,
    name: &str,
    system_kind: &'static str,
) -> std::result::Result<f64, HpxmlError> {
    params
        .get("heating_capacity_w")
        .and_then(Value::as_f64)
        .ok_or_else(|| HpxmlError::MissingField {
            path: "HeatingSystem/HeatingCapacity",
            system_kind,
            system_id: name.to_string(),
            reason: "HeatingCapacity is required; provide it in HPXML or let the dwelling builder autosize it",
        })
}

/// Build a `GasFurnaceConfig` typed config from the resolved params map.
///
/// # Errors
///
/// `HpxmlError::MissingField` when `heating_capacity_w` is absent
/// (caller catches this when `autosize_heating` is set and assigns `None`
/// typed_config until autosizing computes the real capacity), when AFUE is
/// absent (efficiency must be specified explicitly and never silently
/// defaulted), or a `from_typed` failure naming the equipment and the
/// config type.
fn try_build_gas_furnace_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = heating_capacity_w_from_params(params, name, "Gas Furnace")?;
    let afue = afue_from_params(params, name, "Gas Furnace")?;
    let fuel_type = param_fuel(name, params)?;
    validate_combustion_fuel("Gas Furnace", fuel_type)?;
    let n_speeds = n_speeds_from_params(name, params)?;
    let (fan_power_w, fan_power_w_per_m3_s) =
        furnace_fan_power_from_params(params, name, "Gas Furnace")?;
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "heating_airflow_cfm", capacity_w).unwrap_or_else(
            || 350.0_f64 * CFM_TO_M3_S / W_PER_TON * airflow_defect_multiplier(params),
        );
    let fraction_load_served = params.get("fraction_load_served").and_then(Value::as_f64);
    let mut ducts = compute_duct_config(
        duct_params,
        duct_config_capacity(fraction_load_served, capacity_w),
        true,
        Some(airflow_m3_s_per_w),
    )?;
    ducts.airflow_m3_s_per_w = Some(airflow_m3_s_per_w);

    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let zone_id = zone_id_from_params(params);
    let cfg = GasFurnaceConfig {
        design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
        equipment_id: None,
        zone_id,
        afue,
        fuel_type,
        fraction_load_served,
        capacity_w,
        number_of_speeds: n_speeds,
        fan_power_w,
        fan_power_w_per_m3_s,
        ducts,
        stage_heating_capacities_w: stage_capacities_from_params(
            params,
            "heating_capacity_w_stage",
            "heating_capacity_ratio_stage",
            Some(capacity_w),
        ),
        stage_heating_eirs: extract_stage_values(params, "heating_eir_stage"),
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Gas Furnace".to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build an `ElectricFurnaceConfig` typed config.
///
/// # Errors
///
/// `HpxmlError::MissingField` naming `HeatingSystem/HeatingCapacity` when
/// the heating capacity is absent, the efficiency helpers' errors, or a
/// `from_typed` failure naming the equipment and the config type.
fn try_build_electric_furnace_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = heating_capacity_w_from_params(params, name, "Electric Furnace")?;
    let eir = resistance_eir_from_params(params, name, "Electric Furnace")?;
    let n_speeds = n_speeds_from_params(name, params)?;
    let (fan_power_w, fan_power_w_per_m3_s) =
        furnace_fan_power_from_params(params, name, "Electric Furnace")?;
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "heating_airflow_cfm", capacity_w).unwrap_or_else(
            || 350.0_f64 * CFM_TO_M3_S / W_PER_TON * airflow_defect_multiplier(params),
        );
    let fraction_load_served = params.get("fraction_load_served").and_then(Value::as_f64);
    let mut ducts = compute_duct_config(
        duct_params,
        duct_config_capacity(fraction_load_served, capacity_w),
        true,
        Some(airflow_m3_s_per_w),
    )?;
    ducts.airflow_m3_s_per_w = Some(airflow_m3_s_per_w);

    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let zone_id = zone_id_from_params(params);
    let cfg = ElectricFurnaceConfig {
        design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
        equipment_id: None,
        zone_id,
        eir,
        fraction_load_served,
        capacity_w,
        number_of_speeds: n_speeds,
        fan_power_w,
        fan_power_w_per_m3_s,
        ducts,
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        secondary_pf: secondary_pf_from_params(params, name)?,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Electric Furnace".to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build a `GasBoilerConfig` typed config.
///
/// # Errors
///
/// `HpxmlError::MissingField` when `heating_capacity_w` is absent
/// or when the boiler has a capacity but no AFUE.
fn try_build_gas_boiler_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = heating_capacity_w_from_params(params, name, "Gas Boiler")?;
    let afue = afue_from_params(params, name, "Gas Boiler")?;
    let fuel_type = param_fuel(name, params)?;
    validate_combustion_fuel("Gas Boiler", fuel_type)?;
    let n_speeds = n_speeds_from_params(name, params)?;
    let fan_power_w = fan_power_from_params(params);

    // Hydronic loop flow rate and return-temperature are configuration defaults
    // applied by the boiler equipment model when not explicitly specified.
    // These are water-loop sizing parameters derived from ASHRAE HVAC Systems
    // and Equipment, Chapter 13 "Hydronic Heating and Cooling" for residential
    // flow-rate sizing conventions, and Chapter 32 "Boilers" for return-water
    // temperature. 70.0 °C is a safe non-condensing default that avoids
    // sustained flue-gas condensation and corrosion per ASHRAE SE Ch.32.
    let flow_rate_kg_s = params
        .get("flow_rate_kg_s")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            tracing::debug!(
                equipment_id = name,
                field = "flow_rate_kg_s",
                value = 0.5_f64,
                "boiler hydronic flow rate not specified; using engineering default \
                 (ASHRAE SE Ch.13 residential sizing convention)"
            );
            0.5
        });
    let return_temp_c = params
        .get("return_temp_c")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            tracing::debug!(
                equipment_id = name,
                field = "return_temp_c",
                value = 70.0_f64,
                "boiler return water temperature not specified; using engineering default \
                 (70 °C, non-condensing return per ASHRAE SE Ch.32)"
            );
            70.0
        });

    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let zone_id = zone_id_from_params(params);
    let mut cfg = GasBoilerConfig {
        equipment_id: None,
        zone_id,
        loop_id: loop_id_from_params(params),
        afue,
        fuel_type,
        fraction_load_served: params.get("fraction_load_served").and_then(Value::as_f64),
        capacity_w,
        number_of_speeds: n_speeds,
        fan_power_w,
        flow_rate_kg_s,
        return_temp_c,
        fluid_type: hares_types::FluidType::Water,
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        // Condensing mode inferred from AFUE > 0.90 (OCHRE convention).
        // OCHRE HVAC.py GasBoiler class: `condensing = eir_max < 1 / 0.9`.
        // Condensing boilers operate at lower return water temperatures (~150 °F)
        // with a 6-coefficient efficiency curve vs 10 coefficients for non-condensing.
        condensing: afue > 0.90,
        ..Default::default()
    };
    // When condensing is inferred from AFUE, adjust return_temp_c to a
    // condensing-safe value (65 °C / 150 °F) to avoid validation failure.
    if cfg.condensing && cfg.return_temp_c >= 70.0 {
        cfg.return_temp_c = 65.0;
    }
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Gas Boiler".to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build an `ElectricBoilerConfig` typed config.
///
/// # Errors
///
/// `HpxmlError::MissingField` naming `HeatingSystem/HeatingCapacity` when
/// the heating capacity is absent, the efficiency helper's error, or a
/// `from_typed` failure naming the equipment and the config type.
fn try_build_electric_boiler_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = heating_capacity_w_from_params(params, name, "Electric Boiler")?;
    let eir = resistance_eir_from_params(params, name, "Electric Boiler")?;
    let n_speeds = n_speeds_from_params(name, params)?;
    let fan_power_w = fan_power_from_params(params);

    // Hydronic loop flow rate and return-temperature are configuration defaults
    // applied by the boiler equipment model when not explicitly specified.
    // These are water-loop sizing parameters derived from ASHRAE HVAC Systems
    // and Equipment, Chapter 13 "Hydronic Heating and Cooling" for residential
    // flow-rate sizing conventions, and Chapter 32 "Boilers" for return-water
    // temperature. 70.0 °C is a safe non-condensing default per ASHRAE SE Ch.32.
    let flow_rate_kg_s = params
        .get("flow_rate_kg_s")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            tracing::debug!(
                equipment_id = name,
                field = "flow_rate_kg_s",
                value = 0.5_f64,
                "electric boiler hydronic flow rate not specified; using engineering default \
                 (ASHRAE SE Ch.13 residential sizing convention)"
            );
            0.5
        });
    let return_temp_c = params
        .get("return_temp_c")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| {
            tracing::debug!(
                equipment_id = name,
                field = "return_temp_c",
                value = 70.0_f64,
                "electric boiler return water temperature not specified; using engineering default \
                 (70 °C, non-condensing return per ASHRAE SE Ch.32)"
            );
            70.0
        });

    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let zone_id = zone_id_from_params(params);
    let cfg = ElectricBoilerConfig {
        equipment_id: None,
        zone_id,
        loop_id: loop_id_from_params(params),
        eir,
        fraction_load_served: params.get("fraction_load_served").and_then(Value::as_f64),
        capacity_w,
        number_of_speeds: n_speeds,
        fan_power_w,
        flow_rate_kg_s,
        return_temp_c,
        fluid_type: hares_types::FluidType::Water,
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        secondary_pf: secondary_pf_from_params(params, name)?,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Electric Boiler".to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build an `ElectricBaseboardConfig` typed config.
///
/// Electric resistance heating is by definition 100% efficient at the appliance
/// (all electrical input becomes heat). This conventional value is documented in
/// ASHRAE Handbook, HVAC Systems and Equipment 2020, Ch. 33 "Furnaces".
///
/// # Errors
///
/// `HpxmlError::MissingField` naming `HeatingSystem/HeatingCapacity` when
/// the heating capacity is absent, the efficiency helper's error, or a
/// `from_typed` failure naming the equipment and the config type.
fn try_build_electric_baseboard_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = heating_capacity_w_from_params(params, name, "Electric Baseboard")?;
    let zone_id = zone_id_from_params(params);
    let eir = resistance_eir_from_params(params, name, "Electric Baseboard")?;

    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let cfg = ElectricBaseboardConfig {
        equipment_id: None,
        zone_id,
        capacity_w,
        eir,
        fraction_load_served: params.get("fraction_load_served").and_then(Value::as_f64),
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Electric Baseboard".to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build an `IdealHvacConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_ideal_hvac_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let heating_capacity_w = params.get("heating_capacity_w").and_then(Value::as_f64);
    let cooling_capacity_w = params.get("cooling_capacity_w").and_then(Value::as_f64);
    let heating_eir = params
        .get("heating_efficiency")
        .and_then(Value::as_f64)
        .map(|v| 1.0 / v.max(1e-6));
    let cooling_eir = seer_from_params(params).map(|seer| BTU_PER_HR_PER_W / seer.max(1e-6));
    let rated_eir = heating_eir.or(cooling_eir);
    let fraction = params.get("fraction_load_served").and_then(Value::as_f64);
    let heating_fraction = params
        .get("fraction_heating_load_served")
        .and_then(Value::as_f64)
        .or(fraction);
    let cooling_fraction = params
        .get("fraction_cooling_load_served")
        .and_then(Value::as_f64)
        .or(fraction);
    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);

    let zone_id = zone_id_from_params(params);
    let cfg = IdealHvacConfig {
        equipment_id: None,
        zone_id,
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        deadband_c: params.get("deadband_c").and_then(Value::as_f64),
        n_speeds: Some(n_speeds_from_params(name, params)?),
        ideal_capacity_mode: None,
        heating_capacity_w,
        cooling_capacity_w,
        shr: params.get("shr").and_then(Value::as_f64),
        // The HPXML heating system's FractionHeatLoadServed is one
        // quantity carried on both channels. A programmatic autosize input
        // can name the axes separately; preserve those declarations so the
        // equipment boundary can reject a differing pair rather than having
        // the generic channel silently erase it.
        fraction_heating_load_served: heating_fraction,
        fraction_cooling_load_served: cooling_fraction,
        rated_fan_power_w: None,
        rated_eir,
        capacity_min_w: None,
        fuel_type: None,
        capacity_biquadratic_coeffs: None,
        eir_biquadratic_coeffs: None,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Ideal HVAC".to_string(), cfg)
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{name}': its 'Ideal HVAC' typed config failed to build: {err}"
                    )
                    .into(),
                )
            })?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build a `CentralAirConditionerConfig` typed config.
///
/// # Errors
///
/// `HpxmlError::MissingField` when the efficiency or the cooling capacity
/// is absent, the duct config's error, or a `from_typed` failure naming
/// the equipment and the config type.
fn try_build_central_ac_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    // A measured scalar EIR wins. Otherwise SEER then EER supply the
    // analytical rating conversion; COP uses its reciprocal, and CSPF has
    // already landed as EER.
    let measured_eir = params.get("eir").and_then(Value::as_f64);
    let stated_efficiency = seer_from_params(params).or_else(|| eer_from_params(params));
    let eir = match (measured_eir, stated_efficiency) {
        (Some(eir), _) => eir,
        (None, Some(efficiency)) => BTU_PER_HR_PER_W / efficiency.max(1e-6),
        (None, None) => {
            if let Some(cop) = cooling_cop_from_params(params) {
                1.0 / cop.max(1e-6)
            } else {
                return Err(HpxmlError::MissingField {
                    path: "CoolingSystem/AnnualCoolingEfficiency",
                    system_kind: "Central AC",
                    system_id: params
                        .get("equipment_id")
                        .and_then(Value::as_u64)
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "unknown".to_string()),
                    reason: "no EIR, SEER, EER, COP, or CSPF rating on the cooling system; \
                             provide a measured EIR or an AnnualCoolingEfficiency",
                });
            }
        }
    };
    let Some(capacity_w) = params.get("cooling_capacity_w").and_then(Value::as_f64) else {
        return Err(HpxmlError::MissingField {
            path: "CoolingSystem/CoolingCapacity",
            system_kind: "Central AC",
            system_id: params
                .get("equipment_id")
                .and_then(Value::as_u64)
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            reason: "no cooling capacity on the cooling system and autosizing did not \
                     supply one; a central AC without a determinable capacity is rejected",
        });
    };
    let n_speeds = n_speeds_from_params(name, params)?;
    let fan_power_w = fan_power_from_params(params);
    let shr = params.get("shr").and_then(Value::as_f64);
    let system_type = params
        .get("system_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let startup_cd = params.get("startup_cd").and_then(Value::as_f64);
    let fraction_load_served = params.get("fraction_load_served").and_then(Value::as_f64);
    let curve_bounds = extract_curve_bounds(params);
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "cooling_airflow_cfm", capacity_w).unwrap_or_else(
            || 400.0_f64 * CFM_TO_M3_S / W_PER_TON * airflow_defect_multiplier(params),
        );
    let duct = compute_duct_config(
        duct_params,
        duct_config_capacity(fraction_load_served, capacity_w),
        false,
        Some(airflow_m3_s_per_w),
    )?;
    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);

    let zone_id = zone_id_from_params(params);
    let cfg = CentralAirConditionerConfig {
        design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
        plf_cd: params.get("plf_cd").and_then(Value::as_f64),
        speed_control_mode: speed_control_mode_from_params(params, false),
        equipment_id: None,
        zone_id,
        capacity_w,
        eir,
        shr,
        number_of_speeds: n_speeds,
        stage_capacities_w: stage_capacities_from_params(
            params,
            "cooling_capacity_w_stage",
            "cooling_capacity_ratio_stage",
            params.get("cooling_capacity_w").and_then(Value::as_f64),
        ),
        stage_eirs: extract_stage_values(params, "cooling_eir_stage"),
        stage_shrs: extract_stage_values(params, "shr"),
        fan_power_w,
        fan_power_w_per_cfm: params.get("fan_power_w_per_cfm").and_then(Value::as_f64),
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        hysteresis_c: None,
        airflow_m3_s_per_w: Some(airflow_m3_s_per_w),
        fraction_load_served,
        // Crankcase heater watts stay in W. HPXML resolution stamps its
        // 12.78 C threshold; programmatic resolution preserves the direct
        // 12.8 C default. Room ACs default to no crankcase heater.
        crankcase_heater_w: Some(
            params
                .get("crankcase_heater_w")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_CRANKCASE_HEATER_W),
        ),
        crankcase_heater_threshold_c: Some(
            params
                .get("crankcase_heater_threshold_c")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_CRANKCASE_HEATER_THRESHOLD_C),
        ),
        crankcase_capacity_curve_coeffs: crankcase_capacity_curve_from_params(params, name)?,
        duct,
        system_type,
        startup_cd,
        biquadratic_x1_min: curve_bounds.x1_min,
        biquadratic_x1_max: curve_bounds.x1_max,
        biquadratic_x2_min: curve_bounds.x2_min,
        biquadratic_x2_max: curve_bounds.x2_max,
        ff_min: curve_bounds.ff_min,
        ff_max: curve_bounds.ff_max,
        plf_min: curve_bounds.plf_min,
        plf_max: curve_bounds.plf_max,
        capacity_biquadratic_coeffs: curve_string_from_params(
            params,
            "capacity_biquadratic_coeffs",
        ),
        eir_biquadratic_coeffs: curve_string_from_params(params, "eir_biquadratic_coeffs"),
        eir_plr_coefficients: curve_string_from_params(params, "eir_plr_coefficients"),
        cap_ff_coeffs: curve_string_from_params(params, "cap_ff_coeffs"),
        eir_ff_coeffs: curve_string_from_params(params, "eir_ff_coeffs"),
        charge_defect_ratio: params.get("charge_defect_ratio").and_then(Value::as_f64),
        min_oat_compressor_cooling_c: None,
        economizer: None,
        curves: curves_from_params(params, name)?,
        secondary_pf: secondary_pf_from_params(params, name)?,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Air Conditioner".to_string(), cfg)
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{name}': its 'Air Conditioner' typed config failed to build: {err}"
                    )
                    .into(),
                )
            })?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// The cooling capacity the cooling builders require: a missing one is
/// `MissingField` naming the element. The resolver maps a capacity
/// `MissingField` to "typed config pending autosizing" only when the spec
/// is flagged `autosize_cooling`.
fn cooling_capacity_w_from_params(
    params: &Map<String, Value>,
    name: &str,
    system_kind: &'static str,
) -> std::result::Result<f64, HpxmlError> {
    params
        .get("cooling_capacity_w")
        .and_then(Value::as_f64)
        .ok_or_else(|| HpxmlError::MissingField {
            path: "CoolingSystem/CoolingCapacity",
            system_kind,
            system_id: name.to_string(),
            reason: "CoolingCapacity is required; provide it in HPXML or let the dwelling builder autosize it",
        })
}

/// Build a `RoomAcConfig` typed config.
///
/// # Errors
///
/// `HpxmlError::MissingField` naming `CoolingSystem/CoolingCapacity` when
/// the cooling capacity is absent or `CoolingSystem/AnnualCoolingEfficiency`
/// (EER, CEER, COP, kW/ton, or CSPF) when the efficiency is absent, or a
/// `from_typed` failure naming the equipment and the config type.
fn try_build_room_ac_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let capacity_w = cooling_capacity_w_from_params(params, name, "Room AC")?;
    // Room ACs are rated with EER, CEER, COP, kW/ton, or CSPF, not SEER.
    // SEER cannot be substituted because the test conditions and cycling
    // correction factors differ.
    let measured_eir = params.get("eir").and_then(Value::as_f64);
    let eer = eer_from_params(params);
    let eir = match (measured_eir, eer) {
        (Some(eir), _) => eir,
        (None, Some(eer)) => BTU_PER_HR_PER_W / eer.max(1e-6),
        (None, None) => {
            if let Some(cop) = cooling_cop_from_params(params) {
                1.0 / cop.max(1e-6)
            } else {
                return Err(HpxmlError::MissingField {
                    path: "CoolingSystem/AnnualCoolingEfficiency",
                    system_kind: "Room AC",
                    system_id: name.to_string(),
                    reason: "Room ACs accept a measured EIR or an EER, CEER, COP, kW/ton, \
                             or CSPF rating, not SEER; provide EIR or AnnualCoolingEfficiency",
                });
            }
        }
    };

    let curve_bounds = extract_curve_bounds(params);
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "cooling_airflow_cfm", capacity_w).unwrap_or_else(
            || 320.0_f64 * CFM_TO_M3_S / W_PER_TON * airflow_defect_multiplier(params),
        );
    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);
    let zone_id = zone_id_from_params(params);
    let cfg = RoomAcConfig {
        design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
        fan_power_w_per_m3_s: None,
        plf_cd: params.get("plf_cd").and_then(Value::as_f64),
        equipment_id: None,
        zone_id,
        capacity_w,
        eir,
        setpoint: HvacSetpointConfig {
            heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
            heating_setpoint_source,
            cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
            cooling_setpoint_source,
            ..HvacSetpointConfig::default()
        },
        hysteresis_c: None,
        airflow_m3_s_per_w: Some(airflow_m3_s_per_w),
        fraction_load_served: params.get("fraction_load_served").and_then(Value::as_f64),
        biquadratic_x1_min: curve_bounds.x1_min,
        biquadratic_x1_max: curve_bounds.x1_max,
        biquadratic_x2_min: curve_bounds.x2_min,
        biquadratic_x2_max: curve_bounds.x2_max,
        ff_min: curve_bounds.ff_min,
        ff_max: curve_bounds.ff_max,
        plf_min: curve_bounds.plf_min,
        plf_max: curve_bounds.plf_max,
        shr: params.get("shr").and_then(Value::as_f64),
        startup_cd: None,
        crankcase_heater_w: params
            .get("crankcase_heater_w")
            .and_then(Value::as_f64)
            .or(Some(0.0)),
        crankcase_heater_threshold_c: params
            .get("crankcase_heater_threshold_c")
            .and_then(Value::as_f64),
        crankcase_capacity_curve_coeffs: crankcase_capacity_curve_from_params(params, name)?,
        min_oat_compressor_cooling_c: None,
        curves: curves_from_params(params, name)?,
        secondary_pf: secondary_pf_from_params(params, name)?,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Room AC".to_string(), cfg)
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{name}': its 'Room AC' typed config failed to build: {err}"
                    )
                    .into(),
                )
            })?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Decode an optional typed rebuild parameter, mapping absent or JSON `null`
/// to `None` and failing closed on wrong types.
fn optional_rebuild_param<T: serde::de::DeserializeOwned>(
    name: &str,
    params: &Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<T>, HpxmlError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value::<T>(value.clone())
            .map(Some)
            .map_err(|err| super::xml_helpers::malformed_rebuild_param(name, key, value, err)),
    }
}

/// Build a `DehumidifierConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_dehumidifier_config(
    name: &str,
    params: &Map<String, Value>,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let setpoints = extract_setpoints_reconciled(params);
    let equipment_id = optional_rebuild_param::<u32>(name, params, "equipment_id")?;
    let zone_id = zone_id_from_params(params);
    // The rebuild path reads the product class from the raw parameters; an
    // unrecognized value is an input defect rather than a silent `None`.
    let dehumidifier_type = match params.get("dehumidifier_type") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            serde_json::from_value::<DehumidifierType>(value.clone()).map_err(|_| {
                HpxmlError::InvalidField {
                    path: "Dehumidifier/Type",
                    system_kind: "Dehumidifier",
                    system_id: name.to_string(),
                    value_received: value.to_string(),
                    reason: "must be `portable` or `whole-home`".into(),
                }
            })?,
        ),
    };
    // Preserve all three operating-limit states through the rebuild. Decoding
    // the inner option maps an omitted key to `None`, explicit null to
    // `Some(None)`, and a number to `Some(Some(limit_c))`.
    let operating_limit = |key: &'static str| {
        params
            .get(key)
            .map(|value| {
                serde_json::from_value::<Option<f64>>(value.clone()).map_err(|err| {
                    super::xml_helpers::malformed_rebuild_param(name, key, value, err)
                })
            })
            .transpose()
    };
    let min_operating_temp_c = operating_limit("min_operating_temp_c")?;
    let max_operating_temp_c = operating_limit("max_operating_temp_c")?;
    let cfg = DehumidifierConfig {
        equipment_id,
        zone_id,
        capacity_liters_per_day: optional_rebuild_param::<f64>(
            name,
            params,
            "capacity_liters_per_day",
        )?,
        energy_factor: optional_rebuild_param::<f64>(name, params, "energy_factor")?,
        integrated_energy_factor: optional_rebuild_param::<f64>(
            name,
            params,
            "integrated_energy_factor",
        )?,
        dehumidifier_type,
        fraction_served: optional_rebuild_param::<f64>(name, params, "fraction_served")?,
        target_rh: optional_rebuild_param::<f64>(name, params, "target_rh")?,
        part_load_curve_coeffs: optional_rebuild_param::<[f64; 4]>(
            name,
            params,
            "part_load_curve_coeffs",
        )?,
        plf_min: optional_rebuild_param::<f64>(name, params, "plf_min")?,
        off_cycle_parasitic_load_w: optional_rebuild_param::<f64>(
            name,
            params,
            "off_cycle_parasitic_load_w",
        )?,
        min_operating_temp_c,
        max_operating_temp_c,
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), "Dehumidifier".to_string(), cfg)
            .map_err(|err| {
                HpxmlError::Parse(
                    format!(
                        "equipment '{name}': its 'Dehumidifier' typed config failed to build: {err}"
                    )
                    .into(),
                )
            })?
            .with_setpoints_reconciled(setpoints),
    )
}

/// Resolve a heat pump's heating `EIR` from its combined params, shared by
/// the heater and paired cooler builders so both typed configs carry one
/// heating efficiency.
///
/// Precedence: an explicit scalar `heating_eir` wins unchanged; otherwise a
/// stated `HSPF` converts to the AHRI 210/240 47 F gross rated `EIR` for
/// air-source units (`ASHP`/`MSHP`) and keeps the legacy `BTU_PER_HR_PER_W /
/// HSPF` for ground/water-source units; otherwise a direct `COP` rating
/// inverts.
///
/// # Errors
///
/// A present-but-invalid `HSPF` (non-finite or `<= 0.0`) is rejected with
/// [`HpxmlError::InvalidField`] rather than silently replaced, so the 47 F
/// regression never fabricates a rated point from an out-of-domain rating.
fn resolve_heat_pump_heating_eir(
    name: &str,
    params: &Map<String, Value>,
) -> Result<Option<f64>, HpxmlError> {
    if let Some(eir) = params.get("heating_eir").and_then(Value::as_f64) {
        return Ok(Some(eir));
    }
    if let Some(hspf) = hspf_from_params(params) {
        let eir = if matches!(
            name,
            "ASHP Heater" | "MSHP Heater" | "ASHP Cooler" | "MSHP Cooler"
        ) {
            ashp_single_speed_hspf_to_eir_47(hspf)
        } else if hspf.is_finite() && hspf > 0.0 {
            Some(BTU_PER_HR_PER_W / hspf)
        } else {
            None
        };
        return eir.map(Some).ok_or_else(|| HpxmlError::InvalidField {
            path: "HeatPump/AnnualHeatingEfficiency",
            system_kind: "heat pump",
            system_id: name.to_string(),
            value_received: format!("{hspf} HSPF"),
            reason: "HSPF must be finite and greater than 0".into(),
        });
    }
    Ok(heating_cop_from_params(params).map(|cop| 1.0 / cop.max(1e-6)))
}

/// Read the optional reverse-cycle defrost EIR curve coefficients fail-closed:
/// a present value must be an array of exactly six finite numbers.
fn defrost_eir_coeffs_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<[f64; 6]>, HpxmlError> {
    let Some(raw) = params.get("defrost_eir_coeffs") else {
        return Ok(None);
    };
    let invalid = |value_received: String, reason: String| HpxmlError::InvalidField {
        path: "defrost_eir_coeffs",
        system_kind: "heat pump",
        system_id: name.to_string(),
        value_received,
        reason: reason.into(),
    };
    let Value::Array(items) = raw else {
        return Err(invalid(
            raw.to_string(),
            "defrost_eir_coeffs must be an array of exactly 6 finite numbers".to_string(),
        ));
    };
    if items.len() != 6 {
        return Err(invalid(
            raw.to_string(),
            format!(
                "defrost_eir_coeffs must contain exactly 6 coefficients, got {}",
                items.len()
            ),
        ));
    }
    let mut coeffs = [0.0; 6];
    for (index, item) in items.iter().enumerate() {
        let Some(value) = item.as_f64() else {
            return Err(invalid(
                raw.to_string(),
                format!("defrost_eir_coeffs[{index}] must be a finite number"),
            ));
        };
        if !value.is_finite() {
            return Err(invalid(
                raw.to_string(),
                format!("defrost_eir_coeffs[{index}] must be finite, got {value}"),
            ));
        }
        coeffs[index] = value;
    }
    Ok(Some(coeffs))
}

/// Read the optional discrete-defrost toggle fail-closed: a present value must
/// be a boolean.
fn defrost_discrete_cycle_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> std::result::Result<Option<bool>, HpxmlError> {
    let Some(raw) = params.get("defrost_discrete_cycle") else {
        return Ok(None);
    };
    raw.as_bool()
        .map(Some)
        .ok_or_else(|| HpxmlError::InvalidField {
            path: "defrost_discrete_cycle",
            system_kind: "heat pump",
            system_id: name.to_string(),
            value_received: raw.to_string(),
            reason: "defrost_discrete_cycle must be a boolean".into(),
        })
}

/// Build a `HeatPumpHeaterConfig` typed config from combined heat-pump params.
fn try_build_heat_pump_heater_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
    is_mini_split: bool,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let heating_capacity_w = params.get("heating_capacity_w").and_then(Value::as_f64);
    let cooling_capacity_w = params.get("cooling_capacity_w").and_then(Value::as_f64);
    let n_speeds = n_speeds_from_params(name, params)?;
    let heating_eir = resolve_heat_pump_heating_eir(name, params)?;
    let cooling_eir = seer_from_params(params).map(|seer| BTU_PER_HR_PER_W / seer.max(1e-6));
    let shr = params.get("shr").and_then(Value::as_f64);
    let fan_power_w = fan_power_from_params(params);
    let backup_capacity_w = params.get("backup_capacity_w").and_then(Value::as_f64);
    let backup_eir = params.get("backup_eir").and_then(Value::as_f64);
    let backup_fuel = params
        .get("backup_fuel")
        .and_then(Value::as_str)
        .map(|s| super::xml_helpers::parse_fuel(Some(s)))
        .transpose()?;
    let fraction_heating_load_served = params
        .get("fraction_heating_load_served")
        .and_then(Value::as_f64);
    let fraction_cooling_load_served = params
        .get("fraction_cooling_load_served")
        .and_then(Value::as_f64);
    let curve_bounds = extract_curve_bounds(params);
    let ref_cap_w = heating_capacity_w.or(cooling_capacity_w).unwrap_or(0.0);
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "heating_airflow_cfm", ref_cap_w).unwrap_or_else(
            || {
                (if is_mini_split {
                    312.0_f64 * CFM_TO_M3_S / W_PER_TON
                } else {
                    400.0_f64 * CFM_TO_M3_S / W_PER_TON
                }) * airflow_defect_multiplier(params)
            },
        );
    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);

    let ref_cap = heating_capacity_w.or(cooling_capacity_w).unwrap_or(0.0);
    let duct = if is_mini_split {
        DuctConfig::default()
    } else {
        compute_duct_config(
            duct_params,
            duct_config_capacity(
                effective_axis_load_fraction(params, "fraction_heating_load_served"),
                ref_cap,
            ),
            true,
            Some(airflow_m3_s_per_w),
        )?
    };

    let ochre_class = if is_mini_split {
        "MSHP Heater"
    } else {
        "ASHP Heater"
    };

    let zone_id = zone_id_from_params(params);
    let cfg = HeatPumpHeaterConfig {
        reject_unknown_keys: hares_equipment::RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
            plf_cd: params.get("plf_cd").and_then(Value::as_f64),
            speed_control_mode: speed_control_mode_from_params(params, true),
            compressor_pair_id: params
                .get("compressor_pair_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            equipment_id: None,
            zone_id,
            heating_capacity_w,
            heating_eir,
            stage_heating_capacities_w: stage_capacities_from_params(
                params,
                "heating_capacity_w_stage",
                "heating_capacity_ratio_stage",
                heating_capacity_w,
            ),
            stage_heating_eirs: extract_stage_values(params, "heating_eir_stage"),
            backup_fuel,
            backup_capacity_w,
            backup_eir,
            fraction_heating_load_served,
            cooling_capacity_w,
            cooling_eir,
            stage_cooling_capacities_w: extract_stage_values(params, "cooling_capacity_w_stage"),
            stage_cooling_eirs: extract_stage_values(params, "cooling_eir_stage"),
            fraction_cooling_load_served,
            number_of_speeds: n_speeds,
            is_mini_split,
            shr,
            fan_power_w,
            fan_power_w_per_cfm: params.get("fan_power_w_per_cfm").and_then(Value::as_f64),
            airflow_m3_s_per_w: Some(airflow_m3_s_per_w),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
                heating_setpoint_source,
                cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
                cooling_setpoint_source,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: None,
            duct,
            biquadratic_x1_min: curve_bounds.x1_min,
            biquadratic_x1_max: curve_bounds.x1_max,
            biquadratic_x2_min: curve_bounds.x2_min,
            biquadratic_x2_max: curve_bounds.x2_max,
            ff_min: curve_bounds.ff_min,
            ff_max: curve_bounds.ff_max,
            plf_min: curve_bounds.plf_min,
            plf_max: curve_bounds.plf_max,
            capacity_biquadratic_coeffs: curve_string_from_params(
                params,
                "capacity_biquadratic_coeffs",
            ),
            eir_biquadratic_coeffs: curve_string_from_params(params, "eir_biquadratic_coeffs"),
            eir_plr_coefficients: curve_string_from_params(params, "eir_plr_coefficients"),
            cap_ff_coeffs: curve_string_from_params(params, "cap_ff_coeffs"),
            eir_ff_coeffs: curve_string_from_params(params, "eir_ff_coeffs"),
            min_compressor_fraction: params
                .get("min_compressor_fraction")
                .and_then(Value::as_f64),
            eir_part_load_benefit: params.get("eir_part_load_benefit").and_then(Value::as_f64),
            er_stages: params
                .get("er_stages")
                .and_then(Value::as_u64)
                .map(|v| v as u8)
                .unwrap_or(1),
            charge_defect_ratio: params.get("charge_defect_ratio").and_then(Value::as_f64),
            pump_loop_depth_m: params.get("pump_loop_depth_m").and_then(Value::as_f64),
            pump_pipe_diameter_m: params.get("pump_pipe_diameter_m").and_then(Value::as_f64),
            pump_flow_rate_m3_per_s: params
                .get("pump_flow_rate_m3_per_s")
                .and_then(Value::as_f64),
            pump_efficiency: params.get("pump_efficiency").and_then(Value::as_f64),
            pump_motor_efficiency: params.get("pump_motor_efficiency").and_then(Value::as_f64),
            pump_system_head_loss_m: params
                .get("pump_system_head_loss_m")
                .and_then(Value::as_f64),
            enter_water_temp_c: params.get("enter_water_temp_c").and_then(Value::as_f64),
            borehole_depth_m: params.get("borehole_depth_m").and_then(Value::as_f64),
            borehole_radius_m: params.get("borehole_radius_m").and_then(Value::as_f64),
            borehole_shank_spacing_m: params
                .get("borehole_shank_spacing_m")
                .and_then(Value::as_f64),
            number_of_boreholes: params
                .get("number_of_boreholes")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            borehole_soil_conductivity_w_per_m_k: params
                .get("borehole_soil_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            borehole_soil_diffusivity_m2_per_day: params
                .get("borehole_soil_diffusivity_m2_per_day")
                .and_then(Value::as_f64),
            borehole_grout_conductivity_w_per_m_k: params
                .get("borehole_grout_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            borehole_pipe_outer_radius_m: params
                .get("borehole_pipe_outer_radius_m")
                .and_then(Value::as_f64),
            borehole_pipe_inner_radius_m: params
                .get("borehole_pipe_inner_radius_m")
                .and_then(Value::as_f64),
            borehole_pipe_conductivity_w_per_m_k: params
                .get("borehole_pipe_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            curves: curves_from_params(params, name)?,
            secondary_pf: secondary_pf_from_params(params, name)?,
        },
        hp_lockout_temp_c: params.get("hp_lockout_temp_c").and_then(Value::as_f64),
        er_lockout_temp_c: params.get("er_lockout_temp_c").and_then(Value::as_f64),
        max_oat_supplemental_c: params.get("max_oat_supplemental_c").and_then(Value::as_f64),
        er_setpoint_offset_c: params.get("er_setpoint_offset_c").and_then(Value::as_f64),
        er_hard_lockout_time_s: params.get("er_hard_lockout_time_s").and_then(Value::as_f64),
        er_soft_lockout_time_s: params.get("er_soft_lockout_time_s").and_then(Value::as_f64),
        heating_shr: None,
        capacity_ratio_at_17f: params.get("capacity_ratio_at_17f").and_then(Value::as_f64),
        heating_capacity_retention_fraction: params
            .get("heating_capacity_retention_fraction")
            .and_then(Value::as_f64),
        heating_capacity_retention_temp_c: params
            .get("heating_capacity_retention_temp_c")
            .and_then(Value::as_f64),
        crankcase_heater_w: params.get("crankcase_heater_w").and_then(Value::as_f64),
        crankcase_heater_threshold_c: params
            .get("crankcase_heater_threshold_c")
            .and_then(Value::as_f64),
        crankcase_capacity_curve_coeffs: crankcase_capacity_curve_from_params(params, name)?,
        defrost: {
            let mut d = DefrostConfig::default();
            if let Some(s) = params.get("defrost_control").and_then(Value::as_str)
                && let Ok(c) =
                    serde_json::from_value::<DefrostControl>(Value::String(s.to_string()))
            {
                d.control = c;
            }
            if let Some(s) = params.get("defrost_strategy").and_then(Value::as_str)
                && let Ok(st) =
                    serde_json::from_value::<DefrostStrategy>(Value::String(s.to_string()))
            {
                d.strategy = st;
            }
            if let Some(v) = params.get("defrost_time_fraction").and_then(Value::as_f64) {
                d.defrost_time_fraction = v;
            }
            if let Some(v) = params.get("defrost_max_oat_c").and_then(Value::as_f64) {
                d.max_oat_defrost_c = v;
            }
            if let Some(v) = params
                .get("defrost_capacity_reduction_factor")
                .and_then(Value::as_f64)
            {
                d.capacity_reduction_factor = v;
            }
            if let Some(v) = params.get("defrost_power_w").and_then(Value::as_f64) {
                d.defrost_power_w = v;
            }
            if let Some(v) = params
                .get("resistive_defrost_capacity_w")
                .and_then(Value::as_f64)
            {
                d.resistive_defrost_capacity_w = v;
            }
            if let Some(raw) = params.get("resistive_defrost_zone_fraction") {
                let v = raw.as_f64().ok_or_else(|| HpxmlError::InvalidField {
                    path: "resistive_defrost_zone_fraction",
                    system_kind: "heat pump",
                    system_id: name.to_string(),
                    value_received: raw.to_string(),
                    reason: "resistive_defrost_zone_fraction must be a finite number in [0.0, 1.0]"
                        .into(),
                })?;
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    return Err(HpxmlError::InvalidField {
                        path: "resistive_defrost_zone_fraction",
                        system_kind: "heat pump",
                        system_id: name.to_string(),
                        value_received: format!("{v}"),
                        reason: "resistive_defrost_zone_fraction must be finite and in [0.0, 1.0]"
                            .into(),
                    });
                }
                d.resistive_defrost_zone_fraction = v;
            }
            if let Some(coeffs) = defrost_eir_coeffs_from_params(params, name)? {
                d.defrost_eir_coeffs = Some(coeffs);
            }
            if let Some(discrete_cycle) = defrost_discrete_cycle_from_params(params, name)? {
                d.defrost_discrete_cycle = discrete_cycle;
            }
            d
        },
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), ochre_class.to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// Build a `HeatPumpCoolerConfig` typed config from combined heat-pump params.
fn try_build_heat_pump_cooler_config(
    name: &str,
    params: &Map<String, Value>,
    duct_params: &DuctDseParams,
    is_mini_split: bool,
) -> std::result::Result<EquipmentConfig, HpxmlError> {
    let heating_capacity_w = params.get("heating_capacity_w").and_then(Value::as_f64);
    let cooling_capacity_w = params.get("cooling_capacity_w").and_then(Value::as_f64);
    let n_speeds = n_speeds_from_params(name, params)?;
    let heating_eir = resolve_heat_pump_heating_eir(name, params)?;
    let stage_cooling_eirs = extract_stage_values(params, "cooling_eir_stage");
    let cooling_eir = params
        .get("cooling_eir")
        .and_then(Value::as_f64)
        .or_else(|| {
            seer_from_params(params)
                .or_else(|| {
                    // Multi-speed EER systems retain their stage-EIR representation.
                    // Without stage EIRs, EER and kW/ton-derived ratings need the
                    // same direct conversion that SEER receives.
                    if stage_cooling_eirs.is_none() {
                        eer_from_params(params)
                    } else {
                        None
                    }
                })
                .map(|efficiency| BTU_PER_HR_PER_W / efficiency.max(1e-6))
        })
        .or_else(|| {
            // A COP-rated cooler uses the reciprocal directly rather than the
            // SEER/EER conversion. Stage EIRs remain authoritative when present.
            if stage_cooling_eirs.is_none() {
                cooling_cop_from_params(params).map(|cop| 1.0 / cop.max(1e-6))
            } else {
                None
            }
        });
    let shr = params.get("shr").and_then(Value::as_f64);
    let fan_power_w = fan_power_from_params(params);
    let backup_capacity_w = params.get("backup_capacity_w").and_then(Value::as_f64);
    let backup_eir = params.get("backup_eir").and_then(Value::as_f64);
    let backup_fuel = params
        .get("backup_fuel")
        .and_then(Value::as_str)
        .map(|s| super::xml_helpers::parse_fuel(Some(s)))
        .transpose()?;
    let fraction_heating_load_served = params
        .get("fraction_heating_load_served")
        .and_then(Value::as_f64);
    // A `<CoolingSystem><CoolingSystemType>mini-split</CoolingSystemType>`
    // writes the generic `fraction_load_served` key, while a `<HeatPump>`
    // writes `fraction_cooling_load_served`; read both so a cooling-only
    // mini-split keeps its fraction. The typed heating field does not inherit
    // the generic key here, so a cooling-only mini-split keeps
    // `fraction_heating_load_served` absent.
    let fraction_cooling_load_served = params
        .get("fraction_cooling_load_served")
        .or_else(|| params.get("fraction_load_served"))
        .and_then(Value::as_f64);
    let curve_bounds = extract_curve_bounds(params);
    let ref_cap_w = cooling_capacity_w.or(heating_capacity_w).unwrap_or(0.0);
    let airflow_m3_s_per_w =
        airflow_m3_s_per_w_from_params(params, "cooling_airflow_cfm", ref_cap_w).unwrap_or_else(
            || {
                (if is_mini_split {
                    312.0_f64 * CFM_TO_M3_S / W_PER_TON
                } else {
                    400.0_f64 * CFM_TO_M3_S / W_PER_TON
                }) * airflow_defect_multiplier(params)
            },
        );
    let heating_setpoint_source = schedule_source_from_params(name, params, "heating")?;
    let cooling_setpoint_source = schedule_source_from_params(name, params, "cooling")?;
    let setpoints = extract_setpoints_reconciled(params);

    let ref_cap = cooling_capacity_w.or(heating_capacity_w).unwrap_or(0.0);
    let duct = if is_mini_split {
        DuctConfig::default()
    } else {
        compute_duct_config(
            duct_params,
            duct_config_capacity(
                effective_axis_load_fraction(params, "fraction_cooling_load_served"),
                ref_cap,
            ),
            false,
            Some(airflow_m3_s_per_w),
        )?
    };

    let ochre_class = if is_mini_split {
        "MSHP Cooler"
    } else {
        "ASHP Cooler"
    };

    let zone_id = zone_id_from_params(params);
    let cfg = HeatPumpCoolerConfig {
        reject_unknown_keys: hares_equipment::RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            design_airflow_m3_s: params.get("design_airflow_m3_s").and_then(Value::as_f64),
            plf_cd: params.get("plf_cd").and_then(Value::as_f64),
            speed_control_mode: speed_control_mode_from_params(params, false),
            compressor_pair_id: params
                .get("compressor_pair_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            equipment_id: None,
            zone_id,
            heating_capacity_w,
            heating_eir,
            stage_heating_capacities_w: extract_stage_values(params, "heating_capacity_w_stage"),
            stage_heating_eirs: extract_stage_values(params, "heating_eir_stage"),
            backup_fuel,
            backup_capacity_w,
            backup_eir,
            fraction_heating_load_served,
            cooling_capacity_w,
            cooling_eir,
            stage_cooling_capacities_w: stage_capacities_from_params(
                params,
                "cooling_capacity_w_stage",
                "cooling_capacity_ratio_stage",
                cooling_capacity_w,
            ),
            stage_cooling_eirs,
            fraction_cooling_load_served,
            number_of_speeds: n_speeds,
            is_mini_split,
            shr,
            fan_power_w,
            fan_power_w_per_cfm: params.get("fan_power_w_per_cfm").and_then(Value::as_f64),
            airflow_m3_s_per_w: Some(airflow_m3_s_per_w),
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: static_setpoint_from_source(&heating_setpoint_source),
                heating_setpoint_source,
                cooling_setpoint_c: static_setpoint_from_source(&cooling_setpoint_source),
                cooling_setpoint_source,
                ..HvacSetpointConfig::default()
            },
            hysteresis_c: None,
            duct,
            biquadratic_x1_min: curve_bounds.x1_min,
            biquadratic_x1_max: curve_bounds.x1_max,
            biquadratic_x2_min: curve_bounds.x2_min,
            biquadratic_x2_max: curve_bounds.x2_max,
            ff_min: curve_bounds.ff_min,
            ff_max: curve_bounds.ff_max,
            plf_min: curve_bounds.plf_min,
            plf_max: curve_bounds.plf_max,
            capacity_biquadratic_coeffs: curve_string_from_params(
                params,
                "capacity_biquadratic_coeffs",
            ),
            eir_biquadratic_coeffs: curve_string_from_params(params, "eir_biquadratic_coeffs"),
            eir_plr_coefficients: curve_string_from_params(params, "eir_plr_coefficients"),
            cap_ff_coeffs: curve_string_from_params(params, "cap_ff_coeffs"),
            eir_ff_coeffs: curve_string_from_params(params, "eir_ff_coeffs"),
            min_compressor_fraction: params
                .get("min_compressor_fraction")
                .and_then(Value::as_f64),
            eir_part_load_benefit: params.get("eir_part_load_benefit").and_then(Value::as_f64),
            er_stages: params
                .get("er_stages")
                .and_then(Value::as_u64)
                .map(|v| v as u8)
                .unwrap_or(1),
            charge_defect_ratio: params.get("charge_defect_ratio").and_then(Value::as_f64),
            pump_loop_depth_m: params.get("pump_loop_depth_m").and_then(Value::as_f64),
            pump_pipe_diameter_m: params.get("pump_pipe_diameter_m").and_then(Value::as_f64),
            pump_flow_rate_m3_per_s: params
                .get("pump_flow_rate_m3_per_s")
                .and_then(Value::as_f64),
            pump_efficiency: params.get("pump_efficiency").and_then(Value::as_f64),
            pump_motor_efficiency: params.get("pump_motor_efficiency").and_then(Value::as_f64),
            pump_system_head_loss_m: params
                .get("pump_system_head_loss_m")
                .and_then(Value::as_f64),
            enter_water_temp_c: params.get("enter_water_temp_c").and_then(Value::as_f64),
            borehole_depth_m: params.get("borehole_depth_m").and_then(Value::as_f64),
            borehole_radius_m: params.get("borehole_radius_m").and_then(Value::as_f64),
            borehole_shank_spacing_m: params
                .get("borehole_shank_spacing_m")
                .and_then(Value::as_f64),
            number_of_boreholes: params
                .get("number_of_boreholes")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            borehole_soil_conductivity_w_per_m_k: params
                .get("borehole_soil_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            borehole_soil_diffusivity_m2_per_day: params
                .get("borehole_soil_diffusivity_m2_per_day")
                .and_then(Value::as_f64),
            borehole_grout_conductivity_w_per_m_k: params
                .get("borehole_grout_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            borehole_pipe_outer_radius_m: params
                .get("borehole_pipe_outer_radius_m")
                .and_then(Value::as_f64),
            borehole_pipe_inner_radius_m: params
                .get("borehole_pipe_inner_radius_m")
                .and_then(Value::as_f64),
            borehole_pipe_conductivity_w_per_m_k: params
                .get("borehole_pipe_conductivity_w_per_m_k")
                .and_then(Value::as_f64),
            curves: curves_from_params(params, name)?,
            secondary_pf: secondary_pf_from_params(params, name)?,
        },
        stage_shrs: extract_stage_values(params, "shr"),
        // Crankcase heater: the resolver stamps the explicit watts and
        // threshold for the axis that owns the heater, and an explicit zero
        // on the paired side that must not double count.
        crankcase_heater_w: params.get("crankcase_heater_w").and_then(Value::as_f64),
        crankcase_heater_threshold_c: params
            .get("crankcase_heater_threshold_c")
            .and_then(Value::as_f64),
        crankcase_capacity_curve_coeffs: crankcase_capacity_curve_from_params(params, name)?,
        // Minimum OAT for cooling compressor lockout [°C]. Default 10.0 °C per
        // ASHRAE 90.1-2022 §6.5.1.4 economizer changeover guidance.
        min_oat_cooling_c: params
            .get("min_oat_cooling_c")
            .and_then(Value::as_f64)
            .unwrap_or(10.0),
    };
    Ok(
        EquipmentConfig::from_typed(name.to_string(), ochre_class.to_string(), cfg)?
            .with_setpoints_reconciled(setpoints)
            .with_hvac_controller(extract_hvac_controller(params)),
    )
}

/// OCHRE `get_duct_info` threshold for "insulated floor" (IP R-value 5.3 → SI).
///
/// OCHRE uses `fnd_ceil_ins > 5.3` (ft²·h·°F/Btu). Converting: 5.3 / 5.678 ≈ 0.934 m²·K/W.
const FLOOR_INS_THRESHOLD_M2_K_W: f64 = 5.3 / 5.678;

/// Return true if any boundary is a floor between the conditioned zone and the
/// foundation zone with sufficient insulation to count as an "insulated floor".
///
/// Mirrors OCHRE `fnd_ceil_ins = boundaries["Foundation Ceiling"]["Boundary R Value"]`.
fn foundation_floor_is_insulated(building: &Building) -> bool {
    let conditioned_indoor = |zone_ref: &hares_types::ZoneRef| {
        zone_ref
            .as_modelled_key()
            .and_then(|key| building.zone_by_key(key))
            .is_some_and(|zone| {
                zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned()
            })
    };
    let foundation = |zone_ref: &hares_types::ZoneRef| {
        zone_ref
            .as_modelled_key()
            .and_then(|key| building.zone_by_key(key))
            .is_some_and(|zone| zone.kind == hares_types::SpaceKind::Foundation)
    };
    building.boundaries.iter().any(|b| {
        b.boundary_type == BoundaryType::Floor
            && ((conditioned_indoor(&b.interior) && foundation(&b.exterior))
                || (foundation(&b.interior) && conditioned_indoor(&b.exterior)))
            && b.assembly_r_value_m2_k_w
                .is_some_and(|r| r > FLOOR_INS_THRESHOLD_M2_K_W)
    })
}

/// Return true if any FoundationWall boundary adjacent to the foundation zone
/// has insulation (insulation_details is not "Uninsulated" and not None).
///
/// Mirrors OCHRE `fnd_wall_ins = boundaries["Foundation Wall"]["Insulation Details"]`.
fn foundation_wall_is_insulated(boundaries: &[Boundary]) -> bool {
    boundaries.iter().any(|b| {
        b.boundary_type == BoundaryType::FoundationWall
            && matches!(
                b.insulation_details.as_deref(),
                Some(s) if s != "Uninsulated"
            )
    })
}

/// Map HPXML zone to ASHRAE 152 zone type string.
///
/// Mirrors OCHRE `get_duct_info()` (ochre/utils/equipment.py:48-78).
/// For Foundation zones, uses `building.foundation_name` and boundary insulation
/// data to distinguish all ASHRAE 152 crawlspace/basement subtypes.
fn zone_type_to_ashrae152_str(zone: &Zone, building: &Building) -> super::Result<String> {
    match zone.kind {
        hares_types::SpaceKind::Attic => {
            if zone.vented {
                Ok("attic_vented".into())
            } else {
                Ok("attic_unvented".into())
            }
        }
        hares_types::SpaceKind::Garage => Ok("garage".into()),
        hares_types::SpaceKind::Foundation => {
            let fnd_name = building.foundation_name.as_deref().unwrap_or("");
            let wall_ins = foundation_wall_is_insulated(&building.boundaries);
            let floor_ins = foundation_floor_is_insulated(building);
            if fnd_name.is_empty() {
                tracing::warn!(
                    "Foundation zone has no foundation name; falling back to crawlspace \
                     ASHRAE 152 zone type default"
                );
            }
            if fnd_name == "Crawlspace" {
                let v = if zone.vented { "vent" } else { "unvent" };
                if wall_ins && floor_ins {
                    Ok(format!("{v}_crawlspace_ins_floor_wall"))
                } else if floor_ins {
                    Ok(format!("{v}_crawlspace_ins_floor"))
                } else {
                    Ok(format!("{v}_unins_crawlspace"))
                }
            } else if fnd_name.contains("Basement") {
                if wall_ins {
                    Ok("basement_ins_walls".into())
                } else if floor_ins {
                    Ok("basement_ins_ceiling".into())
                } else {
                    Ok("unins_basement".into())
                }
            } else {
                // Unknown foundation sub-type: fall back to uninsulated crawlspace.
                if !fnd_name.is_empty() {
                    tracing::warn!(
                        foundation_name = %fnd_name,
                        "Unknown foundation sub-type; falling back to crawlspace \
                         ASHRAE 152 zone type"
                    );
                }
                if zone.vented {
                    Ok("vent_unins_crawlspace".into())
                } else {
                    Ok("unvent_unins_crawlspace".into())
                }
            }
        }
        hares_types::SpaceKind::Indoor => {
            // Invariant: the sole call site in compute_duct_dse_params skips
            // indoor zones before invoking this function.
            unreachable!(
                "indoor zones are filtered by call site before invoking \
                 zone_type_to_ashrae152_str"
            )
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
fn primary_designation_idref(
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
fn check_primary_designation_invariant(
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
        // "heating" and the cooler gets "cooling" — no cross-contamination.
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

/// Apply the HPXML defrost policy to an air-source heat pump heater's
/// parameters. An absent or standard model inserts the EnergyPlus timed
/// reverse-cycle defaults only where the caller has not already specified them;
/// the advanced model is not implemented and fails closed with the system's
/// identity.
fn apply_air_source_defrost_policy(
    heater_params: &mut Map<String, Value>,
    model: Option<DefrostModelType>,
    system_id: &str,
) -> std::result::Result<(), HpxmlError> {
    match model {
        Some(DefrostModelType::Advanced) => Err(HpxmlError::InvalidField {
            path: "SoftwareInfo/extension/SimulationControl/AdvancedResearchFeatures/DefrostModelType",
            system_kind: "heat pump",
            system_id: system_id.to_string(),
            value_received: "advanced".to_string(),
            reason: "DefrostModelType 'advanced' is not implemented; use 'standard' or omit \
                     the element"
                .into(),
        }),
        None | Some(DefrostModelType::Standard) => {
            heater_params
                .entry("defrost_control".to_string())
                .or_insert_with(|| json!("Timed"));
            heater_params
                .entry("defrost_strategy".to_string())
                .or_insert_with(|| json!("ReverseCycle"));
            heater_params
                .entry("defrost_time_fraction".to_string())
                .or_insert_with(|| json!(DEFAULT_DEFROST_TIME_FRACTION));
            Ok(())
        }
    }
}

pub(super) fn resolve_hvac(
    building: &Building,
    site: Option<&crate::SiteLocation>,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), HpxmlError> {
    let details = &building.details_xml;
    let Some(hvac) = details.path(&[&SYSTEMS, &HVAC]) else {
        return Ok(());
    };

    // Parse PrimarySystems designations. HPXML allows one
    // `<PrimaryHeatingSystem>` and one `<PrimaryCoolingSystem>` under
    // `<HVACPlant>/<PrimarySystems>`, each with an `idref` attribute referencing
    // a `SystemIdentifier/@id` on a HeatingSystem, CoolingSystem, or HeatPump.
    let primary_heating_idref = primary_designation_idref(hvac, &PRIMARY_HEATING_SYSTEM)?;
    let primary_cooling_idref = primary_designation_idref(hvac, &PRIMARY_COOLING_SYSTEM)?;

    // The dwelling's single HVACControl declaration governs every HVAC unit
    // the document resolves, so the setpoints and the parsed controller
    // metadata ride the same parameter channel: each typed-config builder
    // attaches both sidecars, and autosize rebuilds re-read them from
    // spec.parameters.
    let mut control_params = parse_hvac_setpoint_params(details)?;
    control_params.push((
        "hvac_controller".to_string(),
        json!(super::xml_helpers::parse_connected_device(details)?),
    ));
    let duct_params = compute_duct_dse_params_with_warnings(building, site, warnings)?;

    // Track parsed system IDs for primary-system invariant checks.
    let mut heating_sys_ids: Vec<String> = Vec::new();
    let mut cooling_sys_ids: Vec<String> = Vec::new();

    let starting_spec_count = specs.len();

    // The plant's systems in document order, collected once so the sequence
    // ranks and the resolve loops read the same nodes.
    let heating_nodes = super::hvac_values::system_nodes(details, HvacSystemKind::HeatingSystem);
    let cooling_nodes = super::hvac_values::system_nodes(details, HvacSystemKind::CoolingSystem);
    let heat_pump_nodes = super::hvac_values::system_nodes(details, HvacSystemKind::HeatPump);
    let backup_heating_ids = heat_pump_backup_ids(&heat_pump_nodes);
    let sequence_ranks = compute_hvac_sequence_ranks(
        &heating_nodes,
        &cooling_nodes,
        &heat_pump_nodes,
        &backup_heating_ids,
    );

    // The non-backup load fractions per axis, for the aggregate check below.
    let mut heating_fractions: Vec<(String, f64)> = Vec::new();
    let mut cooling_fractions: Vec<(String, f64)> = Vec::new();

    for (heating_idx, heating) in heating_nodes.iter().enumerate() {
        let system = super::hvac_values::extract_system(heating, HvacSystemKind::HeatingSystem)?;
        let fuel = super::xml_helpers::parse_fuel(
            child_text(heating, &HEATING_SYSTEM_FUEL)
                .as_deref()
                .or(child_text(heating, &FUEL_TYPE).as_deref()),
        )?;
        let Some(system_type) = parse_named_type(heating, &HEATING_SYSTEM_TYPE) else {
            return Err(HpxmlError::MissingField {
                path: "HeatingSystem/HeatingSystemType",
                system_kind: "HeatingSystem",
                system_id: element_id(heating).unwrap_or_else(|| "unknown".to_string()),
                reason: "the HeatingSystemType element is empty or self-closing; a \
                         heating system whose type the input does not state is rejected",
            });
        };
        let mut name = canonical_hvac_heating_name(&system_type, fuel)?;
        // An ElectricResistance heating system that references an air
        // distribution system is a central electric furnace, not a ductless
        // baseboard: resolve it through the furnace path so the declared ducts
        // and supply fan are modeled instead of silently discarded.
        if name == "Electric Baseboard" && is_ducted_electric_resistance(heating) {
            name = "Electric Furnace".to_string();
        }
        // A separate heat-pump backup heating system serves the heat pump's
        // backup, not the zone directly, so it does not count toward the
        // zone's aggregate load fraction.
        if !is_heat_pump_backup(heating, &backup_heating_ids) {
            let fraction_system_id = system.id.clone().unwrap_or_else(|| name.clone());
            let fraction = system.fraction_heat_load_served.unwrap_or(1.0);
            heating_fractions.push((fraction_system_id.clone(), fraction));
            // Ideal HVAC is one both-axis unit driven by the heating
            // system's single declared fraction. Its cooling claim belongs
            // in the cooling aggregate too, or an over-served composition
            // would escape this boundary and fail only at roster freeze.
            if name == "Ideal HVAC" {
                cooling_fractions.push((fraction_system_id, fraction));
            }
        }
        let mut params = Map::new();
        insert_capacity_param(&mut params, system.heating_capacity_w, "heating_capacity_w");
        insert_capacity_param(&mut params, system.cooling_capacity_w, "cooling_capacity_w");
        insert_efficiency_params(
            &mut params,
            &system,
            EfficiencyChannel::Heating,
            false,
            &name,
            warnings,
        )?;
        if name == "Ideal HVAC" {
            insert_efficiency_params(
                &mut params,
                &system,
                EfficiencyChannel::Cooling,
                false,
                &name,
                warnings,
            )?;
        }
        params.insert("system_type".to_string(), Value::String(system_type));

        if let Some(frac) = system.fraction_heat_load_served {
            params.insert("fraction_load_served".to_string(), json!(frac));
        }
        if let Some(aux_kwh) = child_f64(heating, &ELECTRIC_AUXILIARY_ENERGY)? {
            let heating_id = element_id(heating);
            validate_non_negative_hpxml_power(
                aux_kwh,
                "HeatingSystem/ElectricAuxiliaryEnergy",
                "HeatingSystem",
                heating_id.as_deref().unwrap_or(&name),
            )?;
            // ElectricAuxiliaryEnergy is an annual total (kWh/year per HPXML Data
            // Dictionary v4.2).
            //
            // Furnaces and boilers divide by HEATING_AUXILIARY_HOURS_PER_YEAR
            // (2080 h) per ANSI/RESNET/ICC 301-2019 Eq. 4.4-5/4.4-6 and DOE
            // 10 CFR 430 App. N: heating-season auxiliary operation, not
            // year-round continuous duty. (The boiler alias names the same
            // value.) Prefer FanPowerWattsPerCFM or FanPowerWatts when present.
            let hours = if name.contains("Boiler") {
                BOILER_AUXILIARY_HOURS_PER_YEAR
            } else {
                HEATING_AUXILIARY_HOURS_PER_YEAR
            };
            params.insert(
                "auxiliary_power_w".to_string(),
                json!(aux_kwh / hours * KW_TO_W),
            );
        }
        if let Some(ext) = heating.child(&EXTENSION) {
            let heating_id = element_id(heating);
            if let Some(w_per_cfm) =
                child_f64_in_system(ext, &FAN_POWER_WATTS_PER_CFM, heating_id.as_deref())?
            {
                params.insert("fan_power_w_per_cfm".to_string(), json!(w_per_cfm));
            } else if let Some(w) =
                child_f64_in_system(ext, &FAN_POWER_WATTS, heating_id.as_deref())?
            {
                validate_non_negative_hpxml_power(
                    w,
                    "HeatingSystem/extension/FanPowerWatts",
                    "HeatingSystem",
                    heating_id.as_deref().unwrap_or(&name),
                )?;
                params.insert("fan_power_w".to_string(), json!(w));
            }
            if let Some(v) = child_f64_in_system(ext, &AIRFLOW_DEFECT_RATIO, heating_id.as_deref())?
            {
                params.insert("airflow_defect_ratio".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &HEATING_AIRFLOW_CFM, heating_id.as_deref())?
            {
                params.insert("heating_airflow_cfm".to_string(), json!(v));
            }
        }
        insert_autosizing_params(&mut params, heating, true, false, false)?;
        for (k, v) in &control_params {
            params.insert(k.clone(), v.clone());
        }
        apply_building_setpoint_profiles(building, &mut params, true, name == "Ideal HVAC")?;
        if name == "Ideal HVAC"
            && let Some(deadband) = building.hvac_deadband_c
        {
            params.insert("deadband_c".to_string(), json!(deadband));
        }
        duct_params.insert_into_map(&mut params);
        // OCHRE only applies startup_cd for heat pump heaters (ASHP/MSHP),
        // not for furnaces, boilers, or baseboard.
        if matches!(name.as_str(), "ASHP Heater" | "MSHP Heater") {
            insert_startup_degradation(&mut params, &name, true);
        }
        params.insert(
            "zone_id".to_string(),
            json!(conditioned_zone_id(building, &name)?),
        );
        // The canonical name only fixes the class; the fuel is a distinct
        // axis that non-electric combustion systems (oil, propane, wood,
        // coal, wood pellets) carry onto the typed config, so the builders
        // read it from the same parameter bag the autosize rebuild uses.
        params.insert(
            "fuel_type".to_string(),
            Value::String(fuel_type_label(fuel)),
        );
        let typed_config = match name.as_str() {
            "Gas Furnace" => match try_build_gas_furnace_config(&name, &params, &duct_params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_heating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "Electric Furnace" => {
                match try_build_electric_furnace_config(&name, &params, &duct_params) {
                    Ok(config) => Some(config),
                    Err(HpxmlError::MissingField { .. })
                        if params
                            .get("autosize_heating")
                            .and_then(Value::as_bool)
                            .unwrap_or(false) =>
                    {
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            "Gas Boiler" => match try_build_gas_boiler_config(&name, &params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_heating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "Electric Boiler" => match try_build_electric_boiler_config(&name, &params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_heating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "Electric Baseboard" => match try_build_electric_baseboard_config(&name, &params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_heating")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "Ideal HVAC" => Some(try_build_ideal_hvac_config(&name, &params)?),
            // Unreachable: canonical_hvac_heating_name generates exactly the
            // six names matched above and rejects all others with Err.
            _ => unreachable!(
                "canonical_hvac_heating_name validated '{}' but typed_config match did not cover it",
                name,
            ),
        };
        let mut spec = build_spec(name, fuel, params, defaults);
        spec.typed_config = typed_config;
        spec.system_id = element_id(heating);
        spec.distribution_system_idref = distribution_idref(heating).map(str::to_string);
        spec.hvac_sequence_rank = Some(sequence_ranks.heating[heating_idx]);
        spec.hvac_cooling_sequence_rank = sequence_ranks.heating_cooling[heating_idx];
        // A heating system a heat pump names as its separate backup serves
        // the primary's load as a fallback, not the zone directly; the
        // sequential-allocation planner excludes it from the aggregate.
        spec.hvac_is_backup = is_heat_pump_backup(heating, &backup_heating_ids);
        if let Some(ref id) = spec.system_id {
            heating_sys_ids.push(id.clone());
        }
        specs.push(spec);
    }

    #[cfg(feature = "observe")]
    let heating_loop_end = specs.len();

    let cooling_start = specs.len();

    for (cooling_idx, cooling) in cooling_nodes.iter().enumerate() {
        let system = super::hvac_values::extract_system(cooling, HvacSystemKind::CoolingSystem)?;
        let fuel = super::xml_helpers::parse_fuel(
            child_text(cooling, &COOLING_SYSTEM_FUEL)
                .as_deref()
                .or(Some("electricity")),
        )?;
        let Some(system_type) = child_text(cooling, &COOLING_SYSTEM_TYPE) else {
            return Err(HpxmlError::MissingField {
                path: "CoolingSystem/CoolingSystemType",
                system_kind: "CoolingSystem",
                system_id: element_id(cooling).unwrap_or_else(|| "unknown".to_string()),
                reason: "the CoolingSystemType element is empty or missing; a cooling \
                         system whose type the input does not state is rejected",
            });
        };
        let name = match canonical_hvac_cooling_name(&system_type, fuel) {
            Ok(name) => name,
            Err(_e) => {
                return Err(HpxmlError::InvalidField {
                    path: "CoolingSystem/CoolingSystemType",
                    system_kind: "CoolingSystem",
                    system_id: element_id(cooling).unwrap_or_else(|| "unknown".to_string()),
                    value_received: system_type.clone(),
                    reason: "unsupported cooling system type; no equipment class \
                             exists for it and a skipped system would silently leave \
                             the home without its cooling equipment"
                        .into(),
                });
            }
        };
        cooling_fractions.push((
            system.id.clone().unwrap_or_else(|| name.clone()),
            system.fraction_cool_load_served.unwrap_or(1.0),
        ));
        let mut params = Map::new();
        insert_capacity_param(&mut params, system.cooling_capacity_w, "cooling_capacity_w");
        let is_ductless = matches!(name.as_str(), "MSHP Cooler" | "Room AC");
        insert_efficiency_params(
            &mut params,
            &system,
            EfficiencyChannel::Cooling,
            is_ductless,
            &name,
            warnings,
        )?;
        params.insert("system_type".to_string(), Value::String(system_type));
        let compressor_type = child_text(cooling, &COMPRESSOR_TYPE);
        insert_mode_and_speed_metadata(
            &mut params,
            compressor_type.as_deref(),
            "CoolingSystem",
            &name,
        )?;
        // A mini-split with no CompressorType keeps the four-speed
        // variable-speed mini-split model; an explicit CompressorType above
        // already fixed the count and mode.
        if name == "MSHP Cooler" && compressor_type.is_none() {
            set_speed_fallback(&mut params, 4);
        }
        let system_id = system.id.as_deref().unwrap_or(&name);
        apply_default_hvac_speed_fallback(
            &mut params,
            &name,
            "CoolingSystem/AnnualCoolingEfficiency",
            "CoolingSystem",
            system_id,
        )?;
        apply_multispeed_cooling_parameters(&mut params, defaults, &name, system_id, warnings)?;
        insert_cspf_plf_cd(&mut params);
        insert_startup_degradation(&mut params, &name, false);

        if let Some(shr) = child_f64(cooling, &SENSIBLE_HEAT_FRACTION)? {
            params.insert("shr".to_string(), json!(shr));
        }
        if let Some(frac) = system.fraction_cool_load_served {
            params.insert("fraction_load_served".to_string(), json!(frac));
        }
        // Crankcase heater power: HPXML does not define a standard element.
        // OpenStudio-HPXML uses extension/CrankcaseHeaterPowerWatts (W).
        // Non-standard HPXML files may carry a direct CrankcaseHeaterWatts (W) child.
        let crankcase_w = child_f64(cooling, &CRANKCASE_HEATER_WATTS)?;
        if let Some(v) = crankcase_w {
            validate_non_negative_hpxml_power(
                v,
                "CoolingSystem/CrankcaseHeaterWatts",
                "CoolingSystem",
                element_id(cooling).as_deref().unwrap_or(&name),
            )?;
        }
        if let Some(ext) = cooling.child(&EXTENSION) {
            let cooling_id = element_id(cooling);
            if let Some(w_per_cfm) =
                child_f64_in_system(ext, &FAN_POWER_WATTS_PER_CFM, cooling_id.as_deref())?
            {
                params.insert("fan_power_w_per_cfm".to_string(), json!(w_per_cfm));
            } else if let Some(w) =
                child_f64_in_system(ext, &FAN_POWER_WATTS, cooling_id.as_deref())?
            {
                validate_non_negative_hpxml_power(
                    w,
                    "CoolingSystem/extension/FanPowerWatts",
                    "CoolingSystem",
                    cooling_id.as_deref().unwrap_or(&name),
                )?;
                params.insert("fan_power_w".to_string(), json!(w));
            }
            if let Some(v) = child_f64_in_system(ext, &AIRFLOW_DEFECT_RATIO, cooling_id.as_deref())?
            {
                params.insert("airflow_defect_ratio".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &CHARGE_DEFECT_RATIO, cooling_id.as_deref())?
            {
                params.insert("charge_defect_ratio".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &COOLING_AIRFLOW_CFM, cooling_id.as_deref())?
            {
                params.insert("cooling_airflow_cfm".to_string(), json!(v));
            }
            if let Some(v) =
                child_f64_in_system(ext, &CRANKCASE_HEATER_POWER_WATTS, cooling_id.as_deref())?
            {
                validate_non_negative_hpxml_power(
                    v,
                    "CoolingSystem/extension/CrankcaseHeaterPowerWatts",
                    "CoolingSystem",
                    cooling_id.as_deref().unwrap_or(&name),
                )?;
                params.insert("crankcase_heater_w".to_string(), json!(v));
            }
        }
        // Non-standard direct CrankcaseHeaterWatts element (used by some HPXML
        // files that pre-date the OpenStudio-HPXML extension convention).
        if let Some(w) = crankcase_w {
            params.insert("crankcase_heater_w".to_string(), json!(w));
        }
        // HPXML standalone central AC uses the reference's 12.78 C threshold;
        // direct programmatic construction retains its distinct 12.8 C default.
        if name == "Air Conditioner" {
            params.insert(
                "crankcase_heater_threshold_c".to_string(),
                json!(HPXML_CRANKCASE_HEATER_THRESHOLD_C),
            );
        }
        // A cooling-only mini-split owns its crankcase heater on the cooling
        // side, defaulting to 15 W and a 0 C threshold.
        if name == "MSHP Cooler" {
            let w = params
                .get("crankcase_heater_w")
                .and_then(Value::as_f64)
                .unwrap_or(DEFAULT_MSHP_CRANKCASE_HEATER_W);
            params.insert("crankcase_heater_w".to_string(), json!(w));
            params.insert(
                "crankcase_heater_threshold_c".to_string(),
                json!(MSHP_CRANKCASE_HEATER_THRESHOLD_C),
            );
        }
        insert_autosizing_params(&mut params, cooling, false, true, false)?;
        for (k, v) in &control_params {
            params.insert(k.clone(), v.clone());
        }
        apply_building_setpoint_profiles(building, &mut params, false, true)?;
        // Room AC and MSHP Cooler are ductless — skip duct params.
        if name != "Room AC" && name != "MSHP Cooler" {
            duct_params.insert_into_map(&mut params);
        }
        params.insert(
            "zone_id".to_string(),
            json!(conditioned_zone_id(building, &name)?),
        );
        let typed_config = match name.as_str() {
            "Air Conditioner" => match try_build_central_ac_config(&name, &params, &duct_params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_cooling")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "Room AC" => match try_build_room_ac_config(&name, &params) {
                Ok(config) => Some(config),
                Err(HpxmlError::MissingField { .. })
                    if params
                        .get("autosize_cooling")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    None
                }
                Err(e) => return Err(e),
            },
            "MSHP Cooler" => Some(try_build_heat_pump_cooler_config(
                &name,
                &params,
                &duct_params,
                true,
            )?),
            // Unreachable: canonical_hvac_cooling_name validates all names.
            _ => unreachable!(
                "canonical_hvac_cooling_name validated '{}' but typed_config match did not cover it",
                name,
            ),
        };
        let mut spec = build_spec(name, fuel, params, defaults);
        spec.typed_config = typed_config;
        let sys_id = element_id(cooling);
        if let Some(ref id) = sys_id {
            cooling_sys_ids.push(id.clone());
        }
        spec.system_id = sys_id;
        spec.distribution_system_idref = distribution_idref(cooling).map(str::to_string);
        spec.hvac_sequence_rank = Some(sequence_ranks.cooling[cooling_idx]);
        specs.push(spec);
    }

    #[cfg(feature = "observe")]
    let heat_pump_specs_start = specs.len();

    for (heat_pump_idx, heat_pump) in heat_pump_nodes.iter().enumerate() {
        let system = super::hvac_values::extract_system(heat_pump, HvacSystemKind::HeatPump)?;
        let heat_pump_type = child_text(heat_pump, &HEAT_PUMP_TYPE)
            .ok_or_else(|| {
                HpxmlError::Parse("HeatPump is missing required HeatPumpType element".into())
            })?
            .to_ascii_lowercase();

        let (heater_name, cooler_name) = match heat_pump_type.as_str() {
            "air-to-air" => ("ASHP Heater", "ASHP Cooler"),
            "mini-split" => ("MSHP Heater", "MSHP Cooler"),
            "ground-to-air" => ("GSHP Heater", "GSHP Cooler"),
            "water-loop-to-air" => ("WSHP Heater", "WSHP Cooler"),
            "water-to-air" => ("WSHP Heater", "WSHP Cooler"),
            other => {
                return Err(HpxmlError::Parse(
                    format!(
                        "HeatPump: unsupported HeatPumpType '{other}'; \
                     supported types are: air-to-air, mini-split, ground-to-air, \
                     water-loop-to-air, water-to-air"
                    )
                    .into(),
                ));
            }
        };

        let hp_sys_id = element_id(heat_pump);
        let heating_active = system.fraction_heat_load_served.unwrap_or(1.0) > 0.0;
        let cooling_active = system.fraction_cool_load_served.unwrap_or(1.0) > 0.0;
        let paired = heating_active && cooling_active;
        let mut params = Map::new();
        if paired {
            let pair_id = hp_sys_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| format!("hpxml_heat_pump_{heat_pump_idx}"));
            params.insert("compressor_pair_id".to_string(), json!(pair_id));
        }
        insert_capacity_param(&mut params, system.heating_capacity_w, "heating_capacity_w");
        insert_capacity_param(&mut params, system.cooling_capacity_w, "cooling_capacity_w");
        // HPXML MinimumCapacity → min_compressor_fraction when HeatingCapacity is available.
        // MinimumCapacity is the lowest compressor output; min_compressor_fraction = MinimumCapacity / HeatingCapacity.
        if let Some(min_w) =
            parse_value_with_units(heat_pump.child(&MINIMUM_CAPACITY), ValueKind::Power)?
            && let Some(Value::Number(cap_n)) = params.get("heating_capacity_w")
            && let Some(heat_w) = cap_n.as_f64()
            && heat_w > 0.0
        {
            let raw_frac = min_w / heat_w;
            let frac = raw_frac.clamp(0.1, 0.5);
            if (frac - raw_frac).abs() > f64::EPSILON {
                tracing::warn!(
                    raw = raw_frac,
                    clamped = frac,
                    "HPXML MinimumCapacity / HeatingCapacity = {raw_frac:.3} \
                                 is outside [0.1, 0.5]; clamped to {frac:.3}"
                );
            }
            params.insert("min_compressor_fraction".to_string(), json!(frac));
        }
        let is_mini_split = heat_pump_type == "mini-split";
        insert_efficiency_params(
            &mut params,
            &system,
            EfficiencyChannel::Heating,
            is_mini_split,
            heater_name,
            warnings,
        )?;
        insert_efficiency_params(
            &mut params,
            &system,
            EfficiencyChannel::Cooling,
            is_mini_split,
            cooler_name,
            warnings,
        )?;
        params.insert(
            "heat_pump_type".to_string(),
            Value::String(heat_pump_type.clone()),
        );

        // HeatingCapacity17F: AHRI 210/240 H3 low-ambient rating point at 17°F (-8.33°C).
        // Stores capacity_ratio_at_17f = HeatingCapacity17F / HeatingCapacity (both in W)
        // so the biquadratic curve can be validated against the manufacturer spec.
        if let Some(cap_17f_w) =
            parse_value_with_units(heat_pump.child(&HEATING_CAPACITY_17_F), ValueKind::Power)?
        {
            let system_id = element_id(heat_pump).unwrap_or_else(|| heater_name.to_string());
            reject_source_loop_capacity_retention(
                &heat_pump_type,
                "HeatPump/HeatingCapacity17F",
                &system_id,
            )?;
            let cap_w = params
                .get("heating_capacity_w")
                .and_then(Value::as_f64)
                .filter(|cap_w| *cap_w > 0.0)
                .ok_or_else(|| HpxmlError::InvalidField {
                    path: "HeatPump/HeatingCapacity17F",
                    system_kind: "heat pump",
                    system_id: system_id.clone(),
                    value_received: format!("HeatingCapacity17F={cap_17f_w} W"),
                    reason: "HeatingCapacity17F requires a finite, positive HeatingCapacity \
                             so its retained-capacity ratio can be resolved"
                        .into(),
                })?;
            let ratio = cap_17f_w / cap_w;
            CapacityRetention::at_17f(ratio)
                .validate()
                .map_err(|reason| HpxmlError::InvalidField {
                    path: "HeatPump/HeatingCapacity17F",
                    system_kind: "heat pump",
                    system_id,
                    value_received: format!(
                        "HeatingCapacity17F={cap_17f_w} W, HeatingCapacity={cap_w} W, ratio={ratio}"
                    ),
                    reason: reason.into(),
                })?;
            params.insert("capacity_ratio_at_17f".to_string(), json!(ratio));
        }

        insert_capacity_retention_params(&mut params, heat_pump, &heat_pump_type, heater_name)?;

        // Backup heating parameters.
        // HPXML does not encode "no backup system" via an explicit element —
        // absence of BackupHeatingCapacity alone does not distinguish between
        // (a) a backup system exists but capacity is omitted for autosizing,
        // and (b) no backup system exists at all.
        // Gate autosizing on evidence that a backup system is declared.
        if let Some(cap_w) = system.backup_heating_capacity_w {
            params.insert("backup_capacity_w".to_string(), json!(cap_w));
        } else if child_text(heat_pump, &BACKUP_SYSTEM_FUEL).is_some()
            || child_text(heat_pump, &BACKUP_TYPE).is_some()
        {
            // Backup system declared but capacity omitted — autosize to 100%
            // of design heating load (no oversizing) per ACCA Manual S-2017.
            params.insert("autosize_backup".to_string(), json!(true));
        }
        // else: no backup system declared — backup_capacity_w stays absent.
        // For MSHP this means 0 W backup (correct — MSHP typically has no
        // backup). For ASHP, init_from_typed will return Err if a required
        // backup capacity is missing, guarding against a genuinely incomplete
        // HPXML rather than silently inferring an absent backup system.
        insert_backup_eir(&mut params, &system)?;
        if let Some(fuel) = child_text(heat_pump, &BACKUP_SYSTEM_FUEL) {
            params.insert("backup_fuel".to_string(), Value::String(fuel));
        }

        // Lockout temperatures (°F → °C)
        for (xml_keys, param_key) in [
            (
                &[
                    &COMPRESSOR_LOCKOUT_TEMPERATURE,
                    &BACKUP_HEATING_SWITCHOVER_TEMPERATURE,
                ][..],
                "hp_lockout_temp_c",
            ),
            (
                &[
                    &BACKUP_HEATING_LOCKOUT_TEMPERATURE,
                    &BACKUP_HEATING_SWITCHOVER_TEMPERATURE,
                ][..],
                "er_lockout_temp_c",
            ),
        ] {
            for xml_key in xml_keys {
                if let Some(f_val) = child_f64(heat_pump, xml_key)? {
                    params.insert(
                        param_key.to_string(),
                        json!(conv::temperature_f_to_c(f_val)),
                    );
                    break;
                }
            }
        }
        // SupplementalHeatingLockoutTemperature (°F → °C).
        // HPXML 4.x schema does not define this as a standard element; it
        // appears in some non-standard HPXML files. The resolver reads it as
        // a direct child of <HeatPump> for compatibility and stores it as
        // max_oat_supplemental_c.
        if let Some(f_val) = child_f64(heat_pump, &SUPPLEMENTAL_HEATING_LOCKOUT_TEMPERATURE)? {
            params.insert(
                "max_oat_supplemental_c".to_string(),
                json!(conv::temperature_f_to_c(f_val)),
            );
        }

        let compressor_type = child_text(heat_pump, &COMPRESSOR_TYPE);
        insert_mode_and_speed_metadata(
            &mut params,
            compressor_type.as_deref(),
            "HeatPump",
            cooler_name,
        )?;
        // A mini-split with no CompressorType keeps the four-speed
        // variable-speed mini-split model; an explicit CompressorType above
        // already fixed the count and mode.
        if heat_pump_type == "mini-split" && compressor_type.is_none() {
            set_speed_fallback(&mut params, 4);
        }
        let system_id = system.id.as_deref().unwrap_or(cooler_name);
        apply_default_hvac_speed_fallback(
            &mut params,
            cooler_name,
            "HeatPump/AnnualCoolingEfficiency",
            "HeatPump",
            system_id,
        )?;

        if let Some(shr) = child_f64(heat_pump, &COOLING_SENSIBLE_HEAT_FRACTION)? {
            params.insert("shr".to_string(), json!(shr));
        }
        if let Some(frac) = system.fraction_heat_load_served {
            params.insert("fraction_heating_load_served".to_string(), json!(frac));
        }
        if let Some(frac) = system.fraction_cool_load_served {
            params.insert("fraction_cooling_load_served".to_string(), json!(frac));
        }
        let fraction_system_id = system.id.clone().unwrap_or_else(|| cooler_name.to_string());
        heating_fractions.push((
            fraction_system_id.clone(),
            system.fraction_heat_load_served.unwrap_or(1.0),
        ));
        cooling_fractions.push((
            fraction_system_id,
            system.fraction_cool_load_served.unwrap_or(1.0),
        ));
        let mut hp_crankcase_w: Option<f64> = None;
        if let Some(ext) = heat_pump.child(&EXTENSION) {
            let hp_id = element_id(heat_pump);
            if let Some(w_per_cfm) =
                child_f64_in_system(ext, &FAN_POWER_WATTS_PER_CFM, hp_id.as_deref())?
            {
                params.insert("fan_power_w_per_cfm".to_string(), json!(w_per_cfm));
            } else if let Some(w) = child_f64_in_system(ext, &FAN_POWER_WATTS, hp_id.as_deref())? {
                validate_non_negative_hpxml_power(
                    w,
                    "HeatPump/extension/FanPowerWatts",
                    "HeatPump",
                    hp_id.as_deref().unwrap_or(cooler_name),
                )?;
                params.insert("fan_power_w".to_string(), json!(w));
            }
            if let Some(v) = child_f64_in_system(ext, &AIRFLOW_DEFECT_RATIO, hp_id.as_deref())? {
                params.insert("airflow_defect_ratio".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &CHARGE_DEFECT_RATIO, hp_id.as_deref())? {
                params.insert("charge_defect_ratio".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &HEATING_AIRFLOW_CFM, hp_id.as_deref())? {
                params.insert("heating_airflow_cfm".to_string(), json!(v));
            }
            if let Some(v) = child_f64_in_system(ext, &COOLING_AIRFLOW_CFM, hp_id.as_deref())? {
                params.insert("cooling_airflow_cfm".to_string(), json!(v));
            }
            // Crankcase heater power (W): OpenStudio-HPXML extension convention.
            if let Some(v) =
                child_f64_in_system(ext, &CRANKCASE_HEATER_POWER_WATTS, hp_id.as_deref())?
            {
                validate_non_negative_hpxml_power(
                    v,
                    "HeatPump/extension/CrankcaseHeaterPowerWatts",
                    "HeatPump",
                    hp_id.as_deref().unwrap_or(cooler_name),
                )?;
                hp_crankcase_w = Some(v);
            }
        }
        // Non-standard direct CrankcaseHeaterWatts child, matching the
        // CoolingSystem reader; a present direct value wins.
        if let Some(v) = child_f64(heat_pump, &CRANKCASE_HEATER_WATTS)? {
            validate_non_negative_hpxml_power(
                v,
                "HeatPump/CrankcaseHeaterWatts",
                "HeatPump",
                hp_sys_id.as_deref().unwrap_or(cooler_name),
            )?;
            hp_crankcase_w = Some(v);
        }
        insert_autosizing_params(&mut params, heat_pump, true, true, true)?;
        for (k, v) in &control_params {
            params.insert(k.clone(), v.clone());
        }
        apply_building_setpoint_profiles(building, &mut params, true, true)?;
        if heat_pump_type != "mini-split" {
            duct_params.insert_into_map(&mut params);
        }
        params.insert(
            "zone_id".to_string(),
            json!(conditioned_zone_id(building, cooler_name)?),
        );

        let is_mini_split = heat_pump_type == "mini-split";
        let is_air_source = matches!(heat_pump_type.as_str(), "air-to-air" | "mini-split");
        let (
            heater_crankcase_w,
            heater_crankcase_threshold_c,
            cooler_crankcase_w,
            cooler_crankcase_threshold_c,
        ) = if is_air_source {
            let default_w = if is_mini_split {
                DEFAULT_MSHP_CRANKCASE_HEATER_W
            } else {
                DEFAULT_CRANKCASE_HEATER_W
            };
            let default_threshold_c = if is_mini_split {
                MSHP_CRANKCASE_HEATER_THRESHOLD_C
            } else {
                ASHP_CRANKCASE_HEATER_THRESHOLD_C
            };
            let owner_w = hp_crankcase_w.unwrap_or(default_w);
            if heating_active {
                (Some(owner_w), Some(default_threshold_c), Some(0.0), None)
            } else if cooling_active {
                (Some(0.0), None, Some(owner_w), Some(default_threshold_c))
            } else {
                (Some(0.0), None, Some(0.0), None)
            }
        } else {
            if let Some(w) = hp_crankcase_w
                && w > 0.0
            {
                return Err(HpxmlError::InvalidField {
                    path: "HeatPump/CrankcaseHeaterWatts",
                    system_kind: "HeatPump",
                    system_id: hp_sys_id.as_deref().unwrap_or(cooler_name).to_string(),
                    value_received: format!("{w} W"),
                    reason: "a ground- or water-source heat pump has no crankcase heater; \
                             a positive CrankcaseHeaterWatts value is rejected"
                        .into(),
                });
            }
            (Some(0.0), None, Some(0.0), None)
        };
        let mut heater_params = params.clone();
        if is_air_source {
            apply_air_source_defrost_policy(
                &mut heater_params,
                building.defrost_model_type,
                hp_sys_id.as_deref().unwrap_or(heater_name),
            )?;
        }
        let mut cooler_params = params;
        let insert_crankcase =
            |params: &mut Map<String, Value>, watts: Option<f64>, threshold_c: Option<f64>| {
                if let Some(w) = watts {
                    params.insert("crankcase_heater_w".to_string(), json!(w));
                }
                if let Some(t) = threshold_c {
                    params.insert("crankcase_heater_threshold_c".to_string(), json!(t));
                }
            };
        insert_crankcase(
            &mut heater_params,
            heater_crankcase_w,
            heater_crankcase_threshold_c,
        );
        insert_crankcase(
            &mut cooler_params,
            cooler_crankcase_w,
            cooler_crankcase_threshold_c,
        );
        apply_multispeed_heating_parameters(
            &mut heater_params,
            defaults,
            heater_name,
            system_id,
            warnings,
        )?;
        apply_multispeed_cooling_parameters(
            &mut cooler_params,
            defaults,
            cooler_name,
            system_id,
            warnings,
        )?;
        insert_cspf_plf_cd(&mut cooler_params);
        insert_startup_degradation(&mut heater_params, heater_name, true);
        insert_startup_degradation(&mut cooler_params, cooler_name, false);

        let heater_typed = Some(try_build_heat_pump_heater_config(
            heater_name,
            &heater_params,
            &duct_params,
            is_mini_split,
        )?);
        let cooler_typed = Some(try_build_heat_pump_cooler_config(
            cooler_name,
            &cooler_params,
            &duct_params,
            is_mini_split,
        )?);

        let mut heater_spec = build_spec(
            heater_name.to_string(),
            FuelType::Electric,
            heater_params,
            defaults,
        );
        heater_spec.typed_config = heater_typed;
        heater_spec.system_id = hp_sys_id.clone();
        heater_spec.distribution_system_idref = distribution_idref(heat_pump).map(str::to_string);
        heater_spec.hvac_sequence_rank = Some(sequence_ranks.heat_pump_heating[heat_pump_idx]);
        if let Some(ref id) = hp_sys_id {
            heating_sys_ids.push(id.clone());
        }
        specs.push(heater_spec);

        let mut cooler_spec = build_spec(
            cooler_name.to_string(),
            FuelType::Electric,
            cooler_params,
            defaults,
        );
        cooler_spec.typed_config = cooler_typed;
        if let Some(ref id) = hp_sys_id {
            cooling_sys_ids.push(id.clone());
        }
        cooler_spec.system_id = hp_sys_id;
        cooler_spec.distribution_system_idref = distribution_idref(heat_pump).map(str::to_string);
        cooler_spec.hvac_sequence_rank = Some(sequence_ranks.heat_pump_cooling[heat_pump_idx]);
        specs.push(cooler_spec);
    }

    // Aggregate load fractions per axis: a zone's non-backup systems may not
    // serve more than 1.01 of the load on either axis.
    if !heating_fractions.is_empty() || !cooling_fractions.is_empty() {
        let zone_id = conditioned_zone_id(building, "HVAC")?;
        validate_aggregate_load_fraction(
            zone_id,
            "heating",
            "FractionHeatLoadServed",
            &heating_fractions,
        )?;
        validate_aggregate_load_fraction(
            zone_id,
            "cooling",
            "FractionCoolLoadServed",
            &cooling_fractions,
        )?;
    }

    // --- Invariant: primary heating system designation -----------------------
    check_primary_designation_invariant(
        "heating",
        &heating_sys_ids,
        primary_heating_idref.as_deref(),
        specs,
        starting_spec_count,
    )?;

    // --- Invariant: primary cooling system designation -----------------------
    check_primary_designation_invariant(
        "cooling",
        &cooling_sys_ids,
        primary_cooling_idref.as_deref(),
        specs,
        cooling_start,
    )?;

    #[cfg(feature = "observe")]
    {
        let total_hvac = specs.len() - starting_spec_count;
        tracing::info!(
            target: "observe",
            column = "hvac_equipment_counts",
            total_hvac_specs = total_hvac,
            heating_equipment = heating_loop_end - starting_spec_count,
            // heat_pump_specs_start is the boundary between CoolingSystem and
            // HeatPump specs: heating_loop_end..heat_pump_specs_start ->
            // CoolingSystem, heat_pump_specs_start..specs.len() -> HeatPump
            cooling_equipment = heat_pump_specs_start - heating_loop_end,
            // Each HeatPump element produces 2 specs (heater + cooler), so this
            // counts spec entries, not HPXML HeatPump elements.
            heat_pumps = specs.len() - heat_pump_specs_start,
            "resolved {} total HVAC equipment specs from HPXML",
            total_hvac,
        );
    }

    // HPXML 4.x places `<Dehumidifier>` under
    // `BuildingDetails/Appliances/Dehumidifier`, not under `Systems/HVAC`.
    // A `<Dehumidifier>` here is an input defect; reject it with the canonical
    // path rather than emitting a spec that cannot initialize.
    if let Some(dehumidifier) = descendants_named(hvac, &DEHUMIDIFIER).first() {
        return Err(HpxmlError::InvalidField {
            path: "Systems/HVAC/Dehumidifier",
            system_kind: "Dehumidifier",
            system_id: element_id(dehumidifier).unwrap_or_else(|| "unknown".to_string()),
            value_received: "Systems/HVAC/Dehumidifier".to_string(),
            reason: "a dehumidifier belongs under \
                     `BuildingDetails/Appliances/Dehumidifier` in HPXML 4.x; \
                     `Systems/HVAC` cannot host one"
                .into(),
        });
    }

    Ok(())
}

fn canonical_hvac_heating_name(
    system_type: &str,
    fuel: FuelType,
) -> std::result::Result<String, HpxmlError> {
    let ty = system_type.trim();
    if is_ideal_hvac_heating_type(ty) {
        return Ok("Ideal HVAC".to_string());
    }
    let name = match (ty, fuel) {
        ("ElectricResistance", FuelType::Electric) => "Electric Baseboard",
        ("Furnace", FuelType::Electric)
        | ("WallFurnace", FuelType::Electric)
        | ("FloorFurnace", FuelType::Electric)
        | ("Stove", FuelType::Electric) => "Electric Furnace",
        ("Boiler", FuelType::Electric) => "Electric Boiler",
        ("Furnace", FuelType::Gas)
        | ("WallFurnace", FuelType::Gas)
        | ("FloorFurnace", FuelType::Gas)
        | ("Stove", FuelType::Gas) => "Gas Furnace",
        ("Boiler", FuelType::Gas) => "Gas Boiler",
        (
            "Furnace",
            FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        )
        | (
            "WallFurnace",
            FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        )
        | (
            "FloorFurnace",
            FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        )
        | (
            "Stove",
            FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => "Gas Furnace",
        (
            "Boiler",
            FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => "Gas Boiler",
        _ => {
            return Err(HpxmlError::Parse(
                format!(
                    "unsupported HPXML heating system type/fuel combination: \
                 HeatingSystemType='{ty}', fuel='{fuel:?}'"
                )
                .into(),
            ));
        }
    };
    Ok(name.to_string())
}

fn canonical_hvac_cooling_name(
    system_type: &str,
    _fuel: FuelType,
) -> std::result::Result<String, HpxmlError> {
    let ty = system_type.trim();
    let name = match ty {
        "central air conditioner" => "Air Conditioner",
        "room air conditioner" => "Room AC",
        "packaged terminal air conditioner" => "Room AC",
        // Mini-split cooling-only systems use the MSHP Cooler model (SEER-based;
        // four-speed variable-speed by default, honoring an explicit
        // CompressorType): the same model used for mini-split HeatPumps.
        // Mapping to Room AC was incorrect: Room AC requires EER (not SEER) and
        // is single-speed only. OCHRE also maps mini-split to "MSHP Cooler"
        // (vendors/OCHRE/ochre/utils/equipment.py:24).
        "mini-split" => "MSHP Cooler",
        _ => {
            return Err(HpxmlError::Parse(
                format!("unsupported HPXML cooling system type: CoolingSystemType='{ty}'").into(),
            ));
        }
    };
    Ok(name.to_string())
}

/// Store an extracted primary capacity in SI watts under `key`, or mark the
/// axis for autosizing when the HPXML omitted it. The scoped reader has
/// already rejected a malformed or non-finite value or an unrecognised unit,
/// so a present capacity is always a finite wattage here.
fn insert_capacity_param(params: &mut Map<String, Value>, capacity_w: Option<f64>, key: &str) {
    match capacity_w {
        Some(capacity_w) => {
            params.insert(key.to_string(), json!(capacity_w));
        }
        None => {
            // Mark for autosizing: capacity was omitted from HPXML.
            // The dwelling builder will back-calculate the required capacity
            // from the building envelope model and design weather conditions.
            // No placeholder is inserted: the absent capacity triggers a loud
            // error in the typed-config builder, which the resolver catches when
            // autosizing is flagged and assigns None typed_config until autosizing
            // computes the real capacity.
            let autosize_key = if key.contains("heating") {
                "autosize_heating"
            } else {
                "autosize_cooling"
            };
            params.insert(autosize_key.to_string(), json!(true));
        }
    }
}

/// Reject outdoor-air heating capacity retention on ground- or water-source
/// heat pumps whose capacity follows source-loop temperature instead.
fn reject_source_loop_capacity_retention(
    heat_pump_type: &str,
    path: &'static str,
    system_id: &str,
) -> Result<(), HpxmlError> {
    if matches!(
        heat_pump_type,
        "ground-to-air" | "water-loop-to-air" | "water-to-air"
    ) {
        return Err(HpxmlError::InvalidField {
            path,
            system_kind: "heat pump",
            system_id: system_id.to_string(),
            value_received: heat_pump_type.to_string(),
            reason: "heating capacity retention is an outdoor-air rating; a ground- or \
                     water-source heat pump's capacity follows its source loop temperature"
                .into(),
        });
    }
    Ok(())
}

/// Extract HPXML `<HeatingCapacityRetention>` into the heat-pump heater's
/// params.
///
/// Accepts the canonical HPXML v4.0/v4.2
/// `<HeatPump><extension><HeatingCapacityRetention>` location and the
/// direct-child `<HeatPump><HeatingCapacityRetention>` compatibility alias.
/// Fails closed on a duplicate wrapper (both locations, or more than one under
/// either), a partial wrapper missing `<Fraction>` or `<Temperature>`, a
/// non-finite value, an out-of-domain value, a conflict with
/// `<HeatingCapacity17F>`, and any retention on a ground- or water-source heat
/// pump whose capacity follows its source loop rather than outdoor air.
fn insert_capacity_retention_params(
    params: &mut Map<String, Value>,
    heat_pump: &XmlNode,
    heat_pump_type: &str,
    heater_name: &str,
) -> Result<(), HpxmlError> {
    let direct: Vec<&XmlNode> = heat_pump
        .children_named(&HEATING_CAPACITY_RETENTION)
        .collect();
    let extension: Vec<&XmlNode> = heat_pump
        .child(&EXTENSION)
        .map(|ext| ext.children_named(&HEATING_CAPACITY_RETENTION).collect())
        .unwrap_or_default();
    let total = direct.len() + extension.len();
    if total == 0 {
        return Ok(());
    }
    let system_id = element_id(heat_pump).unwrap_or_else(|| heater_name.to_string());
    let retention_path = if direct.is_empty() {
        "HeatPump/extension/HeatingCapacityRetention"
    } else {
        "HeatPump/HeatingCapacityRetention"
    };
    if total > 1 {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': duplicate <HeatingCapacityRetention> elements \
                 ({total} found); declare exactly one"
            )
            .into(),
        ));
    }
    if heat_pump.child(&HEATING_CAPACITY_17_F).is_some() {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': <HeatingCapacityRetention> conflicts with \
                 <HeatingCapacity17F>; declare exactly one retention form"
            )
            .into(),
        ));
    }
    reject_source_loop_capacity_retention(heat_pump_type, retention_path, &system_id)?;
    let wrapper = direct
        .first()
        .or_else(|| extension.first())
        .expect("exactly one wrapper");
    let (Some(fraction_node), Some(temperature_node)) =
        (wrapper.child(&FRACTION), wrapper.child(&TEMPERATURE))
    else {
        return Err(HpxmlError::Parse(
            format!(
                "HeatPump '{system_id}': <HeatingCapacityRetention> must declare both \
                 <Fraction> and <Temperature>"
            )
            .into(),
        ));
    };
    let fraction = fraction_node.text_as_f64()?;
    let temp_c = parse_value_with_units(Some(temperature_node), ValueKind::Temperature)?
        .expect("the temperature element is present");
    CapacityRetention { fraction, temp_c }
        .validate()
        .map_err(|reason| HpxmlError::InvalidField {
            path: retention_path,
            system_kind: "heat pump",
            system_id,
            value_received: format!("fraction={fraction}, temperature_c={temp_c}"),
            reason: reason.into(),
        })?;
    params.insert(
        "heating_capacity_retention_fraction".to_string(),
        json!(fraction),
    );
    params.insert(
        "heating_capacity_retention_temp_c".to_string(),
        json!(temp_c),
    );
    Ok(())
}

/// Parse HPXML `<HeatingAutosizingFactor>`, `<CoolingAutosizingFactor>`,
/// `<BackupHeatingAutosizingFactor>`, and `<AutosizingLimits>` from a system
/// element. Supports both direct children and `<extension>` children (the
/// convention used by OpenStudio-HPXML / ResStock).
///
/// # Arguments
/// * `has_heating` — `true` for `HeatingSystem` and `HeatPump`.
/// * `has_cooling` — `true` for `CoolingSystem` and `HeatPump`.
/// * `has_backup` — `true` only for `HeatPump`.
fn insert_autosizing_params(
    params: &mut Map<String, Value>,
    node: &XmlNode,
    has_heating: bool,
    has_cooling: bool,
    has_backup: bool,
) -> Result<(), HpxmlError> {
    // Helper: read a factor from direct child, then extension child.
    // Direct children take precedence (HPXML 4.x schema native location).
    let read_factor = |params: &mut Map<String, Value>,
                       tag: &'static super::elements::HpxmlElement,
                       key: &str|
     -> Result<(), HpxmlError> {
        if let Some(factor) = child_f64(node, tag)? {
            params.insert(key.to_string(), json!(factor));
            return Ok(());
        }
        let node_id = element_id(node);
        if let Some(ext) = node.child(&EXTENSION)
            && let Some(factor) = child_f64_in_system(ext, tag, node_id.as_deref())?
        {
            params.insert(key.to_string(), json!(factor));
        }
        Ok(())
    };

    if has_heating {
        read_factor(
            params,
            &HEATING_AUTOSIZING_FACTOR,
            "autosize_heating_factor",
        )?;
    }
    if has_cooling {
        read_factor(
            params,
            &COOLING_AUTOSIZING_FACTOR,
            "autosize_cooling_factor",
        )?;
    }
    if has_backup {
        read_factor(
            params,
            &BACKUP_HEATING_AUTOSIZING_FACTOR,
            "autosize_backup_factor",
        )?;
    }

    // Parse `<AutosizingLimits>` specifying min/max capacity bounds.
    // Supports direct child and extension child.
    // Child element names match the OpenStudio-HPXML convention:
    // `<MinCapacity>` and `<MaxCapacity>` (power, default Btu/h).
    let limits_node = node.child(&AUTOSIZING_LIMITS).or_else(|| {
        node.child(&EXTENSION)
            .and_then(|ext| ext.child(&AUTOSIZING_LIMITS))
    });

    if let Some(limits) = limits_node {
        let insert_limit = |params: &mut Map<String, Value>,
                            child_element: &'static super::elements::HpxmlElement,
                            key: &str|
         -> Result<(), HpxmlError> {
            if let Some(capacity_w) =
                parse_value_with_units(limits.child(child_element), ValueKind::Power)?
            {
                params.insert(key.to_string(), json!(capacity_w));
            }
            Ok(())
        };

        if has_heating {
            insert_limit(params, &MIN_CAPACITY, "autosize_heating_min_w")?;
            insert_limit(params, &MAX_CAPACITY, "autosize_heating_max_w")?;
        }
        if has_cooling {
            insert_limit(params, &MIN_CAPACITY, "autosize_cooling_min_w")?;
            insert_limit(params, &MAX_CAPACITY, "autosize_cooling_max_w")?;
        }
    }
    Ok(())
}

/// Map one system's extracted efficiency ratings for one axis onto the
/// parameter keys the typed config builders consume.
///
/// The scoped reader has already resolved standard-over-legacy precedence and
/// collected every `Annual*Efficiency` entry, so this step only folds the `*2`
/// transition metrics onto their legacy base, applies the equipment-specific
/// cooling conversions, and routes each metric to its channel. A `CEER` rating
/// is a room-AC metric: it converts through `CEER * 1.01` with a warning on a
/// room AC and is rejected on every other cooling system.
fn insert_efficiency_params(
    params: &mut Map<String, Value>,
    system: &HvacSystem,
    channel: EfficiencyChannel,
    is_ductless: bool,
    equipment_name: &str,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    let ratings: Vec<&HvacEfficiency> = system
        .efficiencies
        .iter()
        .filter(|rating| rating.channel == channel)
        .collect();
    if ratings.is_empty() {
        return Ok(());
    }
    if equipment_name != "Room AC"
        && ratings
            .iter()
            .any(|rating| rating.metric == HvacRatingKind::Ceer)
    {
        return Err(HpxmlError::InvalidField {
            path: match system.kind {
                HvacSystemKind::HeatPump => "HeatPump/AnnualCoolingEfficiency",
                _ => "CoolingSystem/AnnualCoolingEfficiency",
            },
            system_kind: system.kind.label(),
            system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
            value_received: HvacRatingKind::Ceer.unit_label().to_string(),
            reason: "CEER applies only to room air conditioners; central and \
                     mini-split equipment must state SEER, EER, kW/ton, COP, or CSPF"
                .into(),
        });
    }

    // Read every metric into its own slot first, then resolve the effective
    // value with an order-independent precedence. A `*2` transition metric
    // wins over its legacy base, an explicit EER/EER2 wins over `kW/ton` and a
    // cooling COP, and CEER is only the room-AC fallback.
    let mut seer = None;
    let mut seer2 = None;
    let mut eer = None;
    let mut eer2 = None;
    let mut ceer = None;
    let mut kw_per_ton = None;
    let mut cop_cooling = None;
    let mut hspf = None;
    let mut hspf2 = None;
    let mut afue = None;
    let mut cop_heating = None;
    let mut percent = None;
    let mut cspf = None;
    let mut cspf_eer35 = None;
    for rating in &ratings {
        let canonical = canonicalize_rating(rating.metric, rating.value, is_ductless);
        // Record only the conversions that actually changed the metric, so
        // the debug stream names the provenance of a `*2`/`CEER`/`kW/ton`
        // fold rather than echoing every pass-through rating.
        if canonical.conversion != RatingConversion::Direct {
            tracing::debug!(
                source_kind = rating.metric.as_str(),
                canonical_kind = canonical.kind.as_str(),
                conversion = ?canonical.conversion,
                source_value = rating.value,
                canonical_value = canonical.value,
                "canonicalized HPXML efficiency rating"
            );
        }
        let value = canonical.value;
        match rating.metric {
            HvacRatingKind::Seer => seer = Some(value),
            HvacRatingKind::Seer2 => seer2 = Some(value),
            HvacRatingKind::Eer => eer = Some(value),
            HvacRatingKind::Eer2 => eer2 = Some(value),
            HvacRatingKind::Ceer => ceer = Some(value),
            HvacRatingKind::KwPerTon => {
                if !value.is_finite() || value <= 0.0 {
                    return Err(HpxmlError::InvalidField {
                        path: match system.kind {
                            HvacSystemKind::HeatPump => "HeatPump/AnnualCoolingEfficiency",
                            _ => "CoolingSystem/AnnualCoolingEfficiency",
                        },
                        system_kind: system.kind.label(),
                        system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
                        value_received: format!("{} kW/ton", rating.value),
                        reason: "kW/ton efficiency must be finite and greater than 0".into(),
                    });
                }
                kw_per_ton = Some(value);
            }
            HvacRatingKind::Hspf => {
                if !value.is_finite() || value <= 0.0 {
                    return Err(invalid_hspf_field(system, "HSPF", rating.value));
                }
                hspf = Some(value);
            }
            HvacRatingKind::Hspf2 => {
                if !value.is_finite() || value <= 0.0 {
                    return Err(invalid_hspf_field(system, "HSPF2", rating.value));
                }
                hspf2 = Some(value);
            }
            HvacRatingKind::Afue => afue = Some(value),
            HvacRatingKind::Percent => percent = Some(value),
            HvacRatingKind::Cop => {
                if channel == EfficiencyChannel::Cooling {
                    cop_cooling = Some(value * BTU_PER_HR_PER_W);
                } else {
                    cop_heating = Some(value);
                }
            }
            // A fixed-speed ISO 16358-1 `CSPF` rating converts analytically to
            // a rated 35 C EER. The raw CSPF is retained as the primary
            // cooling metric so the multi-speed path can query native `CSPF`
            // rows; the converted EER feeds the analytical builders.
            HvacRatingKind::Cspf => {
                if !rating.value.is_finite() || rating.value <= 0.0 {
                    return Err(HpxmlError::InvalidField {
                        path: match system.kind {
                            HvacSystemKind::HeatPump => "HeatPump/AnnualCoolingEfficiency",
                            _ => "CoolingSystem/AnnualCoolingEfficiency",
                        },
                        system_kind: system.kind.label(),
                        system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
                        value_received: format!("{} CSPF", rating.value),
                        reason: "CSPF must be finite and greater than 0".into(),
                    });
                }
                cspf = Some(rating.value);
                // `canonical.value` is the rated 35 C EER (Clause 6.4).
                cspf_eer35 = Some(value);
            }
        }
    }
    let seer = seer2.or(seer);
    let hspf = hspf2.or(hspf);
    let cop = cop_heating;
    let explicit_eer = eer2.or(eer);
    let mut eer = explicit_eer.or(cspf_eer35).or(kw_per_ton).or(cop_cooling);
    if eer.is_none()
        && let Some(ceer_eer) = ceer
    {
        warnings.push(Warning::new(
            "hpxml",
            format!(
                "Room AC '{}' states CEER without EER/EER2; converted to EER as \
                 CEER * {CEER_TO_EER_FACTOR}. CEER folds standby and off-mode power into \
                 the rating, so the converted \
                 EER slightly overstates full-load efficiency.",
                system.id.as_deref().unwrap_or("unknown"),
            ),
        ));
        eer = Some(ceer_eer);
    }

    for (key, value) in [
        // SEER is not a Room AC rating. Keeping it out of the typed parameter
        // channel prevents an inapplicable entry from driving speed inference
        // or a multispeed lookup when a supported rating is present.
        (
            "efficiency_seer",
            seer.filter(|_| equipment_name != "Room AC"),
        ),
        ("efficiency_eer", eer),
        ("efficiency_hspf", hspf),
        ("efficiency_afue", afue),
        ("efficiency_cop", cop),
    ] {
        if let Some(value) = value {
            params.insert(key.to_string(), json!(value));
        }
    }

    // The generic channel carries the system's effective stated metric for the
    // ideal-HVAC heating input and the speed and startup-degradation fallbacks.
    // A standard `Annual*Efficiency` entry is primary; a legacy direct child is
    // the fallback only when no standard entry exists on the axis. Cooling
    // metrics then follow the builders' precedence, not document order. On
    // equipment whose builder accepts SEER, a coexisting SEER or explicit EER
    // wins over CSPF and cannot acquire the ISO fixed-speed PLF accidentally.
    let primary = ratings
        .iter()
        .find(|rating| !rating.is_legacy_direct)
        .or_else(|| ratings.first());
    let primary = if channel == EfficiencyChannel::Cooling {
        use HvacRatingKind::{Ceer, Cop, Cspf, Eer, Eer2, KwPerTon, Seer, Seer2};
        [Seer2, Seer, Eer2, Eer, Cspf, KwPerTon, Cop, Ceer]
            .into_iter()
            .filter(|metric| {
                // Room AC has no SEER-to-EER substitution. Its supported
                // ratings must stay effective when an inapplicable SEER entry
                // is also present, rather than letting SEER suppress CSPF's
                // speed inference and ISO cycling coefficient.
                equipment_name != "Room AC" || !matches!(metric, Seer | Seer2)
            })
            .find_map(|metric| ratings.iter().find(|rating| rating.metric == metric))
            .or(primary)
    } else {
        primary
    };
    if let Some(primary) = primary {
        let canonical = match primary.metric {
            HvacRatingKind::Seer | HvacRatingKind::Seer2 => seer.map(|v| ("SEER", v)),
            HvacRatingKind::Eer
            | HvacRatingKind::Eer2
            | HvacRatingKind::KwPerTon
            | HvacRatingKind::Ceer => eer.map(|v| ("EER", v)),
            HvacRatingKind::Hspf | HvacRatingKind::Hspf2 => hspf.map(|v| ("HSPF", v)),
            HvacRatingKind::Afue => afue.map(|v| ("AFUE", v)),
            HvacRatingKind::Percent => percent.map(|v| ("PERCENT", v)),
            HvacRatingKind::Cop => {
                if channel == EfficiencyChannel::Cooling {
                    eer.map(|v| ("EER", v))
                } else {
                    cop.map(|v| ("COP", v))
                }
            }
            // A stated CSPF is the primary cooling metric: the generic slot
            // carries the raw CSPF so the multi-speed path queries native
            // `CSPF` rows rather than the converted EER.
            HvacRatingKind::Cspf => cspf.map(|v| ("CSPF", v)),
        };
        if let Some((units, value)) = canonical {
            let (value_key, units_key) = if channel == EfficiencyChannel::Cooling {
                ("cooling_efficiency", "cooling_efficiency_units")
            } else {
                ("heating_efficiency", "heating_efficiency_units")
            };
            params.insert(units_key.to_string(), Value::String(units.to_string()));
            params.insert(value_key.to_string(), json!(value));
        }
    }
    Ok(())
}

/// The invalid-HSPF error shared by the two seasonal heating ratings,
/// matching the existing `kW/ton` and `CSPF` guard shape.
fn invalid_hspf_field(system: &HvacSystem, label: &str, value: f64) -> HpxmlError {
    HpxmlError::InvalidField {
        path: match system.kind {
            HvacSystemKind::HeatPump => "HeatPump/AnnualHeatingEfficiency",
            _ => "HeatingSystem/AnnualHeatingEfficiency",
        },
        system_kind: system.kind.label(),
        system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
        value_received: format!("{value} {label}"),
        reason: format!("{label} must be finite and greater than 0").into(),
    }
}

/// Compute the backup heating EIR from the extracted
/// `BackupAnnualHeatingEfficiency` rating. The scoped reader has already
/// rejected seasonal and unrecognized units with `HpxmlError::InvalidField`, so
/// this step only folds a `Percent` fraction and inverts a positive efficiency.
fn insert_backup_eir(
    params: &mut Map<String, Value>,
    system: &HvacSystem,
) -> Result<(), HpxmlError> {
    let Some(rating) = system
        .efficiencies
        .iter()
        .find(|rating| rating.channel == EfficiencyChannel::BackupHeating)
    else {
        return Ok(());
    };
    let efficiency = match rating.metric {
        HvacRatingKind::Percent => percent_to_fraction(rating.value),
        HvacRatingKind::Afue | HvacRatingKind::Cop => rating.value,
        // Unreachable through the reader's channel gate, which admits only
        // Percent, AFUE, and COP on the backup channel.
        _ => {
            return Err(HpxmlError::InvalidField {
                path: "HeatPump/BackupAnnualHeatingEfficiency",
                system_kind: system.kind.label(),
                system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
                value_received: rating.metric.unit_label().to_string(),
                reason: "backup heating efficiency must be Percent, AFUE, or COP".into(),
            });
        }
    };
    if !efficiency.is_finite() || efficiency <= 0.0 {
        return Err(HpxmlError::InvalidField {
            path: "HeatPump/BackupAnnualHeatingEfficiency",
            system_kind: system.kind.label(),
            system_id: system.id.clone().unwrap_or_else(|| "unknown".to_string()),
            value_received: format!("{}", rating.value),
            reason: "backup heating efficiency must be positive before inversion to EIR".into(),
        });
    }
    params.insert("backup_eir".to_string(), json!(1.0 / efficiency));
    Ok(())
}

/// HPXML v4.x §8.4 CompressorType enumeration values.
/// Three valid values per the HPXML Data Dictionary; any other value is rejected
/// at parse time rather than silently defaulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HpxmlCompressorType {
    SingleStage,
    TwoStage,
    VariableSpeed,
}

fn parse_compressor_type(
    raw: &str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<HpxmlCompressorType, HpxmlError> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "single stage" => Ok(HpxmlCompressorType::SingleStage),
        "two stage" => Ok(HpxmlCompressorType::TwoStage),
        "variable speed" => Ok(HpxmlCompressorType::VariableSpeed),
        _ => {
            tracing::warn!(
                compressor_type = raw,
                system_kind,
                system_id,
                "Unknown HPXML CompressorType; rejecting rather than silently defaulting",
            );
            Err(HpxmlError::InvalidField {
                path: "CompressorType",
                system_kind,
                system_id: system_id.to_string(),
                value_received: raw.to_string(),
                reason: "CompressorType must be one of: single stage, two stage, variable speed"
                    .into(),
            })
        }
    }
}

fn compressor_type_to_mode(ct: HpxmlCompressorType) -> &'static str {
    match ct {
        HpxmlCompressorType::SingleStage => "single_speed",
        HpxmlCompressorType::TwoStage => "two_speed",
        HpxmlCompressorType::VariableSpeed => "variable_speed",
    }
}

fn number_of_speeds_from_mode(mode: &str) -> usize {
    match mode {
        "single_speed" => 1,
        "two_speed" => 2,
        "variable_speed" => 4,
        // Unreachable: mode is produced by compressor_type_to_mode which
        // receives a validated HpxmlCompressorType — only the three arms
        // above can appear.
        _ => unreachable!(
            "compressor_type_to_mode produced unexpected mode '{}'; \
             HpxmlCompressorType enum should prevent this",
            mode,
        ),
    }
}

fn mode_from_number_of_speeds(n: usize) -> &'static str {
    match n {
        1 => "single_speed",
        2 => "two_speed",
        4 => "variable_speed",
        // Unreachable: n_speeds is always 1, 2, or 4 by construction —
        // either from number_of_speeds_from_mode (which returns 1, 2, or 4)
        // or from set_speed_fallback (which only sets 1, 2, or 4 based on
        // SEER/EER thresholds).  Any other integer would originate from
        // manual parameter injection and is a caller error.
        _ => unreachable!(
            "mode_from_number_of_speeds called with unexpected n_speeds={}; \
             only 1, 2, or 4 are valid",
            n,
        ),
    }
}

fn insert_mode_and_speed_metadata(
    params: &mut Map<String, Value>,
    compressor_type: Option<&str>,
    system_kind: &'static str,
    system_id: &str,
) -> Result<(), HpxmlError> {
    if let Some(raw) = compressor_type {
        let ct = parse_compressor_type(raw, system_kind, system_id)?;
        let mode = compressor_type_to_mode(ct);
        let n_speeds = number_of_speeds_from_mode(mode);
        params.insert(
            "speed_control_mode".to_string(),
            Value::String(mode.to_string()),
        );
        params.insert("number_of_speeds".to_string(), json!(n_speeds));
    }
    Ok(())
}

/// The raw cooling `CSPF` rating when it is the system's primary cooling
/// metric. The generic `cooling_efficiency` slot carries the CSPF value with
/// `cooling_efficiency_units = "CSPF"`.
fn cspf_from_params(params: &Map<String, Value>) -> Option<f64> {
    let units = params
        .get("cooling_efficiency_units")
        .and_then(Value::as_str)?;
    if units.eq_ignore_ascii_case("CSPF") {
        params.get("cooling_efficiency").and_then(Value::as_f64)
    } else {
        None
    }
}

/// Infer the speed count for a cooling system rated only in `CSPF`.
///
/// ISO 16358-1:2013 is an air-cooled rating: a room air conditioner is a
/// single fixed-capacity unit and a ducted central air conditioner or
/// air-to-air heat pump must declare `<CompressorType>` because `CSPF` alone
/// does not distinguish its staging. A ductless mini-split without a declared
/// compressor type already keeps its four-speed variable-speed default, and
/// an explicit `<CompressorType>` fixes the count before this runs. Fixed-speed
/// ground-source and water-source heat pumps are outside the standard's
/// analytical conversion scope (ISO 5151, ISO 13253, ISO 15042). A declared
/// multi-speed unit continues to the native-table resolver, which accepts
/// equipment-specific CSPF rows and refuses a miss.
fn apply_cspf_speed_fallback(
    params: &mut Map<String, Value>,
    equipment_name: &str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<(), HpxmlError> {
    let n_speeds = params
        .get("number_of_speeds")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if matches!(equipment_name, "GSHP Cooler" | "WSHP Cooler") && n_speeds == 1 {
        let source_label = if equipment_name == "GSHP Cooler" {
            "ground-source"
        } else {
            "water-source"
        };
        return Err(HpxmlError::MissingRatedPointData {
            system: format!("{system_kind} `{system_id}`"),
            reason: format!(
                "CSPF is an ISO 16358-1:2013 air-cooled rating; a fixed-speed \
                 {source_label} heat pump is outside its analytical conversion \
                 scope (ISO 5151, ISO 13253, ISO 15042) and has no CSPF-to-EER \
                 rated-point conversion"
            ),
        });
    }
    // An explicit <CompressorType>, or the caller's mini-split four-speed
    // default, already fixed the speed count and mode.
    if params.contains_key("number_of_speeds") {
        return Ok(());
    }
    Err(HpxmlError::MissingField {
        path: "CompressorType",
        system_kind,
        system_id: system_id.to_string(),
        reason: "a ducted central air conditioner or air-to-air heat pump rated \
                 only in CSPF must declare <CompressorType>; CSPF has no speed \
                 inference for ducted equipment",
    })
}

fn apply_default_hvac_speed_fallback(
    params: &mut Map<String, Value>,
    equipment_name: &str,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> std::result::Result<(), HpxmlError> {
    // Room AC is scalar regardless of the rating kind. Reject a declared
    // multi-speed unit before a native stage table can be resolved and then
    // silently discarded by RoomAcConfig.
    let declared_speeds = params
        .get("number_of_speeds")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if equipment_name == "Room AC" && declared_speeds != 1 {
        return Err(HpxmlError::MissingRatedPointData {
            system: format!("{system_kind} `{system_id}`"),
            reason: "Room AC is scalar in HARES; a multi-speed declaration or stage table \
                     cannot be applied to it"
                .to_string(),
        });
    }
    if equipment_name == "Room AC" {
        // A room AC never uses the central equipment's SEER/EER thresholds:
        // its supported rating supplies an analytical EIR at one speed.
        set_speed_fallback(params, 1);
        return Ok(());
    }
    // CSPF carries no SEER/EER-style threshold inference: its speed count is
    // fixed by the equipment class or must be declared explicitly. The check
    // runs before the declared-count shortcut so a fixed-speed ground- or
    // water-source unit cannot slip through the analytical conversion.
    if cspf_from_params(params).is_some() {
        return apply_cspf_speed_fallback(params, equipment_name, system_kind, system_id);
    }
    if params.contains_key("number_of_speeds") {
        return Ok(());
    }

    // Try SEER first, then EER for EER-only central and heat-pump equipment.
    // Room ACs have already been pinned to their scalar analytical path above.
    let efficiency = seer_from_params(params).or_else(|| eer_from_params(params));
    let Some(efficiency) = efficiency else {
        // HeatPumps may legitimately lack cooling efficiency when modelling
        // heating-only features (e.g. lockout temperatures, defrost, heating
        // capacity ratios at 17°F).  For standalone CoolingSystems a missing
        // efficiency is a data-quality error.
        if system_kind == "HeatPump" {
            // No CompressorType and no cooling efficiency — the speed cannot
            // be inferred from data.  Default to single-speed and warn so the
            // downstream model still functions.
            tracing::warn!(
                system_kind,
                system_id,
                "HeatPump has no CompressorType and no SEER, EER, or CSPF cooling efficiency; \
                 defaulting to single-speed (1)"
            );
            set_speed_fallback(params, 1);
            return Ok(());
        }
        return Err(HpxmlError::MissingField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            reason: "cooling efficiency is required to infer equipment speed; provide \
                 AnnualCoolingEfficiency with Units='SEER', 'EER', or 'CSPF' \
                 (ducted CSPF equipment also requires CompressorType)",
        });
    };

    // Speed thresholds are calibrated to SEER per the reference OCHRE
    // resolver (ochre/utils/hpxml.py:861-876).  Using the same thresholds
    // for EER is a defensible approximation: EER and SEER differ by ≤10-15%
    // for typical single-speed residential equipment.
    let n_speeds = if efficiency > 21.0 {
        4
    } else if efficiency > 15.0 {
        2
    } else {
        1
    };
    set_speed_fallback(params, n_speeds);
    Ok(())
}

/// Write number_of_speeds and speed_control_mode into params (the shared
/// body when a fallback speed is determined or defaulted).
fn set_speed_fallback(params: &mut Map<String, Value>, n_speeds: usize) {
    params.insert("number_of_speeds".to_string(), json!(n_speeds));
    params.insert(
        "speed_control_mode".to_string(),
        Value::String(mode_from_number_of_speeds(n_speeds).to_string()),
    );
}

/// Startup capacity degradation coefficient per Winkler (2011) / EnergyPlus.
/// OCHRE `utils/equipment.py:470-500`.
fn calc_startup_degradation(
    is_heating: bool,
    equipment_name: &str,
    efficiency_ip: f64,
    n_speeds: usize,
) -> f64 {
    if is_heating {
        match n_speeds {
            1 => {
                if efficiency_ip < 7.0 {
                    0.20
                } else {
                    0.11
                }
            }
            2 => 0.11,
            // For variable-speed equipment (n_speeds=4), startup degradation
            // is 0.0: continuous modulation eliminates cycling losses.
            4 => 0.0,
            // Unreachable: n_speeds is always 1, 2, or 4 by construction
            // (validated via compressor_type_to_mode → number_of_speeds_from_mode
            // or set_speed_fallback with SEER/EER thresholds).
            _ => unreachable!(
                "calc_startup_degradation heating called with unexpected n_speeds={}; \
                 only 1, 2, or 4 are valid",
                n_speeds,
            ),
        }
    } else if equipment_name == "room ac" {
        0.22
    } else {
        match n_speeds {
            1 => {
                if efficiency_ip < 13.0 {
                    0.20
                } else {
                    0.07
                }
            }
            2 => 0.11,
            4 => 0.0,
            // Unreachable: same rationale as heating branch above.
            _ => unreachable!(
                "calc_startup_degradation cooling called with unexpected n_speeds={}; \
                 only 1, 2, or 4 are valid",
                n_speeds,
            ),
        }
    }
}

/// Insert startup capacity degradation for compressor-driven equipment.
fn insert_startup_degradation(
    params: &mut Map<String, Value>,
    equipment_name: &str,
    is_heating: bool,
) {
    let n_speeds = params
        .get("number_of_speeds")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;

    // Get efficiency in IP units (HSPF for heating, SEER for cooling). A
    // `CSPF`-rated cooler has no SEER; its Clause 6.4 rated EER (carried in
    // `efficiency_eer`) is the closest Btu/Wh proxy for the SEER-calibrated
    // threshold, so the raw dimensionless `CSPF` never enters it.
    let efficiency_ip = if is_heating {
        params
            .get("efficiency_hspf")
            .and_then(Value::as_f64)
            .unwrap_or(8.0)
    } else {
        params
            .get("efficiency_seer")
            .and_then(Value::as_f64)
            .or_else(|| params.get("efficiency_eer").and_then(Value::as_f64))
            .or_else(|| params.get("cooling_efficiency").and_then(Value::as_f64))
            .unwrap_or(13.0)
    };

    let c_d = calc_startup_degradation(is_heating, equipment_name, efficiency_ip, n_speeds);
    params.insert("startup_cd".to_string(), json!(c_d));
}

/// Insert the ISO 16358-1:2013 Clause 6.4.4 cycling degradation coefficient
/// (`C_D = 0.25`) for a fixed-speed air-cooled unit rated in `CSPF`.
///
/// The coefficient applies only to the fixed-capacity seasonal calculation; a
/// multi-speed unit resolves its stage tables instead and keeps the
/// speed-mode-derived PLF. The Winkler startup ramp Cd (`startup_cd`) is
/// untouched, so the two cycling coefficients stay independent.
fn insert_cspf_plf_cd(params: &mut Map<String, Value>) {
    if cspf_from_params(params).is_none() {
        return;
    }
    let n_speeds = params
        .get("number_of_speeds")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    if n_speeds == 1 {
        params.insert("plf_cd".to_string(), json!(ISO16358_FSD_CD));
    }
}

/// Report a multi-speed defaults resolution failure to both the run's warning
/// log and `tracing`, including the store's structured error.
///
/// A miss is refused rather than substituted across kinds: matching an EER
/// rating against SEER rows or a COP rating against HSPF rows would fabricate
/// stage tables from incompatible physics. The caller decides whether the
/// axis collapses to one speed (non-mini-split equipment and furnaces) or
/// keeps its declared mini-split fallback.
fn warn_multispeed_resolve_miss(
    equipment_name: &str,
    n_speeds: usize,
    kind: HvacRatingKind,
    value: f64,
    error: &MultispeedResolveError,
    curve_fallback: Option<&str>,
    warnings: &mut Vec<Warning>,
) {
    let mut message = format!(
        "equipment '{equipment_name}' with {n_speeds} speeds requests {} {value}, \
         but multi-speed defaults resolution failed: {error}",
        kind.as_str(),
    );
    if let Some(fallback) = curve_fallback {
        message.push_str(&format!("; using curve fallback '{fallback}'"));
    }
    tracing::warn!(
        equipment = %equipment_name,
        n_speeds,
        requested_kind = kind.as_str(),
        requested_value = value,
        error = %error,
        curve_fallback = ?curve_fallback,
        "{message}"
    );
    warnings.push(Warning::new("hpxml", message));
}

/// Report one multi-speed resolution: a `tracing::debug!` only when the
/// resolution was exact or a routine in-range interpolation, and exactly one
/// consolidated `Warning` plus `tracing::warn!` when any degradation fired
/// (extrapolation, clamping, downsampling, a curve fallback, or the scoped
/// Park et al. (2020) bridge carried in `bridge_note`).
///
/// `airflow_mismatch` is carried as a structured field on both records; it is
/// a diagnostic detail of an in-range interpolation, not a degradation that
/// warrants a warning on its own.
fn report_multispeed_resolution(
    equipment_name: &str,
    axis: &str,
    kind: HvacRatingKind,
    value: f64,
    match_kind: &MultispeedMatch,
    bridge_note: Option<&str>,
    warnings: &mut Vec<Warning>,
) {
    let mut degradations: Vec<String> = Vec::new();
    if let Some(note) = bridge_note {
        degradations.push(note.to_string());
    }
    if let RatingMatch::Extrapolated { anchor, clamped } = &match_kind.rating {
        degradations.push(format!(
            "extrapolated from the {} {} anchor",
            anchor.kind.as_str(),
            anchor.value
        ));
        if *clamped {
            degradations.push("clamped to the physical efficiency bounds".to_string());
        }
    }
    if let SpeedMatch::Downsampled {
        source_speeds,
        indices,
        source_top_capacity_ratio,
    } = &match_kind.speed
    {
        degradations.push(format!(
            "downsampled {source_speeds} stored stages to {} at indices {indices:?} \
             (source top capacity ratio {source_top_capacity_ratio})",
            indices.len()
        ));
    }
    if let Some(fallback) = &match_kind.curve_fallback {
        degradations.push(format!("using curve fallback '{fallback}'"));
    }

    if degradations.is_empty() {
        tracing::debug!(
            equipment = %equipment_name,
            axis,
            requested_kind = kind.as_str(),
            requested_value = value,
            rating = ?match_kind.rating,
            airflow_mismatch = match_kind.airflow_mismatch,
            "resolved multi-speed defaults"
        );
        return;
    }

    let message = format!(
        "equipment '{equipment_name}' {axis} axis resolved {} {value} with degraded \
         multi-speed defaults: {}",
        kind.as_str(),
        degradations.join("; "),
    );
    tracing::warn!(
        equipment = %equipment_name,
        axis,
        requested_kind = kind.as_str(),
        requested_value = value,
        airflow_mismatch = match_kind.airflow_mismatch,
        "{message}"
    );
    warnings.push(Warning::new("hpxml", message));
}

fn apply_multispeed_cooling_parameters(
    params: &mut Map<String, Value>,
    defaults: &DefaultsStore,
    equipment_name: &str,
    system_id: &str,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    apply_multispeed_parameters(params, defaults, equipment_name, system_id, false, warnings)
}

fn apply_multispeed_heating_parameters(
    params: &mut Map<String, Value>,
    defaults: &DefaultsStore,
    equipment_name: &str,
    system_id: &str,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    apply_multispeed_parameters(params, defaults, equipment_name, system_id, true, warnings)
}

/// SEER-dependent SHR scaling for MSHP Cooler equipment.
///
/// Higher SEER mini-split equipment achieves its efficiency rating through
/// larger indoor coil surface area, improved compressor isentropic efficiency,
/// and electronic expansion valves that maintain tighter superheat control.
/// The larger coil surface directly improves dehumidification (lowers SHR):
/// a larger coil operates at a lower apparatus dew point for the same sensible
/// capacity, increasing latent removal.
///
/// This relationship is strongest at rated speed (where the coil is properly
/// matched to the load) and weakest at minimum speed (where the coil is already
/// oversized relative to the load regardless of SEER tier).
///
/// Model: SHR_i(SEER) = SHR_i(20 SEER) - alpha_i * (SEER - 20)
/// where the magnitude of alpha_i increases with speed index (stronger effect
/// at higher speeds).  ALPHA_i values are negative; the formula subtracts a
/// positive quantity alpha_i for readability.
///
/// Reference: ASHRAE HoF 2021 Ch.4 §4.2-4.4 (cooling coil bypass factor and
/// apparatus dew point), Ch.18 §18.3.3 (variable-speed refrigerant system
/// part-load characteristics).
/// EnergyPlus ERM 26.1, 'Variable Speed DX Cooling Coil': DX coil SHR depends
/// on coil sizing and entering conditions; larger coils for efficiency-grade
/// equipment produce lower apparatus dew point and thus lower SHR at rated
/// conditions.
fn scale_mshp_cooler_shrs_for_seer(seer: f64, shrs: &[f64]) -> Vec<f64> {
    const REFERENCE_SEER: f64 = 20.0;
    // Per-speed SHR decrement coefficients [SEER⁻¹].  Higher index = rated
    // speed where coil-sizing effect is strongest.  The magnitude of ALPHA
    // increases with speed index (stronger SHR reduction at higher speed).
    // These are engineering estimates with no primary-source derivation;
    // the values are calibrated to produce ~0.05 SHR difference across a
    // 20-SEER span at rated speed, consistent with the qualitative range
    // described in EnergyPlus ERM 26.1 'Variable Speed DX Cooling Coil'
    // (larger coils → lower apparatus dew point → lower SHR).
    const ALPHA: [f64; 4] = [-0.0008, -0.0014, -0.0020, -0.0026];
    let delta = seer - REFERENCE_SEER;
    shrs.iter()
        .enumerate()
        .map(|(i, &shr)| {
            let idx = i.min(ALPHA.len() - 1);
            (shr + ALPHA[idx] * delta).clamp(0.6, 0.95)
        })
        .collect()
}

/// SEER-dependent capacity ratio scaling for MSHP Cooler equipment.
///
/// Higher SEER inverter-driven compressors can modulate to lower minimum
/// capacities due to wider compressor speed ranges, improved inverter
/// electronics, and better refrigerant management at low speeds.
///
/// Model: ratio_i(SEER) = 1.0 - (1.0 - ratio_i(20 SEER)) * (SEER / 20)^β
/// where β = 0.35 controls turndown improvement with SEER.
///
/// The maximum speed (index N-1) stays at 1.0 (rated capacity).  Lower speeds
/// spread their distance from 1.0 proportionally, so higher SEER units have
/// lower minimum capacity ratios (better turndown).
///
/// Reference: ASHRAE HoF 2021 Ch.18 §18.3 (variable-speed compressor modulation
/// range).  EnergyPlus ERM 26.1, 'Variable Speed DX Cooling Coil': minimum
/// capacity ratios for variable-speed DX coils typically range from 0.25-0.40
/// for high-efficiency inverter equipment versus 0.40-0.55 for conventional
/// multi-speed units.
fn scale_mshp_cooler_capacity_ratios_for_seer(seer: f64, caps: &[f64]) -> Vec<f64> {
    const REFERENCE_SEER: f64 = 20.0;
    // Turndown exponent.  Engineering estimate chosen to span the 0.25–0.40
    // minimum capacity ratio range cited in EnergyPlus ERM 26.1, 'Variable
    // Speed DX Cooling Coil': at SEER 33 with the reference 0.40741 minimum,
    // BETA=0.35 produces ~0.287 (within the cited range).  No primary source
    // provides this specific exponent; it was calibrated to the ERM-quoted
    // range.
    const BETA: f64 = 0.35;
    let scale = libm::pow(seer / REFERENCE_SEER, BETA);
    caps.iter()
        .enumerate()
        .map(|(i, &c)| {
            // Last entry (max speed) is always 1.0 — rated capacity anchor.
            if i == caps.len() - 1 {
                return 1.0;
            }
            let distance = 1.0 - c;
            (1.0 - distance * scale).clamp(0.0, 1.0)
        })
        .collect()
}

/// The outcome of resolving a multi-speed `CSPF` cooling axis.
enum CspfResolution<'a> {
    /// The store carried native `CSPF` rows for the equipment.
    Native(ResolvedMultispeed<'a>),
    /// The native lookup missed and the scoped Park et al. (2020) Table B1
    /// bridge resolved a 4-speed ductless `MSHP Cooler` from its `SEER` rows.
    ParkBridge {
        resolved: ResolvedMultispeed<'a>,
        /// The bridged U.S. `SEER` in Btu/Wh, fed to the gated SEER transform.
        seer_ip: f64,
        /// The consolidated warning note naming the citation, screening
        /// caveat, and native-CSV override.
        note: String,
    },
}

/// Resolve a multi-speed `CSPF` cooling axis.
///
/// Native `CSPF` rows win. Only a `NoFamily` miss may fall through; malformed
/// native brackets fail with their own cause. On a miss, only a 4-speed
/// ductless `MSHP Cooler` may bridge through the Park et al. (2020) Table B1
/// alternative linear fit
/// (`SEER_SI = 1.039 * CSPF - 0.088`), and only when the bridged U.S. `SEER`
/// lies inside the Table 4 market envelope and the `SEER` family resolves as
/// a declared 4-speed table. Every other multi-speed `CSPF` configuration
/// fails closed.
fn resolve_cspf_multispeed<'a>(
    defaults: &'a DefaultsStore,
    equipment_name: &str,
    system_id: &str,
    n_speeds: usize,
    cspf: f64,
) -> Result<CspfResolution<'a>, HpxmlError> {
    let system_label = format!("{equipment_name} `{system_id}`");
    match defaults.resolve_hvac_multispeed(MultispeedQuery {
        equipment_name,
        kind: HvacRatingKind::Cspf,
        value: cspf,
        speeds: n_speeds,
    }) {
        Ok(resolved) => return Ok(CspfResolution::Native(resolved)),
        Err(MultispeedResolveError::NoFamily { .. }) => {}
        Err(error) => {
            return Err(HpxmlError::MissingRatedPointData {
                system: system_label,
                reason: format!(
                    "native CSPF stage-table resolution failed for a {n_speeds}-speed \
                     {equipment_name} rating: {error}"
                ),
            });
        }
    }

    if equipment_name != "MSHP Cooler" || n_speeds != 4 {
        return Err(cspf_missing_rated_point_data(
            equipment_name,
            system_id,
            n_speeds,
        ));
    }
    let seer_si = park_2020_ductless_vsd_cspf_to_seer_si(cspf);
    if !(PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI..=PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI)
        .contains(&seer_si)
    {
        return Err(HpxmlError::MissingRatedPointData {
            system: system_label,
            reason: format!(
                "CSPF {cspf} bridges to a U.S. SEER of {seer_si} Wh/Wh, outside the Park et al. \
                 (2020) Table 4 market envelope [{PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI}, \
                 {PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI}] Wh/Wh; no rated-point conversion \
                 applies"
            ),
        });
    }
    let canonical = canonicalize_cspf_ductless_vsd(cspf);
    let seer_ip = canonical.value;
    tracing::debug!(
        source_kind = HvacRatingKind::Cspf.as_str(),
        canonical_kind = canonical.kind.as_str(),
        conversion = ?canonical.conversion,
        source_value = cspf,
        canonical_value = canonical.value,
        "bridged ductless variable-speed CSPF rating"
    );
    match defaults.resolve_hvac_multispeed(MultispeedQuery {
        equipment_name,
        kind: HvacRatingKind::Seer,
        value: seer_ip,
        speeds: n_speeds,
    }) {
        Ok(resolved) if matches!(&resolved.match_kind.speed, SpeedMatch::Declared) => {
            Ok(CspfResolution::ParkBridge {
                resolved,
                seer_ip,
                note: format!(
                    "bridged ISO 16358-1 CSPF {cspf} to U.S. SEER {seer_ip} Btu/Wh via the Park \
                     et al. (2020) Table B1 alternative linear fit \
                     (SEER_SI = 1.039 * CSPF - 0.088, R^2 = 1.000); the fit is a \
                     market-screening approximation, not a primary-source rating conversion; \
                     supply native CSPF rows in custom defaults to override"
                ),
            })
        }
        Ok(_) => Err(cspf_missing_rated_point_data(
            equipment_name,
            system_id,
            n_speeds,
        )),
        Err(error) => Err(HpxmlError::MissingRatedPointData {
            system: system_label,
            reason: format!(
                "SEER stage-table resolution failed after the Park bridge for a \
                 {n_speeds}-speed {equipment_name} CSPF rating: {error}"
            ),
        }),
    }
}

/// The fail-closed error for a multi-speed `CSPF` configuration with no native
/// stage table and no applicable ductless variable-speed bridge.
fn cspf_missing_rated_point_data(
    equipment_name: &str,
    system_id: &str,
    n_speeds: usize,
) -> HpxmlError {
    HpxmlError::MissingRatedPointData {
        system: format!("{equipment_name} `{system_id}`"),
        reason: format!(
            "a {n_speeds}-speed CSPF cooling rating has no native stage table and no \
             applicable ductless variable-speed bridge; only a 4-speed ductless MSHP \
             Cooler in the Park et al. (2020) Table 4 market envelope converts"
        ),
    }
}

fn apply_multispeed_parameters(
    params: &mut Map<String, Value>,
    defaults: &DefaultsStore,
    equipment_name: &str,
    system_id: &str,
    is_heating: bool,
    warnings: &mut Vec<Warning>,
) -> Result<(), HpxmlError> {
    apply_multispeed_parameters_with_curve_emission(
        params,
        defaults,
        equipment_name,
        system_id,
        is_heating,
        warnings,
        true,
        true,
    )
}

/// Resolve one axis's rating-derived stage data, optionally leaving a
/// caller-declared curve family, its parent bounds, or a measured scalar EIR
/// untouched.
#[allow(clippy::too_many_arguments)]
fn apply_multispeed_parameters_with_curve_emission(
    params: &mut Map<String, Value>,
    defaults: &DefaultsStore,
    equipment_name: &str,
    system_id: &str,
    is_heating: bool,
    warnings: &mut Vec<Warning>,
    emit_curves: bool,
    emit_stage_eirs: bool,
) -> Result<(), HpxmlError> {
    let n_speeds = params
        .get("number_of_speeds")
        .and_then(Value::as_u64)
        .unwrap_or(1) as usize;
    if !matches!(n_speeds, 1 | 2 | 4) {
        return Err(HpxmlError::Parse(
            format!(
                "equipment '{equipment_name}': number_of_speeds must be 1, 2, or 4 for \
                 rating-based stage resolution, got {n_speeds}; supply an explicit measured \
                 stage table for another ladder"
            )
            .into(),
        ));
    }

    let is_mshp = matches!(equipment_name, "MSHP Heater" | "MSHP Cooler");
    // The equipment's own shipped curve family, or the mini-split fallback
    // family when that family carries no variant for the stage count.
    let own_curve_set = if is_heating {
        defaults.hvac_heating_curves(equipment_name)
    } else {
        defaults.hvac_cooling_curves(equipment_name)
    };
    let (curve_set, curve_fallback) =
        minisplit_curve_selection(defaults, equipment_name, n_speeds, own_curve_set);
    let curve_fallback = if emit_curves { curve_fallback } else { None };

    if n_speeds <= 1 {
        // Single-speed resolution stays analytical (no CSV stage COP lookup),
        // but a mini-split still attaches its single-stage curve family so the
        // biquadratic/PLF/flow-fraction correction is not the identity. A
        // fallback family (a mini-split cooler borrowing the ASHP Single_1
        // curve) is reported once, naming the substitution.
        // A 1-speed mini-split keeps its own (or borrowed) single-stage
        // curve family. A 1-speed `Air Conditioner` or `Room AC` emits the
        // narrow temperature-only set; every other fixed-speed unit keeps
        // its equipment-type default curves.
        let narrow_single_speed = matches!(equipment_name, "Air Conditioner" | "Room AC");
        if emit_curves
            && (is_mshp || narrow_single_speed)
            && let Some(set) = curve_set
        {
            emit_axis_curves(params, set, n_speeds, equipment_name)?;
        }
        if emit_curves
            && is_mshp
            && let Some(fallback) = curve_fallback
        {
            warn_curve_fallback(equipment_name, is_heating, fallback, warnings);
        }
        return Ok(());
    }

    let (
        primary_eff_key,
        primary_eff_kind,
        cap_key,
        stage_cap_prefix,
        stage_eir_prefix,
        stage_ratio_prefix,
    ) = if is_heating {
        (
            "efficiency_hspf",
            HvacRatingKind::Hspf,
            "heating_capacity_w",
            "heating_capacity_w_stage",
            "heating_eir_stage",
            "heating_capacity_ratio_stage",
        )
    } else {
        (
            "efficiency_seer",
            HvacRatingKind::Seer,
            "cooling_capacity_w",
            "cooling_capacity_w_stage",
            "cooling_eir_stage",
            "cooling_capacity_ratio_stage",
        )
    };

    let autosize_key = if is_heating {
        "autosize_heating"
    } else {
        "autosize_cooling"
    };
    let autosized = params
        .get(autosize_key)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // A scalar left beside autosize=true is a placeholder that autosizing
    // will replace, not a rated reference. Emit only ratios for it so no
    // stale absolute ladder can outrank the rebuilt scalar after sizing.
    let rated_capacity_w = if autosized {
        None
    } else {
        params.get(cap_key).and_then(Value::as_f64)
    };

    // Try the primary efficiency key, then the generic key with its companion
    // units, then the axis's specific alternate channels. HPXML ground-source
    // heat pumps commonly use COP for heating and EER for cooling rather than
    // HSPF/SEER; programmatic raw specs use the specific spellings directly.
    let efficiency_key_and_kind: Option<(&str, HvacRatingKind, f64)> = params
        .get(primary_eff_key)
        .and_then(Value::as_f64)
        .map(|v| (primary_eff_key, primary_eff_kind, v))
        .or_else(|| {
            let generic_key = if is_heating {
                "heating_efficiency"
            } else {
                "cooling_efficiency"
            };
            let units_key = if is_heating {
                "heating_efficiency_units"
            } else {
                "cooling_efficiency_units"
            };
            let value = params.get(generic_key).and_then(Value::as_f64)?;
            let kind = params
                .get(units_key)
                .and_then(Value::as_str)
                .and_then(HvacRatingKind::from_label)
                .unwrap_or(primary_eff_kind);
            Some((generic_key, kind, value))
        })
        .or_else(|| {
            [
                ("efficiency_eer", HvacRatingKind::Eer),
                ("efficiency_cop", HvacRatingKind::Cop),
            ]
            .into_iter()
            .filter(|(_, kind)| !is_heating || *kind == HvacRatingKind::Cop)
            .find_map(|(key, kind)| {
                params
                    .get(key)
                    .and_then(Value::as_f64)
                    .map(|value| (key, kind, value))
            })
        });

    let Some((_eff_key_used, eff_kind_used, efficiency_value)) = efficiency_key_and_kind else {
        if emit_curves
            && is_mshp
            && let Some(set) = curve_set
        {
            emit_axis_curves(params, set, n_speeds, equipment_name)?;
        }
        let eff_label = if is_heating { "heating" } else { "cooling" };
        let mut message = format!(
            "equipment '{equipment_name}' has {n_speeds} speeds but no {eff_label} \
             efficiency found; cannot apply per-stage data"
        );
        if let Some(fallback) = curve_fallback {
            message.push_str(&format!("; using curve fallback '{fallback}'"));
        }
        tracing::warn!(
            equipment = %equipment_name,
            axis = eff_label,
            curve_fallback = ?curve_fallback,
            "{message}"
        );
        warnings.push(Warning::new("hpxml", message));
        return Ok(());
    };

    let axis = if is_heating { "heating" } else { "cooling" };

    // A CSPF cooling axis resolves native `CSPF` rows first, then the scoped
    // Park et al. (2020) ductless variable-speed bridge, and otherwise fails
    // closed. The bridge rewrites the effective kind/value to the SEER lookup
    // it performed so the legacy MSHP SEER transform below stays gated on a
    // declared SEER match.
    let mut eff_kind_used = eff_kind_used;
    let mut efficiency_value = efficiency_value;
    let mut bridge_note: Option<String> = None;
    let mut resolved = if eff_kind_used == HvacRatingKind::Cspf {
        match resolve_cspf_multispeed(
            defaults,
            equipment_name,
            system_id,
            n_speeds,
            efficiency_value,
        )? {
            CspfResolution::Native(resolved) => resolved,
            CspfResolution::ParkBridge {
                resolved,
                seer_ip,
                note,
            } => {
                eff_kind_used = HvacRatingKind::Seer;
                efficiency_value = seer_ip;
                bridge_note = Some(note);
                resolved
            }
        }
    } else {
        // Query only the requested efficiency kind. A miss is refused rather
        // than substituted across kinds (COP is never matched against HSPF
        // rows, EER never against SEER rows), because the units are not
        // interchangeable and the substitution would fabricate stages from
        // incompatible physics.
        match defaults.resolve_hvac_multispeed(MultispeedQuery {
            equipment_name,
            kind: eff_kind_used,
            value: efficiency_value,
            speeds: n_speeds,
        }) {
            Ok(resolved) => resolved,
            Err(error) => {
                if emit_curves
                    && is_mshp
                    && let Some(set) = curve_set
                {
                    emit_axis_curves(params, set, n_speeds, equipment_name)?;
                }
                warn_multispeed_resolve_miss(
                    equipment_name,
                    n_speeds,
                    eff_kind_used,
                    efficiency_value,
                    &error,
                    curve_fallback,
                    warnings,
                );
                // A mini-split keeps its declared fallback: fixed two-stage
                // modes build endpoint ladders and continuous modes build
                // four-stage default ladders on both axes. Everything else
                // collapses this axis to one speed so a builder never sees a
                // multi-speed count without stages, but only when the store
                // actually carries multi-speed data: the synthetic empty store
                // leaves the HPXML-derived speed standing.
                if !is_mshp && defaults.hvac_multispeed_has_data() {
                    set_speed_fallback(params, 1);
                }
                return Ok(());
            }
        }
    };
    // The store resolves stage tables, not curves: the mini-split curve
    // fallback is a resolver decision, so it rides the match the consolidated
    // warning formatter reads.
    resolved.match_kind.curve_fallback = curve_fallback.map(str::to_string);
    report_multispeed_resolution(
        equipment_name,
        axis,
        eff_kind_used,
        efficiency_value,
        &resolved.match_kind,
        bridge_note.as_deref(),
        warnings,
    );

    let capacity_ratios = resolved.row.capacity_ratios.clone();
    let cops = resolved.row.cops.clone();
    let shrs = resolved.row.shrs.clone();

    // MSHP Cooler: apply SEER-dependent SHR and capacity ratio scaling, but
    // only when the lookup was a declared SEER match. A downsampled lookup
    // already selected its stages from a different tier's table and must not
    // be rescaled; an interpolated or extrapolated declared-speed lookup
    // still receives the SEER scaling.
    //
    // The defaults CSV contains identical SHR/capacity-ratio values across
    // all SEER tiers for MSHP Cooler rows because the data originated from
    // a single reference unit.  This scaling model adjusts SHR profiles and
    // turndown ratios based on SEER tier using known relationships between
    // coil size, compressor modulation range, and latent/sensible split.
    // Reference: ASHRAE HoF 2021 Ch.4 §4.2-4.4, Ch.18 §18.3.3;
    // EnergyPlus ERM 26.1, 'Variable Speed DX Cooling Coil'.
    let mshp_declared_seer = is_mshp
        && !is_heating
        && eff_kind_used == HvacRatingKind::Seer
        && matches!(resolved.match_kind.speed, SpeedMatch::Declared);
    let (capacity_ratios, shrs) = if mshp_declared_seer {
        let scaled_caps =
            scale_mshp_cooler_capacity_ratios_for_seer(efficiency_value, &capacity_ratios);
        let scaled_shrs = scale_mshp_cooler_shrs_for_seer(efficiency_value, &shrs);
        (scaled_caps, scaled_shrs)
    } else {
        (capacity_ratios, shrs)
    };

    let stage_count = capacity_ratios.len().min(cops.len()).min(n_speeds);
    if stage_count == 0 {
        return Ok(());
    }

    // The capacity-independent per-stage data is emitted even when the rated
    // capacity is absent (an autosized system): the ratios, EIRs and SHRs let
    // the post-autosize rebuild reconstruct the identical stage table. The
    // absolute capacities are emitted immediately when the rating is known.
    for i in 0..stage_count {
        let ratio = capacity_ratios[i];
        params.insert(format!("{stage_ratio_prefix}_{i}"), json!(ratio));
        if emit_stage_eirs {
            let cop = cops[i].max(1e-6);
            params.insert(format!("{stage_eir_prefix}_{i}"), json!(1.0 / cop));
        }
        if !is_heating && i < shrs.len() {
            params.insert(format!("shr_{i}"), json!(shrs[i]));
        }
        if let Some(rated_capacity_w) = rated_capacity_w {
            params.insert(
                format!("{stage_cap_prefix}_{i}"),
                json!(rated_capacity_w * ratio),
            );
        }
    }

    // Invariant: per-speed COP values must not be anomalously low relative to
    // the equipment's rated efficiency.  A COP less than 50% of the
    // SEER/EER-derived expectation indicates a physically implausible data
    // entry.  EnergyPlus StandardRatings.hh:71 defines ConvFromSIToIP = 3.412141633
    // as the conversion factor for SEER/EER to COP. Checked as a unit test
    // over the shipped multispeed CSV (`top_speed_cop_not_far_below_seer_derivation`).

    if emit_curves && let Some(curve_set) = curve_set {
        emit_axis_curves(params, curve_set, n_speeds, equipment_name)?;
    }
    Ok(())
}

/// The curve family one axis draws its per-stage variants from, plus the
/// operator-facing name of the fallback family when the equipment's own
/// shipped family carries no variant for the stage count.
///
/// A 4-speed mini-split draws from its own `MSHP Cooler`/`MSHP Heater` family.
/// A 2-speed mini-split borrows the ASHP `Double_1..2` curves, and a 1-speed
/// mini-split cooler borrows `ASHP Cooler` `Single_1`; a 1-speed mini-split
/// heater keeps `MSHP Heater` `Single_1`. Every other equipment keeps its own
/// family with no fallback.
fn minisplit_curve_selection<'a>(
    defaults: &'a DefaultsStore,
    equipment_name: &str,
    n_speeds: usize,
    own: Option<&'a crate::defaults::HvacCurveSet>,
) -> (
    Option<&'a crate::defaults::HvacCurveSet>,
    Option<&'static str>,
) {
    match (equipment_name, n_speeds) {
        ("MSHP Cooler", 1) => (
            defaults.hvac_cooling_curves("ASHP Cooler"),
            Some("ASHP Cooler Single_1"),
        ),
        ("MSHP Cooler", 2) => (
            defaults.hvac_cooling_curves("ASHP Cooler"),
            Some("ASHP Cooler Double_1..2"),
        ),
        ("MSHP Heater", 2) => (
            defaults.hvac_heating_curves("ASHP Heater"),
            Some("ASHP Heater Double_1..2"),
        ),
        _ => (own, None),
    }
}

/// Report the one curve-family substitution a mini-split axis made when its
/// own shipped family carried no variant for the stage count.
fn warn_curve_fallback(
    equipment_name: &str,
    is_heating: bool,
    fallback: &str,
    warnings: &mut Vec<Warning>,
) {
    let axis = if is_heating { "heating" } else { "cooling" };
    let message = format!(
        "equipment '{equipment_name}' {axis} axis resolved analytically at one speed with \
         degraded multi-speed defaults: using curve fallback '{fallback}'"
    );
    tracing::warn!(
        equipment = %equipment_name,
        axis,
        curve_fallback = fallback,
        "{message}"
    );
    warnings.push(Warning::new("hpxml", message));
}

/// Emit one axis's typed curve set into `params["curves"]`, plus the
/// collapsed flat flow-fraction and part-load bounds.
///
/// The typed set carries every stage's temperature, flow-fraction, and
/// part-load curves in speed order (index 0 is the lowest speed stage).
/// Temperature bounds move into `curves.bounds` only when the source
/// genuinely declared them; an absent or sentinel temperature domain stays on
/// the parent flat fields so the two channels never disagree. Flow-fraction
/// and part-load bounds always stay on the parent flat fields, preserving the
/// collapsed scalar behavior the shipped defaults rely on.
///
/// The narrow single-speed path (1-speed `Air Conditioner` and `Room AC`)
/// emits only `capacity_ft`/`eir_ft`, matching the equipment's built-in
/// fallback curves without pinning synthetic flow, part-load, or temperature
/// bounds. A fixed-speed `CSPF` unit omits `plf_fplr` so the ISO 16358-1
/// cycling coefficient can govern.
fn emit_axis_curves(
    params: &mut Map<String, Value>,
    curve_set: &crate::defaults::HvacCurveSet,
    n_speeds: usize,
    equipment_name: &str,
) -> std::result::Result<(), HpxmlError> {
    let variants = select_variants_for_speed_count(curve_set, n_speeds);
    emit_axis_curve_variants(params, &variants, equipment_name)
}

fn emit_axis_curve_variants(
    params: &mut Map<String, Value>,
    variants: &[&crate::defaults::HvacCurveVariant],
    equipment_name: &str,
) -> std::result::Result<(), HpxmlError> {
    let all_pairs = curve_pairs(variants);
    let Some(primary) = all_pairs.last() else {
        return Ok(());
    };
    let narrow_single_speed =
        all_pairs.len() == 1 && matches!(equipment_name, "Air Conditioner" | "Room AC");
    // A fixed-speed CSPF unit governs cycling through `plf_cd`; emitting
    // `plf_fplr` beside it would be the fail-closed conflict the equipment
    // layer refuses.
    let fixed_speed_cspf = all_pairs.len() == 1 && cspf_from_params(params).is_some();

    // Collapsed flow-fraction and part-load bounds stay on the parent flat
    // fields: the typed set carries the per-stage curves, not the scalars.
    // The narrow single-speed path pins none of them.
    if !narrow_single_speed && let Some((ff_min, ff_max)) = primary.ff_bounds {
        params.insert("ff_min".to_string(), json!(ff_min));
        params.insert("ff_max".to_string(), json!(ff_max));
    }
    let plf_bounds: Vec<(f64, f64)> = all_pairs.iter().filter_map(|p| p.plf_bounds).collect();
    if !narrow_single_speed && plf_bounds.len() == all_pairs.len() {
        let plf_min = plf_bounds.iter().map(|b| b.0).fold(f64::INFINITY, f64::min);
        let plf_max = plf_bounds
            .iter()
            .map(|b| b.1)
            .fold(f64::NEG_INFINITY, f64::max);
        params.insert("plf_min".to_string(), json!(plf_min));
        params.insert("plf_max".to_string(), json!(plf_max));
    }

    // Declared temperature bounds ride `curves.bounds`; an undeclared
    // (absent or sentinel) domain keeps the flat fallback the runtime reads.
    // The narrow single-speed path pins no bounds at all, leaving the
    // equipment's own default domain in place exactly as the fallback curve
    // pair did.
    let temperature_declared = primary.temperature_bounds_declared && !narrow_single_speed;
    if !temperature_declared && !narrow_single_speed {
        params.insert("biquadratic_x1_min".to_string(), json!(primary.x1_bounds.0));
        params.insert("biquadratic_x1_max".to_string(), json!(primary.x1_bounds.1));
        params.insert("biquadratic_x2_min".to_string(), json!(primary.x2_bounds.0));
        params.insert("biquadratic_x2_max".to_string(), json!(primary.x2_bounds.1));
    }

    let stages: Vec<hares_equipment::HvacStageCurvesConfig> = all_pairs
        .iter()
        .map(|pair| hares_equipment::HvacStageCurvesConfig {
            capacity_ft: Some(pair.cap_coeffs),
            eir_ft: Some(pair.eir_coeffs),
            capacity_ff: (!narrow_single_speed).then_some(pair.cap_ff),
            eir_ff: (!narrow_single_speed).then_some(pair.eir_ff),
            plf_fplr: (!narrow_single_speed && !fixed_speed_cspf).then_some(pair.plf_coeffs),
            bounds: None,
        })
        .collect();
    let bounds = temperature_declared.then(|| hares_equipment::HvacCurveBoundsConfig {
        x1_min_c: Some(primary.x1_bounds.0),
        x1_max_c: Some(primary.x1_bounds.1),
        x2_min_c: Some(primary.x2_bounds.0),
        x2_max_c: Some(primary.x2_bounds.1),
        ..Default::default()
    });
    let curves = hares_equipment::HvacCurveSetConfig {
        stages,
        bounds,
        rated_point: None,
    };
    let value = serde_json::to_value(&curves).map_err(|err| {
        HpxmlError::Parse(
            format!("equipment '{equipment_name}': its resolved curve set could not be serialized: {err}")
                .into(),
        )
    })?;
    params.insert("curves".to_string(), value);
    Ok(())
}

struct PrimaryCurvePair {
    cap_coeffs: [f64; 6],
    eir_coeffs: [f64; 6],
    cap_ff: [f64; 3],
    eir_ff: [f64; 3],
    plf_coeffs: [f64; 3],
    x1_bounds: (f64, f64),
    x2_bounds: (f64, f64),
    ff_bounds: Option<(f64, f64)>,
    plf_bounds: Option<(f64, f64)>,
    temperature_bounds_declared: bool,
}

#[cfg(test)]
fn select_primary_curve_pair(
    curve_set: &crate::defaults::HvacCurveSet,
    n_speeds: usize,
) -> Option<PrimaryCurvePair> {
    select_all_curve_pairs(curve_set, n_speeds)
        .into_iter()
        .last()
}

/// Return all matched curve variants in speed order (lowest speed first).
#[cfg(test)]
fn select_all_curve_pairs(
    curve_set: &crate::defaults::HvacCurveSet,
    n_speeds: usize,
) -> Vec<PrimaryCurvePair> {
    curve_pairs(&select_variants_for_speed_count(curve_set, n_speeds))
}

fn curve_pairs(variants: &[&crate::defaults::HvacCurveVariant]) -> Vec<PrimaryCurvePair> {
    variants
        .iter()
        .map(|v| PrimaryCurvePair {
            cap_coeffs: v.cap_t.coeffs,
            eir_coeffs: v.eir_t.coeffs,
            cap_ff: v.cap_ff,
            eir_ff: v.eir_ff,
            plf_coeffs: v.eir_plr,
            x1_bounds: v.cap_t.x1_bounds,
            x2_bounds: v.cap_t.x2_bounds,
            ff_bounds: v.ff_bounds,
            plf_bounds: v.plf_bounds,
            temperature_bounds_declared: v.temperature_bounds_declared,
        })
        .collect()
}

fn select_variants_for_speed_count(
    curve_set: &crate::defaults::HvacCurveSet,
    n_speeds: usize,
) -> Vec<&crate::defaults::HvacCurveVariant> {
    let mut matches: Vec<&crate::defaults::HvacCurveVariant> = curve_set
        .variants
        .iter()
        .filter(|v| {
            let name = v.name.to_ascii_lowercase();
            match n_speeds {
                1 => name.starts_with("single_"),
                2 => name.starts_with("double_") || name.starts_with("two_"),
                4 => name.starts_with("variable_"),
                // Unreachable: n_speeds is always 1, 2, or 4 by construction
                // (see mode_from_number_of_speeds justification above).
                _ => unreachable!(
                    "select_variants_for_speed_count called with unexpected n_speeds={}; \
                     only 1, 2, or 4 are valid",
                    n_speeds,
                ),
            }
        })
        .collect();

    matches.sort_by_key(|variant| {
        let lower = variant.name.to_ascii_lowercase();
        lower
            .split('_')
            .next_back()
            .and_then(|p| p.parse::<usize>().ok())
            .unwrap_or(usize::MAX)
    });
    matches
}

/// Parse HVACControl setpoints and return them as JSON key-value pairs
/// ready for injection into HVAC equipment config.
///
/// Delegates to the shared `xml_helpers::parse_setpoint_from_control` for
/// the actual XML parsing logic.
fn parse_hvac_setpoint_params(
    details: &XmlNode,
) -> std::result::Result<Vec<(String, Value)>, HpxmlError> {
    let mut out = Vec::new();

    let Some(control) = super::xml_helpers::find_hvac_control(details) else {
        return Ok(out);
    };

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
fn reconcile_setpoint_pair(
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

fn apply_building_setpoint_profiles(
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

#[cfg(test)]
mod tests {
    /// A multi-speed system whose efficiency is absent warns through the
    /// collector, naming the equipment: a multi-speed system run single-speed
    /// is never silent.
    #[test]
    fn multispeed_without_csv_entry_warns() {
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(2));
        // The capacity is present; the efficiency is absent, which is the
        // site the warning covers.
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));

        let mut warnings: Vec<Warning> = Vec::new();
        apply_multispeed_parameters(
            &mut params,
            &DefaultsStore::empty(),
            "MSHP Heater",
            "HeatPump1",
            true,
            &mut warnings,
        )
        .expect("multi-speed resolution");

        assert_eq!(
            warnings.len(),
            1,
            "one warning for the missing efficiency, got {warnings:?}"
        );
        assert!(
            warnings[0].message.contains("MSHP Heater"),
            "the warning names the equipment: {}",
            warnings[0].message
        );
    }

    /// Exact anchor hits and in-range interpolation are silent on the warning
    /// channel: both resolve without a `Warning` (the resolution is reported at
    /// debug level only).
    #[test]
    fn multispeed_in_range_resolution_is_silent() {
        let defaults = repo_defaults();

        let resolve_cooling = |equipment_name: &str, n_speeds: usize, seer: f64| {
            let mut params = Map::new();
            params.insert("number_of_speeds".to_string(), json!(n_speeds));
            params.insert("efficiency_seer".to_string(), json!(seer));
            params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
            let mut warnings: Vec<Warning> = Vec::new();
            let logs = crate::hpxml::test_support::captured_warnings(|| {
                apply_multispeed_parameters(
                    &mut params,
                    &defaults,
                    equipment_name,
                    "CoolingSystem1",
                    false,
                    &mut warnings,
                )
                .expect("multi-speed resolution");
            });
            (warnings, logs)
        };

        // An exact anchor hit, a near-anchor hit, and an in-range
        // interpolation all resolve silently.
        for (equipment_name, n_speeds, seer) in [
            ("Air Conditioner", 2, 16.0),
            ("Air Conditioner", 2, 16.0 + 2e-6),
            ("Air Conditioner", 2, 16.5),
            ("MSHP Cooler", 4, 13.0),
        ] {
            let (warnings, logs) = resolve_cooling(equipment_name, n_speeds, seer);
            assert!(
                warnings.is_empty(),
                "{equipment_name} SEER {seer} must resolve silently, got {warnings:?}"
            );
            assert!(
                logs.is_empty(),
                "{equipment_name} SEER {seer} must not log a warning: {logs}"
            );
        }
    }

    /// An out-of-range or downsampled multi-speed resolution emits exactly one
    /// consolidated warning per axis, naming the degradation on both channels.
    #[test]
    fn degraded_multispeed_resolution_warns_once_per_axis() {
        let defaults = repo_defaults();

        let resolve = |equipment_name: &str, n_speeds: usize, seer: f64| {
            let mut params = Map::new();
            params.insert("number_of_speeds".to_string(), json!(n_speeds));
            params.insert("efficiency_seer".to_string(), json!(seer));
            params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
            let mut warnings: Vec<Warning> = Vec::new();
            let logs = crate::hpxml::test_support::captured_warnings(|| {
                apply_multispeed_parameters(
                    &mut params,
                    &defaults,
                    equipment_name,
                    "CoolingSystem1",
                    false,
                    &mut warnings,
                )
                .expect("multi-speed resolution");
            });
            (warnings, logs)
        };

        for (equipment_name, n_speeds, seer, degradations) in [
            ("ASHP Cooler", 4, 100.0, &["extrapolated", "clamped"][..]),
            ("MSHP Cooler", 2, 20.0, &["downsampled"][..]),
        ] {
            let (warnings, logs) = resolve(equipment_name, n_speeds, seer);
            assert_eq!(warnings.len(), 1, "{equipment_name}: {warnings:?}");
            assert_eq!(warnings[0].source, "hpxml".into());
            for degradation in degradations {
                assert!(
                    warnings[0].message.contains(degradation),
                    "the warning must name {degradation}: {}",
                    warnings[0].message
                );
            }
            assert_eq!(
                logs.lines().count(),
                1,
                "{equipment_name} must emit one tracing warning: {logs}"
            );
            assert!(
                logs.contains("WARN") && logs.contains(&warnings[0].message),
                "the structured warning must reach tracing: {logs}"
            );
        }
    }

    #[test]
    fn downsampled_mshp_cooler_preserves_the_selected_stage_table() {
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(2));
        params.insert("efficiency_seer".to_string(), json!(20.0));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        let mut warnings = Vec::new();

        apply_multispeed_parameters(
            &mut params,
            &repo_defaults(),
            "MSHP Cooler",
            "CoolingSystem1",
            false,
            &mut warnings,
        )
        .expect("multi-speed resolution");

        assert_eq!(params["cooling_capacity_ratio_stage_0"], json!(0.48889));
        assert_eq!(params["cooling_capacity_ratio_stage_1"], json!(1.2));
        assert_eq!(params["shr_0"], json!(0.86256));
        assert_eq!(params["shr_1"], json!(0.70255));
        assert_eq!(warnings.len(), 1, "downsampling is reported: {warnings:?}");
    }

    #[test]
    fn declared_mshp_interpolation_still_applies_seer_scaling() {
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("efficiency_seer".to_string(), json!(15.0));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        let mut warnings = Vec::new();

        apply_multispeed_parameters(
            &mut params,
            &repo_defaults(),
            "MSHP Cooler",
            "CoolingSystem1",
            false,
            &mut warnings,
        )
        .expect("multi-speed resolution");

        let source_caps = [0.48889, 0.66667, 0.84444, 1.2];
        let source_shrs = [
            0.86256,
            0.7987,
            (2.0 / 3.0) * 0.75709 + (1.0 / 3.0) * 0.76,
            (2.0 / 3.0) * 0.70255 + (1.0 / 3.0) * 0.7,
        ];
        let expected_caps = scale_mshp_cooler_capacity_ratios_for_seer(15.0, &source_caps);
        let expected_shrs = scale_mshp_cooler_shrs_for_seer(15.0, &source_shrs);
        for stage in 0..4 {
            let actual_cap = params[&format!("cooling_capacity_ratio_stage_{stage}")]
                .as_f64()
                .expect("stage capacity ratio");
            assert!((actual_cap - expected_caps[stage]).abs() < 1e-12);
            let actual_shr = params[&format!("shr_{stage}")].as_f64().expect("stage SHR");
            assert!((actual_shr - expected_shrs[stage]).abs() < 1e-12);
        }
        assert!(
            warnings.is_empty(),
            "declared in-range interpolation stays silent: {warnings:?}"
        );
    }

    /// A gas furnace parsed from HPXML resolves analytically at one speed
    /// using its fractional AFUE directly, with no multi-speed stage table.
    #[test]
    fn hpxml_gas_furnace_resolves_analytically_at_one_speed() {
        let defaults = repo_defaults();
        let systems = r#"<HVAC><HVACPlant>
            <HeatingSystem>
              <SystemIdentifier id="Furnace1"/>
              <HeatingSystemType><Furnace/></HeatingSystemType>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.85</Value></AnnualHeatingEfficiency>
            </HeatingSystem>
        </HVACPlant></HVAC>"#;
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(systems, &defaults)
            .expect("the HPXML gas furnace resolves");
        assert!(
            warnings.is_empty(),
            "analytical gas furnace resolution must not warn, got {warnings:?}"
        );
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec");
        let cfg: GasFurnaceConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("GasFurnaceConfig");
        assert_eq!(cfg.number_of_speeds, 1);
        assert!(
            (cfg.afue - 0.85).abs() < 1e-12,
            "the furnace must retain its fractional AFUE directly, got {}",
            cfg.afue
        );
        assert_eq!(cfg.stage_heating_capacities_w, None);
        assert_eq!(cfg.stage_heating_eirs, None);
    }

    /// A ground-source heat pump rated in heating COP and cooling EER: the
    /// heating and cooling metrics the multispeed CSV carries for a GSHP in
    /// different kinds.
    fn gshp_of_cop_and_eer(heating_cop: f64, cooling_eer: f64) -> String {
        heat_pump_systems("")
            .replace("air-to-air", "ground-to-air")
            .replace(
                "<AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>",
                &format!(
                    "<AnnualHeatingEfficiency><Units>COP</Units><Value>{heating_cop}</Value></AnnualHeatingEfficiency>"
                ),
            )
            .replace(
                "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
                &format!(
                    "<AnnualCoolingEfficiency><Units>EER</Units><Value>{cooling_eer}</Value></AnnualCoolingEfficiency>"
                ),
            )
    }

    /// A mini-split heat pump with both axis ratings replaced, for the
    /// axis-specific efficiency-kind miss cases.
    fn mini_split_of(
        heating_units: &str,
        heating_value: f64,
        cooling_units: &str,
        cooling_value: f64,
    ) -> String {
        heat_pump_systems("")
            .replace("air-to-air", "mini-split")
            .replace(
                "<AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>",
                &format!(
                    "<AnnualHeatingEfficiency><Units>{heating_units}</Units><Value>{heating_value}</Value></AnnualHeatingEfficiency>"
                ),
            )
            .replace(
                "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
                &format!(
                    "<AnnualCoolingEfficiency><Units>{cooling_units}</Units><Value>{cooling_value}</Value></AnnualCoolingEfficiency>"
                ),
            )
    }

    /// A COP-rated ground-source heat pump's heating lookup finds no COP row
    /// (the CSV carries HSPF for the heater), so the axis is refused rather
    /// than matched against HSPF: one structured warning names the available
    /// kinds, the heater collapses to one speed with no fabricated stages and
    /// its exact rated `1.0 / COP` EIR, and the cooler's EER match leaves its
    /// two-speed stage table untouched.
    #[test]
    fn cop_rated_gshp_heater_kind_miss_collapses_only_the_heater_axis() {
        let defaults = repo_defaults();
        let (specs, warnings) =
            resolve_systems_with_defaults_and_warnings(&gshp_of_cop_and_eer(3.6, 20.0), &defaults)
                .expect("the COP-rated GSHP resolves");

        assert_eq!(
            warnings.len(),
            1,
            "one same-kind miss warning, got {warnings:?}"
        );
        assert_eq!(warnings[0].source, "hpxml".into());
        let message = &warnings[0].message;
        for fragment in ["GSHP Heater", "2 speeds", "COP", "3.6", "HSPF"] {
            assert!(
                message.contains(fragment),
                "the warning must name '{fragment}': {message}"
            );
        }

        let heater_params = spec_params(&specs, "GSHP Heater");
        assert_eq!(
            heater_params["number_of_speeds"].as_u64(),
            Some(1),
            "the refused heater axis collapses to one speed"
        );
        assert!(
            !heater_params.contains_key("heating_capacity_ratio_stage_0"),
            "no fabricated HSPF stage ratios"
        );
        assert!(
            !heater_params.contains_key("heating_eir_stage_0"),
            "no fabricated HSPF stage EIRs"
        );

        let cooler_params = spec_params(&specs, "GSHP Cooler");
        assert_eq!(
            cooler_params["number_of_speeds"].as_u64(),
            Some(2),
            "the matched cooler axis keeps its two speeds"
        );
        assert!(
            cooler_params.contains_key("cooling_capacity_ratio_stage_1"),
            "the cooler keeps its matched stage data"
        );

        let heater = heat_pump_heater_config(&specs);
        assert_eq!(heater.common.number_of_speeds, 1);
        assert_eq!(heater.common.heating_eir, Some(1.0 / 3.6));
        assert_eq!(heater.common.stage_heating_capacities_w, None);

        let cooler = heat_pump_cooler_config(&specs, "GSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 2);
        assert_eq!(
            cooler.common.heating_eir,
            Some(1.0 / 3.6),
            "the cooler builder also preserves the direct heating COP"
        );
        assert_eq!(
            cooler
                .common
                .stage_cooling_capacities_w
                .as_ref()
                .map(Vec::len),
            Some(2)
        );
    }

    /// An autosized COP-rated GSHP collapses the heater before sizing: the
    /// capacity-independent miss warning fires, the heater keeps one speed,
    /// and the post-autosize rebuild reproduces `1.0 / COP` with no stage
    /// table while the cooler rebuilds its two-speed stage table.
    #[test]
    fn autosized_cop_rated_gshp_rebuilds_collapsed_heater_and_two_speed_cooler() {
        let defaults = repo_defaults();
        let systems = gshp_of_cop_and_eer(3.6, 20.0)
            .replace("<HeatingCapacity>36000</HeatingCapacity>", "")
            .replace("<CoolingCapacity>36000</CoolingCapacity>", "");
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
            .expect("the autosized COP-rated GSHP resolves");

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let heater_spec = specs
            .iter()
            .find(|s| s.name == "GSHP Heater")
            .expect("GSHP Heater spec");
        assert_eq!(
            heater_spec.parameters["number_of_speeds"].as_u64(),
            Some(1),
            "the miss collapses the heater before sizing"
        );
        assert!(
            !heater_spec
                .parameters
                .contains_key("heating_capacity_ratio_stage_0"),
            "no fabricated stage ratios before sizing"
        );

        let rated_capacity_w = conv::power_btu_h_to_w(36_000.0);
        let mut heater_params = heater_spec.parameters.clone();
        heater_params.insert("heating_capacity_w".to_string(), json!(rated_capacity_w));
        let rebuilt_heater =
            rebuild_hvac_typed_config("GSHP Heater", &heater_params, &DuctDseParams::default())
                .expect("the autosized heater rebuilds");
        assert_eq!(rebuilt_heater.ochre_class, "GSHP Heater");
        let heater: HeatPumpHeaterConfig = rebuilt_heater.typed().expect("HeatPumpHeaterConfig");
        assert_eq!(heater.common.number_of_speeds, 1);
        assert_eq!(heater.common.heating_eir, Some(1.0 / 3.6));
        assert_eq!(heater.common.stage_heating_capacities_w, None);

        let cooler_spec = specs
            .iter()
            .find(|s| s.name == "GSHP Cooler")
            .expect("GSHP Cooler spec");
        assert_eq!(cooler_spec.parameters["number_of_speeds"].as_u64(), Some(2));
        let mut cooler_params = cooler_spec.parameters.clone();
        cooler_params.insert("cooling_capacity_w".to_string(), json!(rated_capacity_w));
        let rebuilt_cooler =
            rebuild_hvac_typed_config("GSHP Cooler", &cooler_params, &DuctDseParams::default())
                .expect("the autosized cooler rebuilds");
        assert_eq!(rebuilt_cooler.ochre_class, "GSHP Cooler");
        let cooler: HeatPumpCoolerConfig = rebuilt_cooler.typed().expect("HeatPumpCoolerConfig");
        assert_eq!(cooler.common.number_of_speeds, 2);
        assert_eq!(
            cooler
                .common
                .stage_cooling_capacities_w
                .as_ref()
                .map(Vec::len),
            Some(2)
        );
    }

    /// A two-speed central AC rated in EER finds no EER row (the CSV carries
    /// SEER for an air conditioner), so the lookup refuses rather than
    /// matching the EER value against a SEER row: one warning names SEER as
    /// available, and the axis collapses to one speed with no stage data.
    #[test]
    fn eer_on_two_speed_central_ac_is_never_matched_against_seer_rows() {
        let defaults = repo_defaults();
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(2));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("cooling_efficiency".to_string(), json!(12.0));
        params.insert("cooling_efficiency_units".to_string(), json!("EER"));

        let mut warnings: Vec<Warning> = Vec::new();
        let logs = crate::hpxml::test_support::captured_warnings(|| {
            apply_multispeed_cooling_parameters(
                &mut params,
                &defaults,
                "Air Conditioner",
                "CoolingSystem1",
                &mut warnings,
            )
            .expect("multi-speed resolution");
        });

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0].source, "hpxml".into());
        let message = &warnings[0].message;
        for fragment in ["Air Conditioner", "2 speeds", "EER", "12", "SEER"] {
            assert!(
                message.contains(fragment),
                "the warning must name '{fragment}': {message}"
            );
        }
        assert_eq!(params["number_of_speeds"].as_u64(), Some(1));
        assert!(
            !params.contains_key("cooling_capacity_w_stage_0"),
            "the 16.0 SEER row must not be selected for EER 12"
        );
        assert!(!params.contains_key("cooling_eir_stage_0"));
        assert!(
            logs.contains("WARN") && logs.contains(message),
            "the same kind miss must reach tracing: {logs}"
        );
    }

    /// Removing cross-kind fallback must not remove the established metric
    /// normalization: each converted rating still selects a same-kind row and
    /// emits its stage table without a substitution or miss warning.
    #[test]
    fn normalized_efficiency_metrics_select_same_kind_stage_tables() {
        let defaults = repo_defaults();
        let gshp = |heating: String, cooling: String| {
            heat_pump_systems("<CompressorType>two stage</CompressorType>")
                .replace("air-to-air", "ground-to-air")
                .replace(
                    "<AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>",
                    &heating,
                )
                .replace(
                    "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
                    &cooling,
                )
        };
        let rating = |units: &str, value: f64, axis: &str| {
            format!(
                "<Annual{axis}Efficiency><Units>{units}</Units><Value>{value}</Value></Annual{axis}Efficiency>"
            )
        };
        let hspf10 = rating("HSPF", 10.0, "Heating");
        let cases = [
            (
                "SEER2 on central AC",
                cooling_systems(
                    r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
                       <CoolingCapacity>24000</CoolingCapacity>
                       <CompressorType>two stage</CompressorType>
                       <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.2</Value></AnnualCoolingEfficiency>"#,
                ),
                "Air Conditioner",
                "cooling_capacity_ratio_stage",
            ),
            (
                "HSPF2 on GSHP heater",
                gshp(
                    rating("HSPF2", 8.5, "Heating"),
                    rating("EER", 20.0, "Cooling"),
                ),
                "GSHP Heater",
                "heating_capacity_ratio_stage",
            ),
            (
                // 19.0 EER2 canonicalizes to 20.0 EER (1/0.95), the exact
                // GSHP Cooler 2-speed anchor.
                "EER2 on GSHP cooler",
                gshp(hspf10.clone(), rating("EER2", 19.0, "Cooling")),
                "GSHP Cooler",
                "cooling_capacity_ratio_stage",
            ),
            (
                "cooling COP on GSHP cooler",
                gshp(
                    hspf10.clone(),
                    rating("COP", 20.0 / BTU_PER_HR_PER_W, "Cooling"),
                ),
                "GSHP Cooler",
                "cooling_capacity_ratio_stage",
            ),
            (
                "kW/ton on GSHP cooler",
                gshp(hspf10, rating("kW/ton", 0.6, "Cooling")),
                "GSHP Cooler",
                "cooling_capacity_ratio_stage",
            ),
        ];

        for (label, systems, equipment_name, stage_prefix) in cases {
            let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
                .unwrap_or_else(|err| panic!("{label} must resolve: {err}"));
            assert!(
                warnings.is_empty(),
                "{label} must match exactly: {warnings:?}"
            );
            let params = spec_params(&specs, equipment_name);
            assert_eq!(params["number_of_speeds"].as_u64(), Some(2), "{label}");
            assert!(
                params.contains_key(&format!("{stage_prefix}_1")),
                "{label} must emit both same-kind stages"
            );
        }
    }

    /// A store with no multi-speed rows at all (the synthetic empty store)
    /// leaves the HPXML-derived speed standing: there is no table to refuse,
    /// so the axis is not collapsed and no stage data is fabricated.
    #[test]
    fn empty_defaults_store_leaves_the_inferred_speed_standing() {
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(2));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_seer".to_string(), json!(16.0));

        let mut warnings: Vec<Warning> = Vec::new();
        apply_multispeed_cooling_parameters(
            &mut params,
            &DefaultsStore::empty(),
            "Air Conditioner",
            "CoolingSystem1",
            &mut warnings,
        )
        .expect("multi-speed resolution");

        assert_eq!(
            warnings.len(),
            1,
            "the miss is still reported: {warnings:?}"
        );
        assert_eq!(
            params["number_of_speeds"].as_u64(),
            Some(2),
            "an empty store has no table to refuse, so the inferred speed stands"
        );
        assert!(!params.contains_key("cooling_capacity_w_stage_0"));
    }

    /// A non-mini-split heat-pump family the CSV does not cover at all (a
    /// water-loop heat pump) still collapses on the miss: a loaded store with
    /// no multi-speed row for the unit cannot run it multi-speed, so both
    /// axes fall back to one speed rather than initializing without stages.
    #[test]
    fn uncovered_heat_pump_family_collapses_on_a_loaded_store() {
        let defaults = repo_defaults();
        let systems = heat_pump_systems("")
            .replace("air-to-air", "water-loop-to-air")
            .replace("HSPF</Units><Value>8.5", "COP</Units><Value>4.4")
            .replace("SEER</Units><Value>16.0", "EER</Units><Value>16.6");
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
            .expect("the water-loop heat pump resolves");

        assert_eq!(
            warnings.len(),
            2,
            "both uncovered axes report a miss: {warnings:?}"
        );
        let heater = heat_pump_heater_config(&specs);
        assert_eq!(heater.common.number_of_speeds, 1);
        assert_eq!(heater.common.heating_eir, Some(1.0 / 4.4));
        let cooler = heat_pump_cooler_config(&specs, "WSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 1);
    }

    /// A multi-speed CSPF unit with no native stage table and no applicable
    /// ductless bridge fails closed rather than warning and collapsing: a
    /// fabricated single-speed axis would silently discard the ISO 16358-1
    /// rating.
    #[test]
    fn cspf_multispeed_without_a_native_row_fails_closed() {
        let defaults = repo_defaults();
        for equipment_name in ["Air Conditioner", "ASHP Cooler"] {
            let mut params = Map::new();
            params.insert("number_of_speeds".to_string(), json!(2));
            params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
            params.insert("cooling_efficiency".to_string(), json!(16.0));
            params.insert("cooling_efficiency_units".to_string(), json!("CSPF"));

            let mut warnings: Vec<Warning> = Vec::new();
            let err = match apply_multispeed_cooling_parameters(
                &mut params,
                &defaults,
                equipment_name,
                "CoolingSystem1",
                &mut warnings,
            ) {
                Ok(()) => panic!("a two-speed {equipment_name} CSPF unit must fail closed"),
                Err(err) => err,
            };
            match err {
                HpxmlError::MissingRatedPointData { system, reason } => {
                    assert_eq!(system, format!("{equipment_name} `CoolingSystem1`"));
                    assert!(reason.contains("2-speed"), "{reason}");
                    assert!(reason.contains("CSPF"), "{reason}");
                }
                other => panic!("expected MissingRatedPointData, got {other}"),
            }
            assert!(
                warnings.is_empty(),
                "a fail-closed refusal is an error, not a warning: {warnings:?}"
            );
            assert!(
                !params.contains_key("cooling_capacity_w_stage_0"),
                "no stage data may be fabricated"
            );
        }
    }

    /// Replace a heat-pump template's cooling `SEER` rating with `CSPF`.
    fn cspf_cooling(systems: String, cspf: f64) -> String {
        systems.replace(
            "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
            &format!(
                "<AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>"
            ),
        )
    }

    /// A fixed-speed room air conditioner rated in CSPF resolves analytically:
    /// the ISO 16358-1 Clause 6.4 conversion gives `EIR = alpha / CSPF`, and
    /// the Clause 6.4.4 cycling coefficient rides `plf_cd` without touching the
    /// Winkler startup ramp.
    #[test]
    fn cspf_fixed_speed_room_ac_resolves_analytically_with_iso_plf_cd() {
        let cspf = 5.5_f64;
        let systems = cooling_systems(&format!(
            "<CoolingSystemType>room air conditioner</CoolingSystemType>\
             <CoolingCapacity>12000</CoolingCapacity>\
             <AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>"
        ));
        let (specs, warnings) =
            resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                .expect("the CSPF room AC resolves");
        assert!(warnings.is_empty(), "{warnings:?}");

        let params = spec_params(&specs, "Room AC");
        assert_eq!(params["number_of_speeds"].as_u64(), Some(1));
        assert_eq!(params["cooling_efficiency_units"].as_str(), Some("CSPF"));
        assert_eq!(params["cooling_efficiency"].as_f64(), Some(cspf));
        assert_eq!(params["plf_cd"].as_f64(), Some(ISO16358_FSD_CD));

        let cfg: RoomAcConfig = specs
            .iter()
            .find(|spec| spec.name == "Room AC")
            .and_then(|spec| spec.typed_config.as_ref())
            .expect("the room AC spec carries a typed config")
            .typed()
            .expect("RoomAcConfig");
        assert_eq!(cfg.plf_cd, Some(ISO16358_FSD_CD));
        assert_eq!(cfg.derived_plf_cd(), Some(ISO16358_FSD_CD));
        let expected_eir = hares_physics::hvac_ratings::iso16358_fsd_cspf_to_eir_35(cspf);
        assert!(
            (cfg.eir - expected_eir).abs() < 1e-12,
            "EIR {} must equal alpha / CSPF {expected_eir}",
            cfg.eir
        );
        // The ISO cycling coefficient and the Winkler startup ramp are
        // independent: only `plf_cd` carries 0.25.
        assert_ne!(cfg.startup_cd, Some(ISO16358_FSD_CD));
    }

    /// A coexisting SEER or explicit EER remains the effective rating regardless
    /// of document order; CSPF must not attach its fixed-speed PLF to it.
    #[test]
    fn cspf_does_not_override_preferred_cooling_ratings() {
        for (units, value) in [("SEER", 16.0), ("EER", 12.0)] {
            for preferred_first in [false, true] {
                let cspf = "<AnnualCoolingEfficiency><Units>CSPF</Units><Value>5.5</Value></AnnualCoolingEfficiency>";
                let preferred = format!(
                    "<AnnualCoolingEfficiency><Units>{units}</Units><Value>{value}</Value></AnnualCoolingEfficiency>"
                );
                let ratings = if preferred_first {
                    format!("{preferred}{cspf}")
                } else {
                    format!("{cspf}{preferred}")
                };
                let systems = cooling_systems(&format!(
                    "<CoolingSystemType>central air conditioner</CoolingSystemType>\
                     <CoolingCapacity>36000</CoolingCapacity>\
                     <CompressorType>single stage</CompressorType>{ratings}"
                ));
                let (specs, warnings) =
                    resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                        .expect("a system with preferred SEER or EER resolves");
                assert!(warnings.is_empty(), "{warnings:?}");
                let params = spec_params(&specs, "Air Conditioner");
                assert_eq!(
                    params["cooling_efficiency_units"].as_str(),
                    Some(units),
                    "preferred_first={preferred_first}"
                );
                assert_eq!(params.get("plf_cd").and_then(Value::as_f64), None);
                let cfg: CentralAirConditionerConfig = specs[0]
                    .typed_config
                    .as_ref()
                    .expect("typed config")
                    .typed()
                    .expect("CentralAirConditionerConfig");
                assert_eq!(cfg.plf_cd, None);
                assert!((cfg.eir - BTU_PER_HR_PER_W / value).abs() < 1e-12);
            }
        }
    }

    /// A room AC cannot substitute SEER for its supported ratings. When CSPF
    /// supplies the EIR alongside an inapplicable SEER entry, the CSPF remains
    /// the effective rating and retains its ISO cycling coefficient.
    #[test]
    fn cspf_room_ac_keeps_iso_plf_when_seer_is_also_present() {
        let cspf = 5.5_f64;
        for cspf_first in [false, true] {
            let seer = "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>";
            let cspf_rating = format!(
                "<AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>"
            );
            let ratings = if cspf_first {
                format!("{cspf_rating}{seer}")
            } else {
                format!("{seer}{cspf_rating}")
            };
            let systems = cooling_systems(&format!(
                "<CoolingSystemType>room air conditioner</CoolingSystemType>\
                 <CoolingCapacity>12000</CoolingCapacity>{ratings}"
            ));
            let (specs, warnings) =
                resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                    .expect("the supported CSPF rating resolves the room AC");
            assert!(warnings.is_empty(), "cspf_first={cspf_first}: {warnings:?}");

            let params = spec_params(&specs, "Room AC");
            assert_eq!(params["cooling_efficiency_units"].as_str(), Some("CSPF"));
            let cfg: RoomAcConfig = specs[0]
                .typed_config
                .as_ref()
                .expect("typed config")
                .typed()
                .expect("RoomAcConfig");
            let expected_eir = hares_physics::hvac_ratings::iso16358_fsd_cspf_to_eir_35(cspf);
            assert!((cfg.eir - expected_eir).abs() < 1e-12);
            assert_eq!(
                cfg.plf_cd,
                Some(ISO16358_FSD_CD),
                "the CSPF-backed EIR must retain ISO C_D when SEER is also present"
            );
        }
    }

    /// An inapplicable SEER entry must not drive a room AC's speed inference
    /// or stage lookup when a supported EER rating is also present.
    #[test]
    fn room_ac_seer_does_not_drive_speed_or_stage_resolution() {
        for seer_first in [false, true] {
            let seer = "<AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>";
            let eer = "<AnnualCoolingEfficiency><Units>EER</Units><Value>12.0</Value></AnnualCoolingEfficiency>";
            let ratings = if seer_first {
                format!("{seer}{eer}")
            } else {
                format!("{eer}{seer}")
            };
            let systems = cooling_systems(&format!(
                "<CoolingSystemType>room air conditioner</CoolingSystemType>\
                 <CoolingCapacity>12000</CoolingCapacity>{ratings}"
            ));
            let (specs, warnings) =
                resolve_systems_with_defaults_and_warnings(&systems, &repo_defaults())
                    .expect("the supported EER rating resolves the room AC");

            assert!(warnings.is_empty(), "seer_first={seer_first}: {warnings:?}");
            let params = spec_params(&specs, "Room AC");
            assert_eq!(params["number_of_speeds"].as_u64(), Some(1));
            assert_eq!(params["cooling_efficiency_units"].as_str(), Some("EER"));
            let cfg: RoomAcConfig = specs[0]
                .typed_config
                .as_ref()
                .expect("typed config")
                .typed()
                .expect("RoomAcConfig");
            assert!((cfg.eir - BTU_PER_HR_PER_W / 12.0).abs() < 1e-12);
        }
    }

    /// A ducted central air conditioner or air-to-air heat pump rated only in
    /// CSPF without a declared compressor type is refused: CSPF carries no
    /// speed inference for ducted equipment.
    #[test]
    fn cspf_ducted_systems_without_compressor_type_fail_closed() {
        let central = cspf_cooling(
            cooling_systems(
                "<CoolingSystemType>central air conditioner</CoolingSystemType>\
                 <CoolingCapacity>36000</CoolingCapacity>\
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
            ),
            5.0,
        );
        for systems in [
            central,
            cspf_cooling(heat_pump_of_type("air-to-air", ""), 5.0),
        ] {
            let err = resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                .expect_err("a ducted CSPF unit without CompressorType must fail closed");
            assert!(
                matches!(
                    &err,
                    HpxmlError::MissingField {
                        path: "CompressorType",
                        ..
                    }
                ),
                "{err}"
            );
        }
    }

    /// Fixed-speed air-cooled CSPF units on every supported air-cooled class
    /// resolve analytically with `plf_cd = 0.25`.
    #[test]
    fn cspf_fixed_speed_ducted_ac_and_heat_pump_coolers_resolve_analytically() {
        let cspf = 6.0_f64;
        let expected_eir = hares_physics::hvac_ratings::iso16358_fsd_cspf_to_eir_35(cspf);

        let ac_systems = cspf_cooling(
            cooling_systems(
                "<CoolingSystemType>central air conditioner</CoolingSystemType>\
                 <CoolingCapacity>36000</CoolingCapacity>\
                 <CompressorType>single stage</CompressorType>\
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
            ),
            cspf,
        );
        let (ac_specs, ac_warnings) =
            resolve_systems_with_defaults_and_warnings(&ac_systems, &DefaultsStore::empty())
                .expect("the single-stage CSPF central AC resolves");
        assert!(ac_warnings.is_empty(), "{ac_warnings:?}");
        let ac: CentralAirConditionerConfig = ac_specs[0]
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("CentralAirConditionerConfig");
        assert_eq!(ac.plf_cd, Some(ISO16358_FSD_CD));
        assert_eq!(ac.derived_plf_cd(), Some(ISO16358_FSD_CD));
        assert!((ac.eir - expected_eir).abs() < 1e-12);
        // The Winkler startup ramp Cd uses the Clause 6.4 rated EER (>= 13),
        // not the raw dimensionless CSPF (which would land in the low bucket).
        assert_eq!(ac.startup_cd, Some(0.07));

        for (heat_pump_type, cooler_name) in
            [("air-to-air", "ASHP Cooler"), ("mini-split", "MSHP Cooler")]
        {
            let systems = cspf_cooling(
                heat_pump_of_type(
                    heat_pump_type,
                    "<CompressorType>single stage</CompressorType>",
                ),
                cspf,
            );
            let (specs, warnings) =
                resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                    .unwrap_or_else(|err| panic!("the single-stage {cooler_name} resolves: {err}"));
            // A one-speed MSHP cooler borrows the ASHP `Single_1` curve and
            // reports the substitution once; an ASHP cooler keeps its own
            // single-stage family silently.
            if cooler_name == "MSHP Cooler" {
                assert_eq!(warnings.len(), 1, "{cooler_name}: {warnings:?}");
                assert!(
                    warnings[0].message.contains("ASHP Cooler Single_1"),
                    "{cooler_name}: {}",
                    warnings[0].message
                );
            } else {
                assert!(warnings.is_empty(), "{cooler_name}: {warnings:?}");
            }
            let cooler = heat_pump_cooler_config(&specs, cooler_name);
            assert_eq!(cooler.common.number_of_speeds, 1);
            assert_eq!(cooler.common.plf_cd, Some(ISO16358_FSD_CD));
            let eir = cooler.common.cooling_eir.expect("cooling EIR");
            assert!(
                (eir - expected_eir).abs() < 1e-12,
                "{cooler_name} EIR {eir}"
            );
        }
    }

    /// Ground-source and water-source heat pumps are outside the ISO 16358-1
    /// air-cooled scope: a CSPF cooler rating fails closed even when a
    /// compressor type is declared.
    #[test]
    fn cspf_ground_and_water_source_heat_pumps_fail_closed() {
        for (heat_pump_type, cooler_name) in [
            ("ground-to-air", "GSHP Cooler"),
            ("water-to-air", "WSHP Cooler"),
        ] {
            for extra in [
                "",
                "<CompressorType>single stage</CompressorType>",
                "<CompressorType>two stage</CompressorType>",
            ] {
                let systems = cspf_cooling(heat_pump_of_type(heat_pump_type, extra), 5.0);
                let err =
                    resolve_systems_with_defaults_and_warnings(&systems, &DefaultsStore::empty())
                        .expect_err("an out-of-scope CSPF heat pump must fail closed");
                assert!(
                    matches!(err, HpxmlError::MissingRatedPointData { .. }),
                    "{cooler_name}: {err}"
                );
            }
        }
    }

    /// A four-speed ductless mini-split cooler bridges through the scoped Park
    /// et al. (2020) Table B1 fit inside the market envelope, emitting exactly
    /// one consolidated warning and feeding the bridged U.S. SEER to the gated
    /// MSHP SEER transform.
    #[test]
    fn cspf_four_speed_mini_split_bridges_park_inside_the_envelope() {
        let cspf = 6.0_f64;
        let systems = cspf_cooling(heat_pump_of_type("mini-split", ""), cspf);
        let defaults = repo_defaults();
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
            .expect("the four-speed CSPF mini-split bridges");

        assert_eq!(
            warnings.len(),
            1,
            "exactly one consolidated warning: {warnings:?}"
        );
        let message = &warnings[0].message;
        for fragment in ["Park", "Table B1", "market-screening", "native CSPF"] {
            assert!(
                message.contains(fragment),
                "the warning must name '{fragment}': {message}"
            );
        }
        for sigmoid_only_statistic in ["p < 0.001", "SE = 0.066"] {
            assert!(
                !message.contains(sigmoid_only_statistic),
                "the linear bridge must not claim '{sigmoid_only_statistic}': {message}"
            );
        }

        let cooler = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 4);
        assert_eq!(
            cooler.common.plf_cd, None,
            "a variable-speed bridge keeps the speed-mode PLF"
        );
        let stage_caps = cooler
            .common
            .stage_cooling_capacities_w
            .as_ref()
            .expect("the bridged 4-speed stage table");
        let stage_shrs = cooler.stage_shrs.as_ref().expect("the bridged stage SHRs");
        assert_eq!(stage_caps.len(), 4);
        assert_eq!(stage_shrs.len(), 4);

        // Derive every stage from the bridged Btu/Wh SEER. Checking only the
        // top capacity would also pass if the transform received raw CSPF.
        let seer_ip = canonicalize_cspf_ductless_vsd(cspf).value;
        let seer_row = defaults
            .resolve_hvac_multispeed(MultispeedQuery {
                equipment_name: "MSHP Cooler",
                kind: HvacRatingKind::Seer,
                value: seer_ip,
                speeds: 4,
            })
            .expect("the SEER family used by the bridge");
        let expected_caps =
            scale_mshp_cooler_capacity_ratios_for_seer(seer_ip, &seer_row.row.capacity_ratios);
        let expected_shrs = scale_mshp_cooler_shrs_for_seer(seer_ip, &seer_row.row.shrs);
        let rated_capacity_w = conv::power_btu_h_to_w(36_000.0);
        for stage in 0..4 {
            assert!(
                (stage_caps[stage] - rated_capacity_w * expected_caps[stage]).abs() < 1e-6,
                "stage {stage} capacity must use bridged SEER {seer_ip}, got {}",
                stage_caps[stage]
            );
            assert!(
                (stage_shrs[stage] - expected_shrs[stage]).abs() < 1e-12,
                "stage {stage} SHR must use bridged SEER {seer_ip}, got {}",
                stage_shrs[stage]
            );
        }
    }

    /// A bridged U.S. SEER outside the Park et al. (2020) Table 4 market
    /// envelope fails closed rather than fabricating a stage table.
    #[test]
    fn cspf_four_speed_mini_split_outside_the_envelope_fails_closed() {
        let systems = cspf_cooling(heat_pump_of_type("mini-split", ""), 20.0);
        let err = resolve_systems_with_defaults_and_warnings(&systems, &repo_defaults())
            .expect_err("an out-of-envelope CSPF mini-split must fail closed");
        assert!(
            matches!(err, HpxmlError::MissingRatedPointData { .. }),
            "{err}"
        );
    }

    /// The Table 4 market envelope is inclusive at both ends. Values whose
    /// bridged SEER is exactly 4.10 or 12.31 Wh/Wh remain eligible.
    #[test]
    fn cspf_park_bridge_accepts_both_market_envelope_boundaries() {
        for (cspf, expected_seer_si) in [
            (4.030_798_845_043_311, PARK_2020_MARKET_ENVELOPE_MIN_SEER_SI),
            (
                11.932_627_526_467_758,
                PARK_2020_MARKET_ENVELOPE_MAX_SEER_SI,
            ),
        ] {
            assert_eq!(
                park_2020_ductless_vsd_cspf_to_seer_si(cspf),
                expected_seer_si
            );
            assert!(
                matches!(
                    resolve_cspf_multispeed(
                        &repo_defaults(),
                        "MSHP Cooler",
                        "CoolingSystem1",
                        4,
                        cspf
                    ),
                    Ok(CspfResolution::ParkBridge { .. })
                ),
                "CSPF {cspf} at the {expected_seer_si} Wh/Wh boundary must bridge"
            );
        }
    }

    /// Room AC remains scalar even if custom defaults contain a multi-speed
    /// family; accepting the rows would silently discard their stages.
    #[test]
    fn multi_speed_room_ac_fails_closed_with_native_rows() {
        for (kind, value) in [(HvacRatingKind::Cspf, 5.0), (HvacRatingKind::Eer, 12.0)] {
            let store = DefaultsStore::from_multispeed_rows(vec![multispeed_row(
                "Room AC",
                kind,
                value,
                &[0.6, 1.0],
            )]);
            let systems = cooling_systems(&format!(
                "<CoolingSystemType>room air conditioner</CoolingSystemType>\
                 <CoolingCapacity>12000</CoolingCapacity>\
                 <CompressorType>two stage</CompressorType>\
                 <AnnualCoolingEfficiency><Units>{}</Units><Value>{value}</Value></AnnualCoolingEfficiency>",
                kind.unit_label()
            ));
            let err = resolve_systems_with_defaults_and_warnings(&systems, &store)
                .expect_err("a multi-speed Room AC must fail closed");
            assert!(
                matches!(err, HpxmlError::MissingRatedPointData { .. }),
                "{}: {err}",
                kind.unit_label()
            );
        }
    }

    /// A high-EER Room AC remains scalar instead of entering the central
    /// equipment's efficiency-threshold speed inference and native lookup.
    #[test]
    fn high_eer_room_ac_stays_scalar_without_a_stage_lookup() {
        let store = DefaultsStore::from_multispeed_rows(vec![multispeed_row(
            "Room AC",
            HvacRatingKind::Eer,
            20.0,
            &[0.6, 1.0],
        )]);
        let systems = cooling_systems(
            "<CoolingSystemType>room air conditioner</CoolingSystemType>\
             <CoolingCapacity>12000</CoolingCapacity>\
             <AnnualCoolingEfficiency><Units>EER</Units><Value>20.0</Value></AnnualCoolingEfficiency>",
        );
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &store)
            .expect("a high-EER Room AC resolves analytically at one speed");
        assert!(warnings.is_empty(), "{warnings:?}");
        let params = spec_params(&specs, "Room AC");
        assert_eq!(params["number_of_speeds"].as_u64(), Some(1));
        assert!(!params.contains_key("cooling_eir_stage_0"));
        let cfg: RoomAcConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("RoomAcConfig");
        assert!((cfg.eir - BTU_PER_HR_PER_W / 20.0).abs() < 1e-12);
    }

    /// A two-stage mini-split rated in CSPF has no native stage table and no
    /// applicable bridge: it fails closed.
    #[test]
    fn cspf_two_speed_mini_split_without_native_rows_fails_closed() {
        let systems = cspf_cooling(
            heat_pump_of_type("mini-split", "<CompressorType>two stage</CompressorType>"),
            5.0,
        );
        let err = resolve_systems_with_defaults_and_warnings(&systems, &repo_defaults())
            .expect_err("a two-stage CSPF mini-split must fail closed");
        assert!(
            matches!(err, HpxmlError::MissingRatedPointData { .. }),
            "{err}"
        );
    }

    fn multispeed_row(
        equipment_name: &str,
        kind: HvacRatingKind,
        value: f64,
        capacity_ratios: &[f64],
    ) -> crate::defaults::HvacMultispeedParameters {
        let speeds = capacity_ratios.len();
        crate::defaults::HvacMultispeedParameters {
            hvac_name: equipment_name.to_string(),
            efficiency_kind: kind,
            efficiency_value: value,
            number_of_speeds: speeds,
            capacity_ratios: capacity_ratios.to_vec(),
            airflow_ratios: vec![1.0; speeds],
            cops: vec![5.0; speeds],
            shrs: vec![0.8; speeds],
        }
    }

    /// Native multi-speed CSPF tables are the supported path for equipment
    /// outside the analytical air-cooled fixed-speed conversion. The early
    /// speed/scope gate must not reject these rows before the store sees them.
    #[test]
    fn cspf_native_multispeed_rows_resolve_for_ground_and_water_source_coolers() {
        for (heat_pump_type, cooler_name) in [
            ("ground-to-air", "GSHP Cooler"),
            ("water-to-air", "WSHP Cooler"),
        ] {
            let store = DefaultsStore::from_multispeed_rows(vec![multispeed_row(
                cooler_name,
                HvacRatingKind::Cspf,
                5.0,
                &[0.6, 1.0],
            )]);
            let systems = cspf_cooling(
                heat_pump_of_type(heat_pump_type, "<CompressorType>two stage</CompressorType>"),
                5.0,
            );
            let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &store)
                .unwrap_or_else(|err| {
                    panic!("native two-stage {cooler_name} CSPF rows must resolve: {err}")
                });
            assert!(
                !warnings
                    .iter()
                    .any(|warning| warning.message.contains(cooler_name)),
                "the native cooling lookup must not warn: {warnings:?}"
            );
            let cooler = heat_pump_cooler_config(&specs, cooler_name);
            assert_eq!(cooler.common.number_of_speeds, 2);
            assert_eq!(cooler.common.plf_cd, None);
            assert_eq!(
                cooler.common.stage_cooling_eirs.as_deref(),
                Some(&[0.2, 0.2][..])
            );
        }
    }

    /// A malformed native CSPF interpolation is a data error, not a lookup
    /// miss. Falling through to the SEER bridge would hide the broken custom
    /// table and silently simulate a different rating.
    #[test]
    fn incompatible_native_cspf_brackets_do_not_fall_back_to_seer() {
        let cspf = 5.5;
        let seer_ip = canonicalize_cspf_ductless_vsd(cspf).value;
        let store = DefaultsStore::from_multispeed_rows(vec![
            multispeed_row(
                "MSHP Cooler",
                HvacRatingKind::Cspf,
                5.0,
                &[0.4, 0.6, 0.8, 1.2],
            ),
            multispeed_row(
                "MSHP Cooler",
                HvacRatingKind::Cspf,
                6.0,
                &[0.5, 0.7, 0.9, 1.2],
            ),
            multispeed_row(
                "MSHP Cooler",
                HvacRatingKind::Seer,
                seer_ip,
                &[0.4, 0.6, 0.8, 1.2],
            ),
        ]);
        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("cooling_efficiency".to_string(), json!(cspf));
        params.insert("cooling_efficiency_units".to_string(), json!("CSPF"));
        let mut warnings = Vec::new();

        let err = apply_multispeed_cooling_parameters(
            &mut params,
            &store,
            "MSHP Cooler",
            "CoolingSystem1",
            &mut warnings,
        )
        .expect_err("incompatible native CSPF brackets must fail closed");
        assert!(
            matches!(
                &err,
                HpxmlError::MissingRatedPointData { reason, .. }
                    if reason.contains("interpolation brackets")
            ),
            "the error must retain the native table failure: {err}"
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!params.contains_key("cooling_capacity_ratio_stage_0"));
    }

    /// A malformed SEER family reached by the Park bridge retains the bracket
    /// failure instead of collapsing it into a generic unsupported-rating error.
    #[test]
    fn incompatible_park_seer_brackets_retain_the_native_failure() {
        let store = DefaultsStore::from_multispeed_rows(vec![
            multispeed_row(
                "MSHP Cooler",
                HvacRatingKind::Seer,
                15.0,
                &[0.4, 0.6, 0.8, 1.2],
            ),
            multispeed_row(
                "MSHP Cooler",
                HvacRatingKind::Seer,
                20.0,
                &[0.5, 0.7, 0.9, 1.2],
            ),
        ]);
        let err = match resolve_cspf_multispeed(&store, "MSHP Cooler", "CoolingSystem1", 4, 5.5) {
            Ok(_) => panic!("incompatible SEER brackets must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(
                &err,
                HpxmlError::MissingRatedPointData { reason, .. }
                    if reason.contains("interpolation brackets")
            ),
            "the error must retain the SEER table failure: {err}"
        );
    }

    /// Native `CSPF` rows resolve silently and are emitted verbatim: the MSHP
    /// SEER SHR/capacity scaling is gated on a declared `SEER` match and must
    /// not touch a `CSPF` lookup.
    #[test]
    fn cspf_native_multispeed_rows_resolve_silently_without_seer_scaling() {
        use crate::defaults::HvacMultispeedParameters;
        let caps = [0.48889, 0.66667, 0.84444, 1.2];
        let shrs = [0.86256, 0.7987, 0.76, 0.70255];
        let cops = [5.0, 4.6, 4.2, 3.8];
        let store = DefaultsStore::from_multispeed_rows(vec![HvacMultispeedParameters {
            hvac_name: "MSHP Cooler".to_string(),
            efficiency_kind: HvacRatingKind::Cspf,
            efficiency_value: 5.0,
            number_of_speeds: 4,
            capacity_ratios: caps.to_vec(),
            airflow_ratios: vec![1.0; 4],
            cops: cops.to_vec(),
            shrs: shrs.to_vec(),
        }]);

        let mut params = Map::new();
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("cooling_efficiency".to_string(), json!(5.0));
        params.insert("cooling_efficiency_units".to_string(), json!("CSPF"));
        let mut warnings: Vec<Warning> = Vec::new();
        apply_multispeed_cooling_parameters(
            &mut params,
            &store,
            "MSHP Cooler",
            "CoolingSystem1",
            &mut warnings,
        )
        .expect("native CSPF rows resolve");
        assert!(
            warnings.is_empty(),
            "native CSPF rows are silent: {warnings:?}"
        );
        for stage in 0..4 {
            let cap = params[&format!("cooling_capacity_ratio_stage_{stage}")]
                .as_f64()
                .expect("stage capacity ratio");
            assert!(
                (cap - caps[stage]).abs() < 1e-12,
                "stage {stage} capacity must be emitted verbatim, got {cap}"
            );
            let shr = params[&format!("shr_{stage}")].as_f64().expect("stage SHR");
            assert!(
                (shr - shrs[stage]).abs() < 1e-12,
                "stage {stage} SHR must not be SEER-scaled, got {shr}"
            );
            let eir = params[&format!("cooling_eir_stage_{stage}")]
                .as_f64()
                .expect("stage EIR");
            assert!((eir - 1.0 / cops[stage]).abs() < 1e-12);
        }
    }

    fn assert_cspf_autosize_rebuild_matches_direct(
        systems: &str,
        defaults: &DefaultsStore,
        equipment_name: &str,
        capacity_element: &str,
    ) {
        let (direct_specs, _) = resolve_systems_with_defaults_and_warnings(systems, defaults)
            .unwrap_or_else(|err| panic!("sized {equipment_name} must resolve: {err}"));
        let direct = direct_specs
            .iter()
            .find(|spec| spec.name == equipment_name)
            .expect("the direct cooler spec");
        let direct_typed = direct
            .typed_config
            .clone()
            .expect("the sized config is typed");
        let capacity_w = direct.parameters["cooling_capacity_w"]
            .as_f64()
            .expect("the direct capacity");

        let autosized_systems = systems.replace(capacity_element, "");
        let (autosized_specs, _) =
            resolve_systems_with_defaults_and_warnings(&autosized_systems, defaults)
                .unwrap_or_else(|err| panic!("autosized {equipment_name} must resolve: {err}"));
        let mut params = spec_params(&autosized_specs, equipment_name).clone();
        assert!(
            params.contains_key("autosize_cooling"),
            "{equipment_name} must defer its missing capacity"
        );
        params.insert("cooling_capacity_w".to_string(), json!(capacity_w));

        let rebuilt = rebuild_hvac_typed_config(equipment_name, &params, &DuctDseParams::default())
            .unwrap_or_else(|err| panic!("{equipment_name} must rebuild: {err}"));
        assert_eq!(
            rebuilt, direct_typed,
            "{equipment_name} changed across the autosize rebuild"
        );
    }

    /// Every supported fixed-speed CSPF cooler reproduces its complete typed
    /// config, including `plf_cd`, when autosizing supplies the capacity and
    /// the post-autosize rebuild runs.
    #[test]
    fn cspf_fixed_speed_configs_survive_the_autosize_rebuild() {
        let cspf = 5.5_f64;
        let room = cooling_systems(&format!(
            "<CoolingSystemType>room air conditioner</CoolingSystemType>\
             <CoolingCapacity>12000</CoolingCapacity>\
             <AnnualCoolingEfficiency><Units>CSPF</Units><Value>{cspf}</Value></AnnualCoolingEfficiency>"
        ));
        let central = cspf_cooling(
            cooling_systems(
                "<CoolingSystemType>central air conditioner</CoolingSystemType>\
                 <CoolingCapacity>36000</CoolingCapacity>\
                 <CompressorType>single stage</CompressorType>\
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
            ),
            cspf,
        );
        let cases = [
            (room, "Room AC", "<CoolingCapacity>12000</CoolingCapacity>"),
            (
                central,
                "Air Conditioner",
                "<CoolingCapacity>36000</CoolingCapacity>",
            ),
            (
                cspf_cooling(
                    heat_pump_of_type(
                        "air-to-air",
                        "<CompressorType>single stage</CompressorType>",
                    ),
                    cspf,
                ),
                "ASHP Cooler",
                "<CoolingCapacity>36000.0</CoolingCapacity>",
            ),
            (
                cspf_cooling(
                    heat_pump_of_type(
                        "mini-split",
                        "<CompressorType>single stage</CompressorType>",
                    ),
                    cspf,
                ),
                "MSHP Cooler",
                "<CoolingCapacity>36000.0</CoolingCapacity>",
            ),
        ];

        for (systems, equipment_name, capacity_element) in cases {
            assert_cspf_autosize_rebuild_matches_direct(
                &systems,
                &DefaultsStore::empty(),
                equipment_name,
                capacity_element,
            );
        }
    }

    /// Native and Park-bridged multi-speed CSPF paths both retain their
    /// resolved stage tables when the capacity arrives only at the rebuild.
    #[test]
    fn cspf_multispeed_stage_tables_survive_the_autosize_rebuild() {
        let native_store = DefaultsStore::from_multispeed_rows(vec![multispeed_row(
            "Air Conditioner",
            HvacRatingKind::Cspf,
            5.0,
            &[0.6, 1.0],
        )]);
        let native = cspf_cooling(
            cooling_systems(
                "<CoolingSystemType>central air conditioner</CoolingSystemType>\
                 <CoolingCapacity>36000</CoolingCapacity>\
                 <CompressorType>two stage</CompressorType>\
                 <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>",
            ),
            5.0,
        );
        assert_cspf_autosize_rebuild_matches_direct(
            &native,
            &native_store,
            "Air Conditioner",
            "<CoolingCapacity>36000</CoolingCapacity>",
        );

        let bridged = cspf_cooling(heat_pump_of_type("mini-split", ""), 6.0);
        assert_cspf_autosize_rebuild_matches_direct(
            &bridged,
            &repo_defaults(),
            "MSHP Cooler",
            "<CoolingCapacity>36000.0</CoolingCapacity>",
        );
    }

    /// A mini-split heater rated in COP has no MSHP Heater row (the CSV
    /// carries HSPF), so the miss warns but keeps the axis on its existing
    /// four-stage default table rather than collapsing to one speed.
    #[test]
    fn mini_split_heater_kind_miss_warns_without_collapsing_the_axis() {
        let defaults = repo_defaults();
        let systems = mini_split_of("COP", 5.0, "SEER", 16.0);
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
            .expect("the COP-rated mini-split resolves");

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = &warnings[0].message;
        for fragment in ["MSHP Heater", "4 speeds", "COP", "5", "HSPF"] {
            assert!(
                message.contains(fragment),
                "the warning must name '{fragment}': {message}"
            );
        }

        let heater_params = spec_params(&specs, "MSHP Heater");
        assert_eq!(
            heater_params["number_of_speeds"].as_u64(),
            Some(4),
            "a mini-split keeps its four-stage fallback on a kind miss"
        );
        assert!(!heater_params.contains_key("heating_capacity_ratio_stage_0"));
        let heater = heat_pump_heater_config(&specs);
        assert_eq!(heater.common.number_of_speeds, 4);
        assert_eq!(heater.common.stage_heating_capacities_w, None);
        assert_eq!(heater.common.heating_eir, Some(1.0 / 5.0));
    }

    /// A mini-split cooler rated in EER has no MSHP Cooler row (the CSV
    /// carries SEER), so the miss warns but keeps the axis on its existing
    /// four-speed variable-speed fallback rather than collapsing to one speed.
    #[test]
    fn mini_split_cooler_kind_miss_warns_without_collapsing_the_axis() {
        let defaults = repo_defaults();
        let systems = mini_split_of("HSPF", 9.5, "EER", 16.6);
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(&systems, &defaults)
            .expect("the EER-rated mini-split resolves");

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let message = &warnings[0].message;
        for fragment in ["MSHP Cooler", "4 speeds", "EER", "16.6", "SEER"] {
            assert!(
                message.contains(fragment),
                "the warning must name '{fragment}': {message}"
            );
        }

        let cooler_params = spec_params(&specs, "MSHP Cooler");
        assert_eq!(
            cooler_params["number_of_speeds"].as_u64(),
            Some(4),
            "a mini-split keeps its four-stage fallback on a kind miss"
        );
        assert!(!cooler_params.contains_key("cooling_capacity_ratio_stage_0"));
        let cooler = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 4);
        assert_eq!(cooler.common.stage_cooling_capacities_w, None);
    }

    /// The typed payload of an equipment config as JSON, for a bit-for-bit
    /// comparison of two resolved configs.
    fn typed_data(config: &EquipmentConfig) -> serde_json::Value {
        match &config.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.clone(),
            _ => panic!("a typed payload was expected"),
        }
    }

    /// A two-speed central AC's resolved per-stage curves reach the typed
    /// config as a typed `curves` set with both stages fully populated.
    #[test]
    fn two_speed_central_ac_populates_all_curve_fields() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>24000.0</CoolingCapacity>
               <CompressorType>two stage</CompressorType>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#,
        );
        let (specs, _) = resolve_systems_with_defaults_and_warnings(&systems, &repo_defaults())
            .expect("the two-speed AC resolves");
        let cfg: CentralAirConditionerConfig = specs
            .iter()
            .find(|spec| spec.name == "Air Conditioner")
            .and_then(|spec| spec.typed_config.as_ref())
            .expect("the AC carries a typed config")
            .typed()
            .expect("CentralAirConditionerConfig");
        let curves = cfg.curves.expect("the typed AC carries a curve set");
        assert_eq!(curves.stages.len(), 2, "one stage per speed");
        for (index, stage) in curves.stages.iter().enumerate() {
            assert!(stage.capacity_ft.is_some(), "stage {index} capacity_ft");
            assert!(stage.eir_ft.is_some(), "stage {index} eir_ft");
            assert!(stage.capacity_ff.is_some(), "stage {index} capacity_ff");
            assert!(stage.eir_ff.is_some(), "stage {index} eir_ff");
            assert!(stage.plf_fplr.is_some(), "stage {index} plf_fplr");
        }
        // The declared Air Conditioner temperature bounds ride the typed set.
        let bounds = curves.bounds.expect("declared temperature bounds");
        assert_eq!(bounds.x1_min_c, Some(13.88));
        assert_eq!(bounds.x2_max_c, Some(51.66));
    }

    /// A four-speed mini-split heat pump's resolved per-stage curves and
    /// cross-stage PLF bounds reach both typed configs. The flow-fraction
    /// curves serialize flat, one triple per stage, and the PLF floor is the
    /// lowest stage's floor rather than the top stage's identity row.
    #[test]
    fn four_speed_mini_split_populates_per_stage_curves_and_plf_bounds() {
        let (specs, _) = resolve_systems_with_defaults_and_warnings(
            &heat_pump_of_type("mini-split", ""),
            &repo_defaults(),
        )
        .expect("the mini-split heat pump resolves");

        let cooler = heat_pump_cooler_config(&specs, "MSHP Cooler");
        let heater = heat_pump_heater_config(&specs);

        let identity_quadratic = [1.0, 0.0, 0.0];
        let expected_ff: Vec<f64> = identity_quadratic.repeat(4);
        for (label, common) in [
            ("MSHP Cooler", &cooler.common),
            ("MSHP Heater", &heater.common),
        ] {
            let curves = common
                .curves
                .clone()
                .unwrap_or_else(|| panic!("{label} must carry a typed curve set"));
            assert_eq!(curves.stages.len(), 4, "{label} must carry four stages");
            let cap_ff: Vec<f64> = curves
                .stages
                .iter()
                .flat_map(|stage| stage.capacity_ff.expect("each stage carries capacity_ff"))
                .collect();
            assert_eq!(
                cap_ff, expected_ff,
                "{label} must carry four capacity flow-fraction triples"
            );
            let eir_ff: Vec<f64> = curves
                .stages
                .iter()
                .flat_map(|stage| stage.eir_ff.expect("each stage carries eir_ff"))
                .collect();
            assert_eq!(
                eir_ff, expected_ff,
                "{label} must carry four EIR flow-fraction triples"
            );
            assert!(
                curves.stages.iter().all(|stage| stage.plf_fplr.is_some()),
                "{label} must carry a per-stage plf_fplr"
            );
        }

        assert_eq!(cooler.common.plf_min, Some(0.48015));
        assert_eq!(cooler.common.plf_max, Some(1.0));
        assert_eq!(heater.common.plf_min, Some(0.2195476));
        assert_eq!(heater.common.plf_max, Some(1.0));
    }

    /// An autosized two-speed AC's post-autosize rebuild reproduces the
    /// up-front resolve bit-for-bit: the resolver writes capacity-independent
    /// ratios and curves when the rating is absent, and the builder
    /// reconstructs `ratio * rated` once autosizing supplies the capacity.
    #[test]
    fn autosized_two_speed_ac_rebuild_matches_the_rated_resolve() {
        let defaults = repo_defaults();
        let rated = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>24000.0</CoolingCapacity>
               <CompressorType>two stage</CompressorType>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#,
        );
        let autosized = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CompressorType>two stage</CompressorType>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#,
        );
        let (rated_specs, _) = resolve_systems_with_defaults_and_warnings(&rated, &defaults)
            .expect("the rated AC resolves");
        let (autosized_specs, _) =
            resolve_systems_with_defaults_and_warnings(&autosized, &defaults)
                .expect("the autosized AC resolves");

        let rated_config = rated_specs
            .iter()
            .find(|spec| spec.name == "Air Conditioner")
            .and_then(|spec| spec.typed_config.as_ref())
            .expect("the rated AC carries a typed config");
        let autosized_spec = autosized_specs
            .iter()
            .find(|spec| spec.name == "Air Conditioner")
            .expect("the autosized AC spec");
        assert!(
            autosized_spec.typed_config.is_none(),
            "an omitted capacity leaves the typed config pending autosizing"
        );

        let mut params = autosized_spec.parameters.clone();
        params.insert(
            "cooling_capacity_w".to_string(),
            json!(conv::power_btu_h_to_w(24_000.0)),
        );
        let rebuilt =
            rebuild_hvac_typed_config("Air Conditioner", &params, &DuctDseParams::default())
                .expect("the autosized AC rebuilds");

        assert_eq!(
            typed_data(&rebuilt),
            typed_data(rated_config),
            "the rebuild must match the up-front resolve bit-for-bit"
        );
    }

    /// An autosized two-speed heat pump's post-autosize rebuild reproduces
    /// the up-front resolve bit-for-bit on each axis. Only the autosized
    /// axis's capacity is injected, exactly as autosizing supplies it, while
    /// the sibling axis keeps its stated rating.
    #[test]
    fn autosized_two_speed_heat_pump_rebuild_matches_the_rated_resolve() {
        let defaults = repo_defaults();
        let rated = heat_pump_of_type("air-to-air", "");
        let (rated_specs, _) = resolve_systems_with_defaults_and_warnings(&rated, &defaults)
            .expect("the rated heat pump resolves");
        let rated_capacity_w = conv::power_btu_h_to_w(36_000.0);

        for (name, omitted_element, capacity_key) in [
            (
                "ASHP Heater",
                "<HeatingCapacity>36000.0</HeatingCapacity>",
                "heating_capacity_w",
            ),
            (
                "ASHP Cooler",
                "<CoolingCapacity>36000.0</CoolingCapacity>",
                "cooling_capacity_w",
            ),
        ] {
            let autosized = heat_pump_of_type("air-to-air", "").replace(omitted_element, "");
            let (autosized_specs, _) =
                resolve_systems_with_defaults_and_warnings(&autosized, &defaults)
                    .expect("the autosized heat pump resolves");
            let rated_config = rated_specs
                .iter()
                .find(|spec| spec.name == name)
                .and_then(|spec| spec.typed_config.as_ref())
                .unwrap_or_else(|| panic!("the rated {name} carries a typed config"));
            let autosized_spec = autosized_specs
                .iter()
                .find(|spec| spec.name == name)
                .unwrap_or_else(|| panic!("the autosized {name} spec"));

            let mut params = autosized_spec.parameters.clone();
            params.insert(capacity_key.to_string(), json!(rated_capacity_w));
            let rebuilt = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                .unwrap_or_else(|err| panic!("the autosized {name} rebuilds: {err}"));

            assert_eq!(
                typed_data(&rebuilt),
                typed_data(rated_config),
                "the {name} rebuild must match the up-front resolve bit-for-bit"
            );
        }
    }

    /// A heat pump with neither rating stated autosizes both axes from the
    /// same resolved parameters. Across the heater and cooler rebuilds, both
    /// stage tables must match the up-front resolution.
    #[test]
    fn autosized_two_speed_heat_pump_rebuilds_both_stage_tables() {
        let defaults = repo_defaults();
        let rated = heat_pump_of_type("air-to-air", "");
        let autosized = heat_pump_of_type("air-to-air", "")
            .replace("<HeatingCapacity>36000.0</HeatingCapacity>", "")
            .replace("<CoolingCapacity>36000.0</CoolingCapacity>", "");
        let (rated_specs, _) = resolve_systems_with_defaults_and_warnings(&rated, &defaults)
            .expect("the rated heat pump resolves");
        let (autosized_specs, _) =
            resolve_systems_with_defaults_and_warnings(&autosized, &defaults)
                .expect("the fully autosized heat pump resolves");
        let rated_capacity_w = conv::power_btu_h_to_w(36_000.0);

        for name in ["ASHP Heater", "ASHP Cooler"] {
            let rated_config = rated_specs
                .iter()
                .find(|spec| spec.name == name)
                .and_then(|spec| spec.typed_config.as_ref())
                .unwrap_or_else(|| panic!("the rated {name} carries a typed config"));
            let autosized_spec = autosized_specs
                .iter()
                .find(|spec| spec.name == name)
                .unwrap_or_else(|| panic!("the autosized {name} spec"));
            let mut params = autosized_spec.parameters.clone();
            params.insert("heating_capacity_w".to_string(), json!(rated_capacity_w));
            params.insert("cooling_capacity_w".to_string(), json!(rated_capacity_w));
            let rebuilt = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                .unwrap_or_else(|err| panic!("the autosized {name} rebuilds: {err}"));

            assert_eq!(
                typed_data(&rebuilt),
                typed_data(rated_config),
                "the fully autosized {name} must match both up-front stage tables bit-for-bit"
            );
        }
    }

    use super::super::building::{DuctSystem, DuctType, Site, XmlNode, Zone};
    use super::*;
    use crate::hpxml::ZoneType;
    use crate::hpxml::parse_xml_document;

    #[path = "../../../../../../tests/support/ducted_hpxml.rs"]
    mod ducted_hpxml;
    use ducted_hpxml::DuctGeometry;
    use hares_physics::units as conv;
    use hares_types::{BoundaryPolicy, HumidityAccumulator, ScheduleSourceConfig};
    use std::collections::HashMap;

    fn set_zone_kind(zone: &mut Zone, zone_type: ZoneType) {
        let (key, kind, conditioning) = crate::hpxml::building::legacy_zone_identity(&zone_type)
            .expect("test passes a modelled zone type");
        zone.key = key;
        zone.kind = kind;
        zone.conditioning = conditioning;
    }

    fn empty_building(zones: Vec<Zone>) -> Building {
        Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones,
            boundaries: vec![],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            // Reserved for Phase 2 autosizing: will hold the building-level design
            // heating/cooling load once Manual J/S autosizing is implemented.
            // Currently always None — autosizing computes per-equipment capacity
            // in hares-core::dwelling::autosize rather than at the HPXML parse layer.
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            unavailable_periods: Vec::new(),
            details_xml: XmlNode {
                name: String::new(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
        }
    }

    fn building_with_setpoint_profiles(
        heating_weekday: [f64; 24],
        heating_weekend: [f64; 24],
        cooling_weekday: [f64; 24],
        cooling_weekend: [f64; 24],
    ) -> Building {
        let mut building = empty_building(vec![conditioned_zone()]);
        building.heating_weekday_setpoints_c = Some(heating_weekday.to_vec());
        building.heating_weekend_setpoints_c = Some(heating_weekend.to_vec());
        building.cooling_weekday_setpoints_c = Some(cooling_weekday.to_vec());
        building.cooling_weekend_setpoints_c = Some(cooling_weekend.to_vec());
        building
    }

    fn duct(duct_type: DuctType, area_m2: f64, r_val: f64) -> DuctSystem {
        DuctSystem {
            id: String::new(),
            leakage_fraction: Some(0.0),
            leakage_cfm25: None,
            insulation_r_value_m2_k_w: Some(r_val),
            effective_r_value_m2_k_w: None,
            surface_area_m2: Some(area_m2),
            location: DuctLocation::OutsideConditionedSpace,
            duct_type,
        }
    }

    fn unconditioned_zone(ducts: Vec<DuctSystem>) -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("attic"),
            kind: hares_types::SpaceKind::Attic,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: ducts,
            vented: true,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
        }
    }

    fn parse_geometry_building(geometry: &DuctGeometry) -> Building {
        let hvac = format!(
            "<HVACControl><SystemIdentifier id=\"HVACControl1\"/>\
             <SetpointTempHeatingSeason>68.0</SetpointTempHeatingSeason>\
             <SetpointTempCoolingSeason>78.0</SetpointTempCoolingSeason></HVACControl>{}",
            geometry.hvac_distribution_xml(Some(0.10), Some(0.05))
        );
        crate::hpxml::building::parse_building(&geometry.building_hpxml(&hvac))
            .expect("synthetic duct geometry HPXML must parse")
    }

    /// `<DuctEffectiveRValue>` converts from IP to SI on each duct and rejects
    /// non-positive or non-numeric declarations fail-closed.
    #[test]
    fn duct_effective_r_value_parses_to_si_and_rejects_non_positive() {
        let geometry = DuctGeometry::first();
        let building = parse_geometry_building(&geometry);
        let ducts: Vec<&DuctSystem> = building
            .zones
            .iter()
            .flat_map(|zone| &zone.duct_systems)
            .collect();
        assert_eq!(
            ducts.len(),
            2,
            "the fixture declares one supply and one return"
        );
        let supply = ducts
            .iter()
            .find(|duct| duct.duct_type == DuctType::Supply)
            .expect("supply duct");
        let ret = ducts
            .iter()
            .find(|duct| duct.duct_type == DuctType::Return)
            .expect("return duct");
        let supply_r = supply
            .effective_r_value_m2_k_w
            .expect("supply effective R-value parses");
        let return_r = ret
            .effective_r_value_m2_k_w
            .expect("return effective R-value parses");
        assert!(
            (supply_r - geometry.supply_r_eff_si()).abs() < 1e-12,
            "supply effective R must convert from IP to SI: expected {}, got {supply_r}",
            geometry.supply_r_eff_si()
        );
        assert!(
            (return_r - geometry.return_r_eff_si()).abs() < 1e-12,
            "return effective R must convert from IP to SI: expected {}, got {return_r}",
            geometry.return_r_eff_si()
        );
        assert!(
            (1.7..2.2438).contains(&geometry.supply_r_eff_ip)
                && (1.7..2.2438).contains(&geometry.return_r_eff_ip),
            "the synthetic fixture effective R-values must sit in the bare-duct band"
        );

        let hvac = format!(
            "<HVACControl><SystemIdentifier id=\"HVACControl1\"/></HVACControl>{}",
            geometry.hvac_distribution_xml(Some(0.10), Some(0.05))
        );
        let xml = geometry.building_hpxml(&hvac);
        let supply_decl = format!(
            "<DuctEffectiveRValue>{}</DuctEffectiveRValue>",
            geometry.supply_r_eff_ip
        );
        for invalid in ["0", "-1", "-0.5"] {
            let bad = xml.replacen(
                &supply_decl,
                &format!("<DuctEffectiveRValue>{invalid}</DuctEffectiveRValue>"),
                1,
            );
            let err = crate::hpxml::building::parse_building(&bad)
                .expect_err("non-positive DuctEffectiveRValue must fail closed");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField { path, .. } if path == "Ducts/DuctEffectiveRValue"
                ),
                "expected InvalidField naming DuctEffectiveRValue, got {err:?}"
            );
        }
        let bad_text = xml.replacen(
            &supply_decl,
            "<DuctEffectiveRValue>not-a-number</DuctEffectiveRValue>",
            1,
        );
        let err = crate::hpxml::building::parse_building(&bad_text)
            .expect_err("non-numeric DuctEffectiveRValue must fail closed");
        assert!(
            err.to_string().contains("DuctEffectiveRValue"),
            "the parse error must name DuctEffectiveRValue, got {err}"
        );
    }

    /// The resolver sums exact per-duct `area / R_eff` conductances for both
    /// synthetic geometries instead of keeping an area-weighted mean R-value.
    #[test]
    fn summed_duct_ua_matches_synthetic_geometries() {
        for geometry in DuctGeometry::all() {
            let building = parse_geometry_building(&geometry);
            let params = compute_duct_dse_params(&building, None)
                .unwrap_or_else(|err| panic!("{}: duct params resolve: {err}", geometry.name));
            let supply_ua = params
                .supply_ua_w_k
                .unwrap_or_else(|| panic!("{}: supply UA resolves", geometry.name));
            let return_ua = params
                .return_ua_w_k
                .unwrap_or_else(|| panic!("{}: return UA resolves", geometry.name));
            assert!(
                (supply_ua - geometry.supply_ua_w_k).abs() < 1e-9,
                "{}: supply UA must match {} W/K, got {supply_ua}",
                geometry.name,
                geometry.supply_ua_w_k
            );
            assert!(
                (return_ua - geometry.return_ua_w_k).abs() < 1e-9,
                "{}: return UA must match {} W/K, got {return_ua}",
                geometry.name,
                geometry.return_ua_w_k
            );
            let config = compute_duct_config(&params, 12_000.0, true, None)
                .unwrap_or_else(|err| panic!("{}: duct config resolves: {err}", geometry.name));
            assert_eq!(config.duct_zone_id, Some(2));
            assert_eq!(config.duct_zone_type.as_deref(), Some("attic_unvented"));
            assert!((config.duct_supply_ua_w_k.unwrap() - geometry.supply_ua_w_k).abs() < 1e-9);
            assert!((config.duct_return_ua_w_k.unwrap() - geometry.return_ua_w_k).abs() < 1e-9);
            assert_eq!(config.duct_supply_leakage_frac, Some(0.10));
            assert_eq!(config.duct_return_leakage_frac, Some(0.05));
            assert!(config.dse_heat.is_none() && config.dse_cool.is_none());
        }
    }

    /// Conductance is summed per duct rather than derived from the side's
    /// area-weighted mean effective R-value.
    #[test]
    fn summed_duct_ua_uses_each_ducts_effective_r_value() {
        let mut supply_low_r = duct(DuctType::Supply, 10.0, 0.5);
        supply_low_r.effective_r_value_m2_k_w = Some(1.0);
        let mut supply_high_r = duct(DuctType::Supply, 30.0, 0.5);
        supply_high_r.effective_r_value_m2_k_w = Some(3.0);
        let mut return_low_r = duct(DuctType::Return, 12.0, 0.5);
        return_low_r.effective_r_value_m2_k_w = Some(2.0);
        let mut return_high_r = duct(DuctType::Return, 8.0, 0.5);
        return_high_r.effective_r_value_m2_k_w = Some(0.5);
        let mut building = empty_building(vec![unconditioned_zone(vec![
            supply_low_r,
            supply_high_r,
            return_low_r,
            return_high_r,
        ])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let params = compute_duct_dse_params(&building, None)
            .expect("mixed effective-R duct geometry resolves");
        assert_eq!(
            params.supply_ua_w_k,
            Some(20.0),
            "10/1 + 30/3 = 20 W/K, unlike total area / mean R = 16 W/K"
        );
        assert_eq!(
            params.return_ua_w_k,
            Some(22.0),
            "12/2 + 8/0.5 = 22 W/K, unlike total area / mean R"
        );
        let config = compute_duct_config(&params, 12_000.0, true, None)
            .expect("the mixed geometry reaches the typed duct config");
        assert_eq!(config.duct_supply_ua_w_k, Some(20.0));
        assert_eq!(config.duct_return_ua_w_k, Some(22.0));
    }

    /// An explicit zero Percent/Fraction leakage measurement stays `Some(0.0)`
    /// on the duct config while an absent measurement stays `None`.
    #[test]
    fn explicit_zero_fraction_stays_distinct_from_absent_leakage() {
        let mut supply_explicit = duct(DuctType::Supply, 20.0, 0.5);
        supply_explicit.leakage_fraction = Some(0.0);
        supply_explicit.effective_r_value_m2_k_w = Some(2.0);
        let mut return_explicit = duct(DuctType::Return, 12.0, 0.5);
        return_explicit.leakage_fraction = Some(0.0);
        return_explicit.effective_r_value_m2_k_w = Some(2.0);
        let mut building = empty_building(vec![unconditioned_zone(vec![
            supply_explicit,
            return_explicit,
        ])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let explicit = compute_duct_dse_params(&building, None).expect("explicit zero resolves");
        assert_eq!(explicit.supply_leakage_frac, Some(0.0));
        assert_eq!(explicit.return_leakage_frac, Some(0.0));
        let config = compute_duct_config(&explicit, 12_000.0, true, None)
            .expect("explicit zero config resolves");
        assert_eq!(config.duct_supply_leakage_frac, Some(0.0));
        assert_eq!(config.duct_return_leakage_frac, Some(0.0));

        let mut supply_absent = duct(DuctType::Supply, 20.0, 0.5);
        supply_absent.leakage_fraction = None;
        supply_absent.effective_r_value_m2_k_w = Some(2.0);
        let mut return_absent = duct(DuctType::Return, 12.0, 0.5);
        return_absent.leakage_fraction = None;
        return_absent.effective_r_value_m2_k_w = Some(2.0);
        let mut building =
            empty_building(vec![unconditioned_zone(vec![supply_absent, return_absent])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);
        let absent = compute_duct_dse_params(&building, None).expect("absent leakage resolves");
        assert_eq!(absent.supply_leakage_frac, None);
        assert_eq!(absent.return_leakage_frac, None);
        let config = compute_duct_config(&absent, 12_000.0, true, None)
            .expect("absent leakage config resolves");
        assert_eq!(config.duct_supply_leakage_frac, None);
        assert_eq!(config.duct_return_leakage_frac, None);
    }

    /// Ducts spanning more than one unconditioned zone emit a structured
    /// warning naming each location and fall back to static ASHRAE 152 Credit
    /// with no modeled duct zone instead of assigning combined losses to the
    /// first zone.
    #[test]
    fn multi_location_ducts_warn_and_fall_back_to_static_credit() {
        let mut attic_duct = duct(DuctType::Supply, 20.0, 0.5);
        attic_duct.leakage_fraction = Some(0.10);
        attic_duct.effective_r_value_m2_k_w = Some(2.0);
        let mut garage_duct = duct(DuctType::Return, 12.0, 0.5);
        garage_duct.leakage_fraction = Some(0.05);
        garage_duct.effective_r_value_m2_k_w = Some(2.0);
        let mut attic = unconditioned_zone(vec![attic_duct]);
        attic.vented = false;
        attic.hpxml_location = Some("attic - unvented".to_string());
        let mut garage = unconditioned_zone(vec![garage_duct]);
        set_zone_kind(&mut garage, ZoneType::Garage);
        garage.vented = false;
        garage.hpxml_location = Some("garage".to_string());
        let mut building = empty_building(vec![conditioned_zone(), attic, garage]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);
        building.conditioned_volume_m3 = 400.0;

        let mut warnings = Vec::new();
        let logs = crate::hpxml::test_support::captured_warnings(|| {
            let params = compute_duct_dse_params_with_warnings(&building, None, &mut warnings)
                .expect("multi-zone duct params resolve");
            assert_eq!(
                params.zone_id, None,
                "combined losses must not be assigned to the first duct zone"
            );
            assert_eq!(params.zone_type.as_deref(), Some("attic_unvented"));
            assert_eq!(params.supply_ua_w_k, None);
            assert_eq!(params.return_ua_w_k, None);
            let config = compute_duct_config(&params, 12_000.0, true, None)
                .expect("fallback duct config resolves");
            assert_eq!(config.duct_zone_id, None);
            assert_eq!(config.duct_zone_type.as_deref(), Some("attic_unvented"));
            assert!(
                config.dse_heat.is_none() && config.dse_cool.is_none(),
                "fallback must not precompute an explicit DSE override"
            );
            assert_eq!(config.duct_supply_leakage_frac, Some(0.10));
            assert_eq!(config.duct_return_leakage_frac, Some(0.05));
        });
        assert_eq!(
            warnings.len(),
            1,
            "exactly one structured warning: {warnings:?}"
        );
        let message = &warnings[0].message;
        assert_eq!(warnings[0].source.as_ref(), "hpxml");
        assert!(
            message.contains("attic - unvented") && message.contains("garage"),
            "the warning must name both unconditioned duct locations: {message}"
        );
        assert!(
            message.contains("Credit") && message.contains("no modeled duct zone"),
            "the warning must state the static Credit fallback: {message}"
        );
        assert!(
            logs.contains("attic - unvented") && logs.contains("garage"),
            "the tracing warning must carry the location names, got: {logs}"
        );
    }

    /// The production resolver entry point must surface the multi-location
    /// duct warning and ship the static Credit fallback on the resolved HVAC
    /// equipment, not only the private helper.
    #[test]
    fn multi_location_duct_warning_reaches_production_resolver_callers() {
        use hares_equipment::hvac::heating_config::GasFurnaceConfig;

        let mut attic_duct = duct(DuctType::Supply, 20.0, 0.5);
        attic_duct.leakage_fraction = Some(0.10);
        attic_duct.effective_r_value_m2_k_w = Some(2.0);
        let mut garage_duct = duct(DuctType::Return, 12.0, 0.5);
        garage_duct.leakage_fraction = Some(0.05);
        garage_duct.effective_r_value_m2_k_w = Some(2.0);
        let mut attic = unconditioned_zone(vec![attic_duct]);
        attic.vented = false;
        attic.hpxml_location = Some("attic - unvented".to_string());
        let mut garage = unconditioned_zone(vec![garage_duct]);
        set_zone_kind(&mut garage, ZoneType::Garage);
        garage.vented = false;
        garage.hpxml_location = Some("garage".to_string());
        let mut building = empty_building(vec![conditioned_zone(), attic, garage]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);
        building.conditioned_volume_m3 = 400.0;
        building.details_xml = XmlNode {
            name: String::new(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![
                XmlNode {
                    name: "BuildingSummary".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![XmlNode {
                        name: "BuildingConstruction".into(),
                        attrs: HashMap::new(),
                        text: String::new(),
                        children: vec![XmlNode {
                            name: "NumberofBedrooms".into(),
                            attrs: HashMap::new(),
                            text: "3".into(),
                            children: vec![],
                        }],
                    }],
                },
                XmlNode {
                    name: "Systems".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![XmlNode {
                        name: "HVAC".into(),
                        attrs: HashMap::new(),
                        text: String::new(),
                        children: vec![furnace_xml("36000", "0.80")],
                    }],
                },
            ],
        };

        let mut warnings = Vec::new();
        let specs = crate::hpxml::equipment::resolve_equipment(
            &building,
            None,
            None,
            &DefaultsStore::empty(),
            None,
            &mut warnings,
        )
        .expect("the production resolver must succeed on multi-location ducts");

        let duct_warnings: Vec<_> = warnings
            .iter()
            .filter(|warning| {
                warning.message.contains("attic - unvented") && warning.message.contains("garage")
            })
            .collect();
        assert_eq!(
            duct_warnings.len(),
            1,
            "resolve_equipment must emit exactly one multi-location duct warning: {warnings:?}"
        );
        assert!(
            duct_warnings[0].message.contains("Credit")
                && duct_warnings[0].message.contains("no modeled duct zone"),
            "the warning must state the static Credit fallback: {}",
            duct_warnings[0].message
        );

        let gas_furnace = specs
            .iter()
            .find(|spec| spec.name == "Gas Furnace")
            .expect("the furnace must resolve");
        let cfg: GasFurnaceConfig = gas_furnace
            .typed_config
            .as_ref()
            .expect("resolved furnace carries a typed config")
            .typed()
            .expect("typed config deserializes");
        assert_eq!(
            cfg.ducts.duct_zone_id, None,
            "multi-location ducts must not be assigned to the first duct zone"
        );
        assert_eq!(cfg.ducts.duct_zone_type.as_deref(), Some("attic_unvented"));
        assert!(
            cfg.ducts.dse_heat.is_none() && cfg.ducts.dse_cool.is_none(),
            "the fallback must not precompute an explicit DSE override"
        );
    }

    /// Regression test for bug: duct R-value used `.max()` across ducts instead
    /// of area-weighted average.  With one R-8 duct (10 m²) and one R-4 duct
    /// (10 m²) the correct result is R-6, not R-8.
    #[test]
    fn duct_r_value_is_area_weighted_average_not_max() {
        let mut building = empty_building(vec![unconditioned_zone(vec![
            duct(DuctType::Supply, 10.0, 8.0),
            duct(DuctType::Supply, 10.0, 4.0),
        ])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);
        building.conditioned_volume_m3 = 400.0;
        let params = compute_duct_dse_params(&building, None)
            .expect("duct DSE params must resolve when lat/lon/volume are set");
        let supply_r = params.supply_r_m2_k_w;
        assert!(
            (supply_r - 6.0).abs() < 1e-9,
            "expected area-weighted average R-6, got {supply_r}"
        );
    }

    /// Regression test: unequal-area ducts should weight the larger duct more.
    #[test]
    fn duct_r_value_area_weighted_unequal_areas() {
        // 20 m² at R-3, 10 m² at R-9 → weighted avg = (20*3 + 10*9) / 30 = 150/30 = 5.0
        let mut building = empty_building(vec![unconditioned_zone(vec![
            duct(DuctType::Return, 20.0, 3.0),
            duct(DuctType::Return, 10.0, 9.0),
        ])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);
        building.conditioned_volume_m3 = 400.0;
        let params = compute_duct_dse_params(&building, None)
            .expect("duct DSE params must resolve when lat/lon/volume are set");
        let return_r = params.return_r_m2_k_w;
        assert!(
            (return_r - 5.0).abs() < 1e-9,
            "expected area-weighted average R-5, got {return_r}"
        );
    }

    #[test]
    fn c_d_heating_single_speed_low_hspf() {
        assert!((calc_startup_degradation(true, "ashp", 6.5, 1) - 0.20).abs() < f64::EPSILON);
    }

    #[test]
    fn c_d_heating_single_speed_high_hspf() {
        assert!((calc_startup_degradation(true, "ashp", 8.0, 1) - 0.11).abs() < f64::EPSILON);
    }

    #[test]
    fn c_d_heating_two_speed() {
        assert!((calc_startup_degradation(true, "ashp", 10.0, 2) - 0.11).abs() < f64::EPSILON);
    }

    #[test]
    fn c_d_heating_variable_speed() {
        assert!((calc_startup_degradation(true, "mini-split", 12.0, 4) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn c_d_cooling_room_ac() {
        assert!((calc_startup_degradation(false, "room ac", 10.0, 1) - 0.22).abs() < f64::EPSILON);
    }

    #[test]
    fn c_d_cooling_single_speed_low_seer() {
        assert!(
            (calc_startup_degradation(false, "central ac", 12.0, 1) - 0.20).abs() < f64::EPSILON
        );
    }

    #[test]
    fn c_d_cooling_single_speed_high_seer() {
        assert!(
            (calc_startup_degradation(false, "central ac", 14.0, 1) - 0.07).abs() < f64::EPSILON
        );
    }

    #[test]
    fn c_d_cooling_two_speed() {
        assert!(
            (calc_startup_degradation(false, "central ac", 18.0, 2) - 0.11).abs() < f64::EPSILON
        );
    }

    #[test]
    fn c_d_cooling_variable_speed() {
        assert!(
            (calc_startup_degradation(false, "central ac", 22.0, 4) - 0.0).abs() < f64::EPSILON
        );
    }

    #[test]
    fn select_primary_curve_pair_carries_bounds_and_ff_plf_limits() {
        let curve_set = crate::defaults::HvacCurveSet {
            variants: vec![crate::defaults::HvacCurveVariant {
                name: "Variable_1".to_string(),
                cap_t: hares_physics::biquadratic::BiquadraticCurve {
                    coeffs: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    x1_bounds: (12.0, 24.0),
                    x2_bounds: (18.0, 50.0),
                    warn_on_clamp: false,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: [1.0, 0.0, 0.0],
                eir_t: hares_physics::biquadratic::BiquadraticCurve {
                    coeffs: [1.1, 0.0, 0.0, 0.0, 0.0, 0.0],
                    x1_bounds: (12.0, 24.0),
                    x2_bounds: (18.0, 50.0),
                    warn_on_clamp: false,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: [1.0, 0.0, 0.0],
                eir_plr: [1.0, 0.0, 0.0],
                ff_bounds: Some((0.4, 1.0)),
                plf_bounds: Some((0.5, 1.0)),
                temperature_bounds_declared: true,
            }],
        };
        let selected = select_primary_curve_pair(&curve_set, 4).expect("variable speed pair");
        assert_eq!(selected.x1_bounds, (12.0, 24.0));
        assert_eq!(selected.x2_bounds, (18.0, 50.0));
        assert_eq!(selected.ff_bounds, Some((0.4, 1.0)));
        assert_eq!(selected.plf_bounds, Some((0.5, 1.0)));
    }

    #[test]
    fn four_speed_emits_per_stage_biquadratic_curves() {
        let make_variant = |name: &str, cap0: f64, eir0: f64| crate::defaults::HvacCurveVariant {
            name: name.to_string(),
            cap_t: hares_physics::biquadratic::BiquadraticCurve {
                coeffs: [cap0, 0.0, 0.0, 0.0, 0.0, 0.0],
                x1_bounds: (12.0, 24.0),
                x2_bounds: (18.0, 50.0),
                warn_on_clamp: false,
                output_min: Some(0.0),
                output_max: None,
            },
            cap_ff: [1.0, 0.0, 0.0],
            eir_t: hares_physics::biquadratic::BiquadraticCurve {
                coeffs: [eir0, 0.0, 0.0, 0.0, 0.0, 0.0],
                x1_bounds: (12.0, 24.0),
                x2_bounds: (18.0, 50.0),
                warn_on_clamp: false,
                output_min: None,
                output_max: None,
            },
            eir_ff: [1.0, 0.0, 0.0],
            eir_plr: [1.0, 0.0, 0.0],
            ff_bounds: None,
            plf_bounds: None,
            temperature_bounds_declared: true,
        }; // --- end make_variant
        let curve_set = crate::defaults::HvacCurveSet {
            variants: vec![
                make_variant("Variable_1", 0.8, 1.2),
                make_variant("Variable_2", 0.9, 1.1),
                make_variant("Variable_3", 1.0, 1.0),
                make_variant("Variable_4", 1.1, 0.9),
            ],
        };
        let all = select_all_curve_pairs(&curve_set, 4);
        assert_eq!(all.len(), 4, "should return 4 curve pairs for 4-speed unit");
        // Lowest speed first.
        assert!((all[0].cap_coeffs[0] - 0.8).abs() < 1e-12);
        assert!((all[1].cap_coeffs[0] - 0.9).abs() < 1e-12);
        assert!((all[2].cap_coeffs[0] - 1.0).abs() < 1e-12);
        assert!((all[3].cap_coeffs[0] - 1.1).abs() < 1e-12);
        // EIR curves in order too.
        assert!((all[0].eir_coeffs[0] - 1.2).abs() < 1e-12);
        assert!((all[3].eir_coeffs[0] - 0.9).abs() < 1e-12);
    }

    #[test]
    fn select_primary_curve_pair_carries_ff_coefficients() {
        let curve_set = crate::defaults::HvacCurveSet {
            variants: vec![crate::defaults::HvacCurveVariant {
                name: "Variable_1".to_string(),
                cap_t: hares_physics::biquadratic::BiquadraticCurve {
                    coeffs: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    x1_bounds: (12.0, 24.0),
                    x2_bounds: (18.0, 50.0),
                    warn_on_clamp: false,
                    output_min: Some(0.0),
                    output_max: None,
                },
                cap_ff: [0.7, 0.4, -0.1],
                eir_t: hares_physics::biquadratic::BiquadraticCurve {
                    coeffs: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    x1_bounds: (12.0, 24.0),
                    x2_bounds: (18.0, 50.0),
                    warn_on_clamp: false,
                    output_min: None,
                    output_max: None,
                },
                eir_ff: [1.3, -0.5, 0.2],
                eir_plr: [1.0, 0.0, 0.0],
                ff_bounds: None,
                plf_bounds: None,
                temperature_bounds_declared: true,
            }],
        };
        let selected = select_primary_curve_pair(&curve_set, 4).expect("should find pair");
        assert_eq!(selected.cap_ff, [0.7, 0.4, -0.1]);
        assert_eq!(selected.eir_ff, [1.3, -0.5, 0.2]);
    }

    // -----------------------------------------------------------------------
    // zone_type_to_ashrae152_str -- foundation type granularity
    // -----------------------------------------------------------------------

    fn conditioned_zone() -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
        }
    }

    fn foundation_zone(vented: bool) -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("foundation"),
            kind: hares_types::SpaceKind::Foundation,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
        }
    }

    fn attic_zone(vented: bool) -> Zone {
        Zone {
            key: hares_types::ZoneKey::from("attic"),
            kind: hares_types::SpaceKind::Attic,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: None,
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
        }
    }

    /// Build a minimal `Boundary` with just the fields relevant to insulation detection.
    fn floor_boundary(r_si: Option<f64>) -> Boundary {
        Boundary {
            id: "floor1".into(),
            boundary_type: BoundaryType::Floor,
            area_m2: 50.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: r_si,
            r_value_layers_m2_k_w: vec![],
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::modelled("foundation"),
            material_layers: vec![],
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
            solar_absorptance: None,
            emittance: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            tilt_deg: None,
            framing_factor: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
        }
    }

    fn foundation_wall_boundary(insulation_details: Option<&str>) -> Boundary {
        Boundary {
            id: "fndwall1".into(),
            boundary_type: BoundaryType::FoundationWall,
            area_m2: 30.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: vec![],
            interior: hares_types::ZoneRef::modelled("foundation"),
            exterior: hares_types::ZoneRef::Ground,
            material_layers: vec![],
            construction_type: None,
            finish_type: None,
            insulation_details: insulation_details.map(String::from),
            has_radiant_barrier: false,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
            solar_absorptance: None,
            emittance: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            tilt_deg: None,
            framing_factor: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
        }
    }

    fn building_with(foundation_name: Option<&str>, boundaries: Vec<Boundary>) -> Building {
        let mut b = empty_building(vec![conditioned_zone(), foundation_zone(false)]);
        b.foundation_name = foundation_name.map(String::from);
        b.boundaries = boundaries;
        b
    }

    // Above OCHRE's 5.3 IP R threshold (0.934 m²·K/W): use 1.5 m²·K/W.
    const INSULATED_FLOOR_R: f64 = 1.5;
    // Below threshold: 0.3 m²·K/W.
    const UNINSULATED_FLOOR_R: f64 = 0.3;

    #[test]
    fn attic_vented_maps_correctly() {
        let zone = attic_zone(true);
        let building = building_with(None, vec![]);
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "attic_vented"
        );
    }

    #[test]
    fn attic_unvented_maps_correctly() {
        let zone = attic_zone(false);
        let building = building_with(None, vec![]);
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "attic_unvented"
        );
    }

    #[test]
    fn vented_crawlspace_uninsulated() {
        let zone = foundation_zone(true);
        let building = building_with(
            Some("Crawlspace"),
            vec![foundation_wall_boundary(Some("Uninsulated"))],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "vent_unins_crawlspace"
        );
    }

    #[test]
    fn vented_crawlspace_insulated_floor_only() {
        let zone = foundation_zone(true);
        let building = building_with(
            Some("Crawlspace"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("Uninsulated")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "vent_crawlspace_ins_floor"
        );
    }

    #[test]
    fn vented_crawlspace_insulated_floor_and_wall() {
        let zone = foundation_zone(true);
        let building = building_with(
            Some("Crawlspace"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("R-10")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "vent_crawlspace_ins_floor_wall"
        );
    }

    #[test]
    fn unvented_crawlspace_uninsulated() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Crawlspace"),
            vec![foundation_wall_boundary(Some("Uninsulated"))],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "unvent_unins_crawlspace"
        );
    }

    #[test]
    fn unvented_crawlspace_insulated_floor_only() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Crawlspace"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("Uninsulated")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "unvent_crawlspace_ins_floor"
        );
    }

    #[test]
    fn unvented_crawlspace_insulated_floor_and_wall() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Crawlspace"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("R-10")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "unvent_crawlspace_ins_floor_wall"
        );
    }

    #[test]
    fn basement_uninsulated() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Unfinished Basement"),
            vec![foundation_wall_boundary(Some("Uninsulated"))],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "unins_basement"
        );
    }

    #[test]
    fn basement_insulated_walls() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Unfinished Basement"),
            vec![foundation_wall_boundary(Some("R-15"))],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "basement_ins_walls"
        );
    }

    #[test]
    fn basement_insulated_ceiling() {
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Unfinished Basement"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("Uninsulated")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "basement_ins_ceiling"
        );
    }

    #[test]
    fn basement_walls_take_priority_over_ceiling() {
        // OCHRE checks wall insulation first (lines 71-76 of equipment.py).
        let zone = foundation_zone(false);
        let building = building_with(
            Some("Unfinished Basement"),
            vec![
                floor_boundary(Some(INSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("R-10")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "basement_ins_walls"
        );
    }

    #[test]
    fn insulated_foundation_floor_follows_space_kinds_with_custom_zone_keys() {
        let mut foundation = foundation_zone(false);
        foundation.key = hares_types::ZoneKey::from("lower_level");
        let mut conditioned = conditioned_zone();
        conditioned.key = hares_types::ZoneKey::from("living");
        let mut floor = floor_boundary(Some(INSULATED_FLOOR_R));
        floor.interior = hares_types::ZoneRef::modelled("living");
        floor.exterior = hares_types::ZoneRef::modelled("lower_level");
        let mut building = building_with(
            Some("Unfinished Basement"),
            vec![floor, foundation_wall_boundary(Some("Uninsulated"))],
        );
        building.zones = vec![conditioned, foundation.clone()];
        assert_eq!(
            zone_type_to_ashrae152_str(&foundation, &building).expect("valid zone type"),
            "basement_ins_ceiling"
        );
    }

    #[test]
    fn floating_indoor_floor_does_not_classify_the_foundation_ceiling_as_insulated() {
        let mut floating = conditioned_zone();
        floating.key = hares_types::ZoneKey::from("sunroom");
        floating.conditioning = hares_types::Conditioning::Unconditioned;
        let foundation = foundation_zone(false);
        let mut floor = floor_boundary(Some(INSULATED_FLOOR_R));
        floor.interior = hares_types::ZoneRef::modelled("sunroom");
        let mut building = building_with(
            Some("Unfinished Basement"),
            vec![floor, foundation_wall_boundary(Some("Uninsulated"))],
        );
        building.zones = vec![floating, foundation.clone()];
        assert_eq!(
            zone_type_to_ashrae152_str(&foundation, &building).expect("valid zone type"),
            "unins_basement",
            "only a conditioned indoor zone supplies the conditioned-to-foundation ceiling"
        );
    }

    #[test]
    fn floor_below_threshold_is_not_insulated() {
        let zone = foundation_zone(true);
        let building = building_with(
            Some("Crawlspace"),
            vec![
                floor_boundary(Some(UNINSULATED_FLOOR_R)),
                foundation_wall_boundary(Some("Uninsulated")),
            ],
        );
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "vent_unins_crawlspace"
        );
    }

    #[test]
    fn foundation_no_name_falls_back_to_vented_uninsulated() {
        let zone = foundation_zone(true);
        let building = building_with(None, vec![]);
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "vent_unins_crawlspace"
        );
    }

    #[test]
    fn foundation_no_name_unvented_falls_back() {
        let zone = foundation_zone(false);
        let building = building_with(None, vec![]);
        assert_eq!(
            zone_type_to_ashrae152_str(&zone, &building).expect("valid zone type"),
            "unvent_unins_crawlspace"
        );
    }

    // -----------------------------------------------------------------------
    // Builder function integration tests
    // -----------------------------------------------------------------------

    fn minimal_furnace_params(afue: f64, capacity_w: f64) -> Map<String, Value> {
        let mut p = Map::new();
        p.insert("efficiency_afue".to_string(), json!(afue));
        p.insert("heating_capacity_w".to_string(), json!(capacity_w));
        p
    }

    fn minimal_central_ac_params(seer: f64, capacity_w: f64) -> Map<String, Value> {
        let mut p = Map::new();
        p.insert("efficiency_seer".to_string(), json!(seer));
        p.insert("cooling_capacity_w".to_string(), json!(capacity_w));
        p
    }

    #[test]
    fn gas_furnace_builder_produces_typed_config_with_correct_afue() {
        let params = minimal_furnace_params(0.96, 10_000.0);
        let duct_params = DuctDseParams::default();
        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &duct_params)
            .expect("gas furnace builder must not error with valid params");
        assert!(ec.is_typed(), "EquipmentConfig must be typed");
        use hares_equipment::hvac::heating_config::GasFurnaceConfig;
        let cfg: GasFurnaceConfig = ec.typed().expect("must deserialize to GasFurnaceConfig");
        assert!(
            (cfg.afue - 0.96).abs() < 1e-12,
            "afue must be 0.96, got {}",
            cfg.afue
        );
        assert!((cfg.capacity_w - 10_000.0).abs() < 1e-9);
    }

    #[test]
    fn gas_furnace_builder_uses_explicit_heating_airflow() {
        let mut params = minimal_furnace_params(0.96, 24_000.0);
        params.insert("airflow_defect_ratio".to_string(), json!(-0.25));
        params.insert("heating_airflow_cfm".to_string(), json!(1_200.0));

        let duct_params = DuctDseParams {
            zone_id: Some(1),
            zone_type: Some("attic_unvented".to_string()),
            house_volume_m3: 400.0,
            supply_leakage_frac: Some(0.08),
            supply_leakage_cfm25: 0.0,
            supply_cfm25_present: false,
            supply_area_m2: 20.0,
            supply_r_m2_k_w: 0.5,
            supply_ua_w_k: Some(40.0),
            return_leakage_frac: Some(0.05),
            return_leakage_cfm25: 0.0,
            return_cfm25_present: false,
            return_area_m2: 12.0,
            return_r_m2_k_w: 0.5,
            return_ua_w_k: Some(24.0),
            latitude_deg: 40.0,
            longitude_deg: -105.0,
        };
        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &duct_params)
            .expect("gas furnace builder must not error with explicit airflow");
        use hares_equipment::hvac::heating_config::GasFurnaceConfig;
        let cfg: GasFurnaceConfig = ec.typed().expect("must deserialize to GasFurnaceConfig");
        let expected = 1_200.0 * CFM_TO_M3_S / 24_000.0;
        assert!(
            (cfg.ducts.airflow_m3_s_per_w.expect("airflow") - expected).abs() < 1e-12,
            "explicit heating airflow must be converted from CFM to SI and ignore defect ratio"
        );
        assert_eq!(cfg.ducts.duct_zone_id, Some(1));
        assert_eq!(cfg.ducts.duct_zone_type.as_deref(), Some("attic_unvented"));
        assert_eq!(cfg.ducts.duct_supply_ua_w_k, Some(40.0));
        assert_eq!(cfg.ducts.duct_return_ua_w_k, Some(24.0));
        assert_eq!(cfg.ducts.duct_supply_leakage_frac, Some(0.08));
        assert_eq!(cfg.ducts.duct_return_leakage_frac, Some(0.05));
        assert_eq!(cfg.ducts.duct_latitude_deg, Some(40.0));
        assert_eq!(cfg.ducts.duct_longitude_deg, Some(-105.0));
        assert!(
            cfg.ducts.dse_heat.is_none(),
            "HPXML resolves duct geometry rather than precomputing a static DSE"
        );
    }

    #[test]
    fn cfm25_conversion_matches_direct_fraction() {
        let capacity_w = 12_000.0;
        let cfm25 = 100.0;
        let airflow_m3_s_per_w = 400.0 * CFM_TO_M3_S / 12_000.0;
        let fan_flow_m3_s = capacity_w * airflow_m3_s_per_w;
        let fan_flow_cfm = fan_flow_m3_s / CFM_TO_M3_S;
        let expected_fraction = cfm25 / fan_flow_cfm;

        let params_cfm25 = DuctDseParams {
            zone_id: Some(1),
            zone_type: Some("attic_unvented".to_string()),
            house_volume_m3: 400.0,
            supply_leakage_frac: None,
            supply_leakage_cfm25: cfm25,
            supply_cfm25_present: true,
            supply_area_m2: 20.0,
            supply_r_m2_k_w: 0.5,
            supply_ua_w_k: Some(40.0),
            return_leakage_frac: None,
            return_leakage_cfm25: 0.0,
            return_cfm25_present: false,
            return_area_m2: 12.0,
            return_r_m2_k_w: 0.5,
            return_ua_w_k: Some(24.0),
            latitude_deg: 40.0,
            longitude_deg: -105.0,
        };
        let params_direct = DuctDseParams {
            supply_leakage_frac: Some(expected_fraction),
            supply_leakage_cfm25: 0.0,
            supply_cfm25_present: false,
            ..params_cfm25.clone()
        };

        let from_cfm25 =
            compute_duct_config(&params_cfm25, capacity_w, true, Some(airflow_m3_s_per_w)).unwrap();
        let from_direct =
            compute_duct_config(&params_direct, capacity_w, true, Some(airflow_m3_s_per_w))
                .unwrap();

        let resolved_cfm25 = from_cfm25
            .duct_supply_leakage_frac
            .expect("CFM25 leakage resolves to an explicit fraction");
        let resolved_direct = from_direct
            .duct_supply_leakage_frac
            .expect("direct fraction is carried");
        assert!(
            (resolved_cfm25 - resolved_direct).abs() < 1e-12,
            "CFM25-derived fraction ({resolved_cfm25}) must match direct fraction              ({resolved_direct}); expected {expected_fraction}"
        );
        assert!(
            (resolved_cfm25 - expected_fraction).abs() < 1e-12,
            "CFM25 conversion must equal cfm25 / fan_flow_cfm"
        );
        assert_eq!(
            from_cfm25.duct_return_leakage_frac, None,
            "absent return leakage must stay absent instead of becoming zero"
        );
    }

    #[test]
    fn percent_and_fraction_duct_leakage_unaffected_by_cfm25_support() {
        let supply_leak = 0.12;
        let return_leak = 0.06;
        let params = DuctDseParams {
            zone_id: Some(1),
            zone_type: Some("attic_unvented".to_string()),
            house_volume_m3: 400.0,
            supply_leakage_frac: Some(supply_leak),
            supply_leakage_cfm25: 0.0,
            supply_cfm25_present: false,
            supply_area_m2: 20.0,
            supply_r_m2_k_w: 0.5,
            supply_ua_w_k: Some(40.0),
            return_leakage_frac: Some(return_leak),
            return_leakage_cfm25: 0.0,
            return_cfm25_present: false,
            return_area_m2: 12.0,
            return_r_m2_k_w: 0.5,
            return_ua_w_k: Some(24.0),
            latitude_deg: 40.0,
            longitude_deg: -105.0,
        };
        let config = compute_duct_config(&params, 12_000.0, true, None).unwrap();
        assert_eq!(config.duct_supply_leakage_frac, Some(supply_leak));
        assert_eq!(config.duct_return_leakage_frac, Some(return_leak));
        assert_eq!(config.duct_zone_type.as_deref(), Some("attic_unvented"));
        assert_eq!(config.duct_supply_ua_w_k, Some(40.0));
        assert_eq!(config.duct_return_ua_w_k, Some(24.0));
        assert!(config.dse_heat.is_none() && config.dse_cool.is_none());
    }

    /// A static leakage fraction outside [0, 1) is a typed physics error, not
    /// a silent clamp: a programmatic `Building` can carry one, and clamping
    /// would quietly bias the ASHRAE 152 DSE.
    #[test]
    fn compute_duct_config_rejects_out_of_range_static_leakage() {
        for (label, supply, return_leak) in [
            ("supply above one", 1.5, 0.05),
            ("return above one", 0.08, 1.5),
            ("supply below zero", -0.1, 0.05),
        ] {
            let mut params = ducted_dse_params(2);
            params.supply_leakage_frac = Some(supply);
            params.return_leakage_frac = Some(return_leak);
            let err = compute_duct_config(&params, 12_000.0, true, None)
                .expect_err(&format!("{label} must be a typed error"));
            assert!(
                matches!(err, HpxmlError::Equipment(HaresError::Physics(_))),
                "{label}: expected HpxmlError::Equipment(HaresError::Physics), got {err:?}"
            );
        }
    }

    #[test]
    fn near_unit_static_duct_leakage_resolves_explicit_fraction() {
        for leakage in [0.99, 0.999, 0.999999, 1.0 - f64::EPSILON / 2.0] {
            for (supply, return_leak) in [(leakage, 0.05), (0.08, leakage)] {
                let mut params = ducted_dse_params(2);
                params.supply_leakage_frac = Some(supply);
                params.return_leakage_frac = Some(return_leak);

                for is_heating in [true, false] {
                    let config = compute_duct_config(&params, 12_000.0, is_heating, None)
                        .expect("the parser's accepted upper-boundary fraction must resolve");
                    assert_eq!(config.duct_supply_leakage_frac, Some(supply));
                    assert_eq!(config.duct_return_leakage_frac, Some(return_leak));
                }
            }
        }
    }

    #[test]
    fn cfm25_duct_leakage_equal_to_fan_flow_is_rejected() {
        let capacity_w = 12_000.0;
        let explicit_airflow = 400.0 * CFM_TO_M3_S / capacity_w;
        let fan_flow_cfm = capacity_w * explicit_airflow / CFM_TO_M3_S;
        for (supply_cfm25, return_cfm25) in [(fan_flow_cfm, 0.0), (0.0, fan_flow_cfm)] {
            let mut params = ducted_dse_params(2);
            params.supply_leakage_cfm25 = supply_cfm25;
            params.supply_cfm25_present = supply_cfm25 > 0.0;
            params.return_leakage_cfm25 = return_cfm25;
            params.return_cfm25_present = return_cfm25 > 0.0;

            for is_heating in [true, false] {
                let err =
                    compute_duct_config(&params, capacity_w, is_heating, Some(explicit_airflow))
                        .expect_err("leakage equal to the entire fan flow must fail closed");
                assert!(
                    matches!(err, HpxmlError::Equipment(HaresError::Physics(_))),
                    "expected a typed physics error, got {err:?}"
                );
            }
        }
    }

    /// A programmatic `Building` can carry an invalid effective R-value that
    /// no HPXML parse produces; the resolve rejects it before aggregation.
    #[test]
    fn compute_duct_dse_params_rejects_invalid_programmatic_effective_r() {
        for (label, r_eff) in [
            ("zero", 0.0),
            ("negative", -1.0),
            ("not a number", f64::NAN),
            ("positive infinity", f64::INFINITY),
            ("negative infinity", f64::NEG_INFINITY),
        ] {
            let mut measured = duct(DuctType::Supply, 10.0, 6.0);
            measured.id = "SupplyDuct1".to_string();
            measured.effective_r_value_m2_k_w = Some(r_eff);
            let mut building = empty_building(vec![unconditioned_zone(vec![measured])]);
            building.site.latitude_deg = Some(40.0);
            building.site.longitude_deg = Some(-105.0);

            let err = compute_duct_dse_params(&building, None)
                .expect_err(&format!("{label} effective R-value must be rejected"));
            match err {
                HpxmlError::InvalidField {
                    system_id, path, ..
                } => {
                    assert_eq!(system_id, "SupplyDuct1", "{label}: wrong duct");
                    assert_eq!(path, "Ducts/DuctEffectiveRValue", "{label}: wrong path");
                }
                other => panic!("{label}: expected HpxmlError::InvalidField, got {other:?}"),
            }
        }
    }

    /// A programmatic `Building` can carry a negative, `NaN`, or infinite
    /// CFM25 that no HPXML parse produces; the resolve rejects each with a
    /// typed error naming the offending duct instead of converting it.
    #[test]
    fn compute_duct_dse_params_rejects_invalid_programmatic_cfm25() {
        for (label, cfm25) in [
            ("negative", -1.0),
            ("not a number", f64::NAN),
            ("positive infinity", f64::INFINITY),
            ("negative infinity", f64::NEG_INFINITY),
        ] {
            let mut measured = duct(DuctType::Supply, 10.0, 6.0);
            measured.id = "SupplyDuct1".to_string();
            measured.leakage_fraction = None;
            measured.leakage_cfm25 = Some(cfm25);
            let mut building = empty_building(vec![unconditioned_zone(vec![measured])]);
            building.site.latitude_deg = Some(40.0);
            building.site.longitude_deg = Some(-105.0);

            let err = compute_duct_dse_params(&building, None)
                .expect_err(&format!("{label} CFM25 must be rejected"));
            match err {
                HpxmlError::InvalidField { system_id, .. } => assert_eq!(
                    system_id, "SupplyDuct1",
                    "{label}: the error must name the offending duct"
                ),
                other => panic!("{label}: expected HpxmlError::InvalidField, got {other:?}"),
            }
        }
    }

    #[test]
    fn invalid_cfm25_is_rejected_on_a_conditioned_duct() {
        let mut measured = duct(DuctType::Supply, 10.0, 6.0);
        measured.id = "ConditionedDuct1".to_string();
        measured.location = DuctLocation::InsideConditionedSpace;
        measured.leakage_fraction = None;
        measured.leakage_cfm25 = Some(f64::NAN);
        let mut conditioned = conditioned_zone();
        conditioned.duct_systems = vec![measured];
        let building = empty_building(vec![conditioned]);

        let err = compute_duct_dse_params(&building, None)
            .expect_err("every programmatic CFM25 measurement must be validated");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField { ref system_id, .. }
                    if system_id == "ConditionedDuct1"
            ),
            "expected an InvalidField naming the conditioned duct, got {err:?}"
        );
    }

    /// A duct that carries both a stale static fraction and an explicit CFM25
    /// measurement resolves from the CFM25 alone: the same leak must not be
    /// counted twice.
    #[test]
    fn explicit_cfm25_overrides_stale_fraction_on_the_same_duct() {
        let cfm25 = 75.0;
        let mut measured = duct(DuctType::Supply, 10.0, 6.0);
        measured.leakage_fraction = Some(0.3);
        measured.leakage_cfm25 = Some(cfm25);
        let mut building = empty_building(vec![unconditioned_zone(vec![measured])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let params = compute_duct_dse_params(&building, None).expect("CFM25 duct resolves");
        assert_eq!(
            params.supply_leakage_frac, None,
            "the stale static fraction must not join the CFM25 measurement"
        );
        assert_eq!(params.supply_leakage_cfm25, cfm25);
        assert!(params.supply_cfm25_present);
        assert!(!params.return_cfm25_present);
        assert_eq!(params.return_leakage_frac, None);
    }

    /// An explicit `Some(0.0)` CFM25 measurement describes tight ducts and
    /// resolves to an explicit zero fraction, while an absent measurement
    /// stays `None` so equipment init falls back to the zone type's default
    /// leakage class.
    #[test]
    fn explicit_zero_cfm25_stays_distinct_from_absent_leakage() {
        let capacity_w = 12_000.0;
        let mut supply = duct(DuctType::Supply, 20.0, 0.5);
        supply.leakage_fraction = Some(0.3);
        supply.leakage_cfm25 = Some(0.0);
        let mut return_duct = duct(DuctType::Return, 12.0, 0.5);
        return_duct.leakage_fraction = Some(0.2);
        return_duct.leakage_cfm25 = Some(0.0);
        let mut building = empty_building(vec![unconditioned_zone(vec![supply, return_duct])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let explicit_zero =
            compute_duct_dse_params(&building, None).expect("explicit zero CFM25 resolves");
        assert!(explicit_zero.supply_cfm25_present);
        assert!(explicit_zero.return_cfm25_present);
        assert_eq!(explicit_zero.supply_leakage_frac, None);
        assert_eq!(explicit_zero.return_leakage_frac, None);

        let explicit_zero_config = compute_duct_config(&explicit_zero, capacity_w, true, None)
            .expect("an explicit zero CFM25 measurement resolves");
        assert_eq!(
            explicit_zero_config.duct_supply_leakage_frac,
            Some(0.0),
            "explicit zero CFM25 must remain an explicit zero fraction"
        );
        assert_eq!(
            explicit_zero_config.duct_return_leakage_frac,
            Some(0.0),
            "explicit zero CFM25 must remain an explicit zero fraction"
        );

        let absent = DuctDseParams {
            supply_cfm25_present: false,
            return_cfm25_present: false,
            ..explicit_zero.clone()
        };
        let absent_config = compute_duct_config(&absent, capacity_w, true, None)
            .expect("an absent leakage measurement resolves");
        assert_eq!(
            absent_config.duct_supply_leakage_frac, None,
            "absent supply leakage must stay None so init can apply the zone default class"
        );
        assert_eq!(
            absent_config.duct_return_leakage_frac, None,
            "absent return leakage must stay None so init can apply the zone default class"
        );
    }

    /// An unknown duct type with an explicit CFM25 splits the measurement
    /// 50/50 across supply and return and marks both sides present.
    #[test]
    fn unknown_duct_cfm25_splits_across_supply_and_return() {
        let mut unknown = duct(DuctType::Unknown, 10.0, 6.0);
        unknown.leakage_fraction = Some(0.2);
        unknown.leakage_cfm25 = Some(100.0);
        let mut building = empty_building(vec![unconditioned_zone(vec![unknown])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let params = compute_duct_dse_params(&building, None).expect("unknown duct resolves");
        assert_eq!(params.supply_leakage_cfm25, 50.0);
        assert_eq!(params.return_leakage_cfm25, 50.0);
        assert!(params.supply_cfm25_present && params.return_cfm25_present);
        assert_eq!(
            params.supply_leakage_frac, None,
            "the stale fraction is excluded"
        );
        assert_eq!(
            params.return_leakage_frac, None,
            "the stale fraction is excluded"
        );
    }

    /// Independent Percent and CFM25 ducts on one side add their resolved
    /// fractions rather than one overriding the whole side.
    #[test]
    fn independent_percent_and_cfm25_ducts_add_on_one_side() {
        let capacity_w = 12_000.0;
        let explicit_airflow = 400.0 * CFM_TO_M3_S / capacity_w;
        let fan_flow_cfm = capacity_w * explicit_airflow / CFM_TO_M3_S;
        let static_fraction = 0.1;
        let cfm25 = 100.0;

        let mut percent = duct(DuctType::Supply, 10.0, 6.0);
        percent.leakage_fraction = Some(static_fraction);
        let mut measured = duct(DuctType::Supply, 10.0, 6.0);
        measured.leakage_fraction = None;
        measured.leakage_cfm25 = Some(cfm25);
        let mut building = empty_building(vec![unconditioned_zone(vec![percent, measured])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let params = compute_duct_dse_params(&building, None).expect("mixed systems resolve");
        assert_eq!(params.supply_leakage_frac, Some(static_fraction));
        assert_eq!(params.supply_leakage_cfm25, cfm25);
        assert!(params.supply_cfm25_present);

        let mut direct = params.clone();
        direct.supply_leakage_frac = Some(static_fraction + cfm25 / fan_flow_cfm);
        direct.supply_leakage_cfm25 = 0.0;
        direct.supply_cfm25_present = false;

        let mixed = compute_duct_config(&params, capacity_w, true, Some(explicit_airflow))
            .expect("mixed leakage resolves")
            .duct_supply_leakage_frac
            .expect("mixed supply leakage resolves");
        let direct_fraction =
            compute_duct_config(&direct, capacity_w, true, Some(explicit_airflow))
                .expect("direct fraction resolves")
                .duct_supply_leakage_frac
                .expect("direct supply leakage resolves");
        assert!(
            (mixed - direct_fraction).abs() < 1e-12,
            "additive mixed leakage ({mixed}) must match the equivalent direct fraction              ({direct_fraction})"
        );
    }

    /// A static fraction plus a CFM25 measurement that together reach the fan
    /// flow is invalid input, rejected fail-closed.
    #[test]
    fn combined_percent_and_cfm25_fraction_at_or_above_one_fails_closed() {
        let capacity_w = 12_000.0;
        let explicit_airflow = 400.0 * CFM_TO_M3_S / capacity_w;
        let fan_flow_cfm = capacity_w * explicit_airflow / CFM_TO_M3_S;
        let mut params = ducted_dse_params(2);
        params.supply_leakage_frac = Some(0.5);
        params.supply_leakage_cfm25 = fan_flow_cfm * 0.5;
        params.supply_cfm25_present = true;

        let err = compute_duct_config(&params, capacity_w, true, Some(explicit_airflow))
            .expect_err("a combined fraction of one must fail closed");
        assert!(
            matches!(err, HpxmlError::Equipment(HaresError::Physics(_))),
            "expected a typed physics error, got {err:?}"
        );
    }

    #[test]
    fn aggregated_static_duct_leakage_at_one_is_rejected() {
        let mut first = duct(DuctType::Supply, 10.0, 6.0);
        first.leakage_fraction = Some(0.5);
        let mut second = duct(DuctType::Supply, 10.0, 6.0);
        second.leakage_fraction = Some(0.5);
        let mut building = empty_building(vec![unconditioned_zone(vec![first, second])]);
        building.site.latitude_deg = Some(40.0);
        building.site.longitude_deg = Some(-105.0);

        let params = compute_duct_dse_params(&building, None)
            .expect("two individually valid duct fractions resolve");
        assert_eq!(params.supply_leakage_frac, Some(1.0));

        let err = compute_duct_config(&params, 12_000.0, true, None)
            .expect_err("an aggregate that leaks the entire fan flow must fail closed");
        assert!(
            matches!(err, HpxmlError::Equipment(HaresError::Physics(_))),
            "expected a typed physics error, got {err:?}"
        );
    }

    #[test]
    fn duct_programmatic_duplicate_zone_types_are_area_weighted_and_keep_geometry() {
        let capacity_w = 12_000.0;
        let make_params = |zone_type: &str| -> DuctDseParams {
            DuctDseParams {
                zone_id: Some(1),
                zone_type: Some(zone_type.to_string()),
                house_volume_m3: 400.0,
                supply_leakage_frac: None,
                supply_leakage_cfm25: 0.0,
                supply_cfm25_present: false,
                supply_area_m2: 20.0,
                supply_r_m2_k_w: 0.5,
                supply_ua_w_k: Some(40.0),
                return_leakage_frac: None,
                return_leakage_cfm25: 0.0,
                return_cfm25_present: false,
                return_area_m2: 12.0,
                return_r_m2_k_w: 0.5,
                return_ua_w_k: Some(24.0),
                latitude_deg: 40.0,
                longitude_deg: -105.0,
            }
        };

        for zone_type in ["attic_unvented", "unins_basement"] {
            let config = compute_duct_config(&make_params(zone_type), capacity_w, true, None)
                .expect("duct config resolves");
            assert_eq!(config.duct_zone_type.as_deref(), Some(zone_type));
            assert_eq!(
                config.duct_supply_leakage_frac, None,
                "absent leakage must stay None for the dynamic geometry gate and the                  static default-class fallback"
            );
            assert_eq!(config.duct_return_leakage_frac, None);
        }
    }

    /// A `DuctDseParams` with a resolved unconditioned duct zone and an
    /// ASHRAE 152 zone type, the shape `compute_duct_dse_params` produces for
    /// ducts outside conditioned space.
    fn ducted_dse_params(zone_id: u16) -> DuctDseParams {
        DuctDseParams {
            zone_id: Some(zone_id),
            zone_type: Some("attic_unvented".to_string()),
            house_volume_m3: 400.0,
            supply_leakage_frac: Some(0.08),
            supply_leakage_cfm25: 0.0,
            supply_cfm25_present: false,
            supply_area_m2: 20.0,
            supply_r_m2_k_w: 0.5,
            supply_ua_w_k: Some(40.0),
            return_leakage_frac: Some(0.05),
            return_leakage_cfm25: 0.0,
            return_cfm25_present: false,
            return_area_m2: 12.0,
            return_r_m2_k_w: 0.5,
            return_ua_w_k: Some(24.0),
            latitude_deg: 40.0,
            longitude_deg: -105.0,
        }
    }

    /// `compute_duct_config` carries the resolved duct zone and complete
    /// geometry onto both the heating and cooling arms, without precomputing a
    /// static DSE.
    #[test]
    fn compute_duct_config_carries_zone_and_geometry_on_both_arms() {
        let params = ducted_dse_params(2);

        for is_heating in [true, false] {
            let config = compute_duct_config(&params, 12_000.0, is_heating, None)
                .expect("duct config resolves");
            assert_eq!(config.duct_zone_id, Some(2));
            assert_eq!(config.duct_zone_type.as_deref(), Some("attic_unvented"));
            assert_eq!(config.duct_house_volume_m3, Some(400.0));
            assert_eq!(config.duct_supply_ua_w_k, Some(40.0));
            assert_eq!(config.duct_return_ua_w_k, Some(24.0));
            assert_eq!(config.duct_supply_leakage_frac, Some(0.08));
            assert_eq!(config.duct_return_leakage_frac, Some(0.05));
            assert_eq!(config.duct_latitude_deg, Some(40.0));
            assert_eq!(config.duct_longitude_deg, Some(-105.0));
            assert!(config.dse_heat.is_none() && config.dse_cool.is_none());
        }
    }

    /// Absent ducts, conditioned-space ducts (skipped by the resolver, so they
    /// resolve to the default parameters), and a non-positive capacity all
    /// return `DuctConfig::default()`: no DSE and no duct zone. Nothing
    /// deposits duct losses into a zone that was never modeled.
    #[test]
    fn compute_duct_config_returns_default_without_a_duct_zone() {
        let mut conditioned = conditioned_zone();
        conditioned.duct_systems = vec![DuctSystem {
            id: String::new(),
            leakage_fraction: Some(0.0),
            leakage_cfm25: None,
            insulation_r_value_m2_k_w: Some(0.5),
            effective_r_value_m2_k_w: Some(2.0),
            surface_area_m2: Some(10.0),
            location: DuctLocation::InsideConditionedSpace,
            duct_type: DuctType::Supply,
        }];
        let conditioned_params = compute_duct_dse_params(&empty_building(vec![conditioned]), None)
            .expect("conditioned-space ducts resolve to the default parameters");
        assert!(
            conditioned_params.zone_id.is_none() && conditioned_params.zone_type.is_none(),
            "ducts inside conditioned space must resolve to the default parameters"
        );

        for (label, params, capacity_w) in [
            ("absent ducts", DuctDseParams::default(), 12_000.0),
            ("conditioned-space ducts", conditioned_params, 12_000.0),
            ("zero capacity", ducted_dse_params(2), 0.0),
            ("negative capacity", ducted_dse_params(2), -12_000.0),
        ] {
            for is_heating in [true, false] {
                let config = compute_duct_config(&params, capacity_w, is_heating, None)
                    .unwrap_or_else(|err| panic!("{label} must resolve: {err}"));
                assert_eq!(
                    config,
                    DuctConfig::default(),
                    "{label} (heating={is_heating}) must return the default duct config"
                );
            }
        }
    }

    /// A zero axis load fraction leaves only the positive-capacity
    /// placeholder the constructor requires. The builder must not derive a
    /// duct DSE from it: an absolute CFM25 leakage against a 1 Btu/h fan flow
    /// resolves far outside [0, 1) and would fail the whole build. The
    /// placeholder axis takes the no-duct path; a served twin keeps its
    /// resolved dynamic geometry.
    #[test]
    fn zero_axis_fraction_builders_skip_duct_geometry() {
        let mut duct_params = ducted_dse_params(2);
        duct_params.supply_leakage_cfm25 = 75.0;
        duct_params.supply_cfm25_present = true;
        duct_params.return_leakage_cfm25 = 25.0;
        duct_params.return_cfm25_present = true;

        // The 1 Btu/h positive floor the autosize skip leaves on the spec.
        let floor_w = 0.293_071_07;

        let mut cooling_params = minimal_central_ac_params(16.0, floor_w);
        cooling_params.insert("fraction_load_served".to_string(), json!(0.0));
        let cooling = try_build_central_ac_config("Air Conditioner", &cooling_params, &duct_params)
            .expect("a zero-fraction cooler must build without a duct DSE error");
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cooling: CentralAirConditionerConfig = cooling.typed().expect("typed central AC");
        assert!(
            cooling.duct.duct_zone_id.is_none()
                && cooling.duct.duct_supply_ua_w_k.is_none()
                && cooling.duct.dse_cool.is_none(),
            "a zero-fraction cooler must take the no-duct path"
        );

        let mut heating_params = minimal_furnace_params(0.96, floor_w);
        heating_params.insert("fraction_load_served".to_string(), json!(0.0));
        let heating = try_build_gas_furnace_config("Gas Furnace", &heating_params, &duct_params)
            .expect("a zero-fraction furnace must build without a duct DSE error");
        use hares_equipment::hvac::heating_config::GasFurnaceConfig;
        let heating: GasFurnaceConfig = heating.typed().expect("typed gas furnace");
        assert!(
            heating.ducts.duct_zone_id.is_none()
                && heating.ducts.duct_supply_ua_w_k.is_none()
                && heating.ducts.dse_heat.is_none(),
            "a zero-fraction furnace must take the no-duct path"
        );

        // A served twin keeps the DSE its real capacity produces.
        let served_cooling = try_build_central_ac_config(
            "Air Conditioner",
            &minimal_central_ac_params(16.0, 12_000.0),
            &duct_params,
        )
        .expect("the served cooler builds");
        let served_cooling: CentralAirConditionerConfig =
            served_cooling.typed().expect("typed central AC");
        assert!(
            served_cooling.duct.duct_zone_id == Some(2)
                && served_cooling.duct.duct_supply_ua_w_k == Some(40.0),
            "a served cooler must keep the resolved dynamic duct geometry"
        );

        let served_heating = try_build_gas_furnace_config(
            "Gas Furnace",
            &minimal_furnace_params(0.96, 10_000.0),
            &duct_params,
        )
        .expect("the served furnace builds");
        let served_heating: GasFurnaceConfig = served_heating.typed().expect("typed gas furnace");
        assert!(
            served_heating.ducts.duct_zone_id == Some(2)
                && served_heating.ducts.duct_supply_ua_w_k == Some(40.0),
            "a served furnace must keep the resolved dynamic duct geometry"
        );
    }

    /// Heat-pump runtime and autosizing resolve an axis fraction from the
    /// axis-specific key, then the generic key, with an explicit null axis
    /// treated as unset. The duct guard must use that same effective fraction
    /// rather than deriving a DSE from the zero-load placeholder capacity.
    #[test]
    fn heat_pump_duct_geometry_uses_the_effective_axis_fraction() {
        let mut duct_params = ducted_dse_params(2);
        duct_params.supply_leakage_cfm25 = 75.0;
        duct_params.supply_cfm25_present = true;
        duct_params.return_leakage_cfm25 = 25.0;
        duct_params.return_cfm25_present = true;
        let floor_w = 0.293_071_07;

        let heater_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(floor_w)),
            ("cooling_capacity_w".to_string(), json!(floor_w)),
            ("efficiency_hspf".to_string(), json!(8.5)),
            ("fraction_load_served".to_string(), json!(0.0)),
        ]);
        let heater =
            try_build_heat_pump_heater_config("ASHP Heater", &heater_params, &duct_params, false);

        let cooler_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(floor_w)),
            ("cooling_capacity_w".to_string(), json!(floor_w)),
            ("efficiency_seer".to_string(), json!(14.0)),
            ("fraction_cooling_load_served".to_string(), Value::Null),
            ("fraction_load_served".to_string(), json!(0.0)),
        ]);
        let cooler =
            try_build_heat_pump_cooler_config("ASHP Cooler", &cooler_params, &duct_params, false);

        assert!(
            heater.is_ok() && cooler.is_ok(),
            "zero effective fractions must skip duct DSE; heater={heater:?}; cooler={cooler:?}"
        );
        let heater: HeatPumpHeaterConfig = heater.unwrap().typed().expect("typed ASHP heater");
        let cooler: HeatPumpCoolerConfig = cooler.unwrap().typed().expect("typed ASHP cooler");
        assert!(heater.common.duct.duct_zone_id.is_none());
        assert!(heater.common.duct.duct_supply_ua_w_k.is_none());
        assert!(cooler.common.duct.duct_zone_id.is_none());
        assert!(cooler.common.duct.duct_supply_ua_w_k.is_none());
    }

    /// Every ducted builder carries the resolved duct zone onto its typed
    /// config, so the equipment routes duct losses into the modeled
    /// unconditioned duct zone on the real HPXML path.
    #[test]
    fn ducted_builders_carry_the_resolved_duct_zone_id() {
        let duct_params = ducted_dse_params(2);

        let gas = try_build_gas_furnace_config(
            "Gas Furnace",
            &minimal_furnace_params(0.96, 10_000.0),
            &duct_params,
        )
        .expect("gas furnace builds");
        let gas: GasFurnaceConfig = gas.typed().expect("typed gas furnace");
        assert_eq!(gas.ducts.duct_zone_id, Some(2), "gas furnace duct zone");

        let electric_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("efficiency_cop".to_string(), json!(1.0)),
        ]);
        let electric =
            try_build_electric_furnace_config("Electric Furnace", &electric_params, &duct_params)
                .expect("electric furnace builds");
        let electric: ElectricFurnaceConfig = electric.typed().expect("typed electric furnace");
        assert_eq!(
            electric.ducts.duct_zone_id,
            Some(2),
            "electric furnace duct zone"
        );

        let ac = try_build_central_ac_config(
            "Air Conditioner",
            &minimal_central_ac_params(16.0, 12_000.0),
            &duct_params,
        )
        .expect("central AC builds");
        let ac: CentralAirConditionerConfig = ac.typed().expect("typed central AC");
        assert_eq!(ac.duct.duct_zone_id, Some(2), "central AC duct zone");

        let heater_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(12_000.0)),
            ("cooling_capacity_w".to_string(), json!(12_000.0)),
            ("efficiency_hspf".to_string(), json!(8.5)),
        ]);
        let heater =
            try_build_heat_pump_heater_config("ASHP Heater", &heater_params, &duct_params, false)
                .expect("ASHP heater builds");
        let heater: HeatPumpHeaterConfig = heater.typed().expect("typed ASHP heater");
        assert_eq!(
            heater.common.duct.duct_zone_id,
            Some(2),
            "ASHP heater duct zone"
        );

        let cooler_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(12_000.0)),
            ("cooling_capacity_w".to_string(), json!(12_000.0)),
            ("efficiency_seer".to_string(), json!(14.0)),
        ]);
        let cooler =
            try_build_heat_pump_cooler_config("ASHP Cooler", &cooler_params, &duct_params, false)
                .expect("ASHP cooler builds");
        let cooler: HeatPumpCoolerConfig = cooler.typed().expect("typed ASHP cooler");
        assert_eq!(
            cooler.common.duct.duct_zone_id,
            Some(2),
            "ASHP cooler duct zone"
        );
    }

    /// The post-autosize typed-config rebuild re-runs the builder with the
    /// same resolved `DuctDseParams`, so the duct zone survives the capacity
    /// substitution rather than reverting to `None`.
    #[test]
    fn autosize_rebuild_preserves_the_resolved_duct_zone_id() {
        let duct_params = ducted_dse_params(2);
        let mut params = minimal_furnace_params(0.96, 10_000.0);
        params.insert("zone_id".to_string(), json!(1u16));

        let rebuilt = rebuild_hvac_typed_config("Gas Furnace", &params, &duct_params)
            .expect("the autosize rebuild succeeds");
        let cfg: GasFurnaceConfig = rebuilt.typed().expect("typed gas furnace");
        assert_eq!(
            cfg.ducts.duct_zone_id,
            Some(2),
            "the autosize rebuild must preserve the resolved duct zone"
        );
        assert_eq!(cfg.ducts.duct_zone_type.as_deref(), Some("attic_unvented"));
        assert_eq!(cfg.ducts.duct_supply_ua_w_k, Some(40.0));
        assert_eq!(cfg.ducts.duct_return_ua_w_k, Some(24.0));
        assert_eq!(cfg.ducts.duct_supply_leakage_frac, Some(0.08));
        assert_eq!(cfg.ducts.duct_return_leakage_frac, Some(0.05));
        assert!(
            cfg.ducts.dse_heat.is_none(),
            "the autosize rebuild resolves geometry rather than precomputing a static DSE"
        );
    }

    #[test]
    fn central_ac_builder_produces_typed_config_with_correct_eir() {
        let params = minimal_central_ac_params(16.0, 12_000.0);
        let duct_params = DuctDseParams::default();
        let ec = try_build_central_ac_config("Air Conditioner", &params, &duct_params)
            .expect("central AC builder must succeed with valid params");
        assert!(ec.is_typed(), "EquipmentConfig must be typed");
        assert_eq!(
            ec.ochre_class, "Air Conditioner",
            "ochre_class must match registry key"
        );
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        let expected_eir = 3.412_141_633_f64 / 16.0_f64;
        assert!(
            (cfg.eir - expected_eir).abs() < 1e-12,
            "eir must equal 3.412141633/16={expected_eir:.9}, got {}",
            cfg.eir
        );
        assert!((cfg.capacity_w - 12_000.0).abs() < 1e-9);
    }

    #[test]
    fn central_ac_builder_propagates_curve_bounds() {
        let mut params = minimal_central_ac_params(16.0, 12_000.0);
        params.insert("biquadratic_x1_min".to_string(), json!(12.0));
        params.insert("biquadratic_x1_max".to_string(), json!(24.0));
        params.insert("biquadratic_x2_min".to_string(), json!(18.0));
        params.insert("biquadratic_x2_max".to_string(), json!(50.0));
        params.insert("ff_min".to_string(), json!(0.5));
        params.insert("ff_max".to_string(), json!(1.0));
        params.insert("plf_min".to_string(), json!(0.6));
        params.insert("plf_max".to_string(), json!(1.0));
        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("central AC builder must succeed");
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        assert_eq!(cfg.biquadratic_x1_min, Some(12.0));
        assert_eq!(cfg.biquadratic_x1_max, Some(24.0));
        assert_eq!(cfg.biquadratic_x2_min, Some(18.0));
        assert_eq!(cfg.biquadratic_x2_max, Some(50.0));
        assert_eq!(cfg.ff_min, Some(0.5));
        assert_eq!(cfg.ff_max, Some(1.0));
        assert_eq!(cfg.plf_min, Some(0.6));
        assert_eq!(cfg.plf_max, Some(1.0));
    }

    #[test]
    fn airflow_defect_ratio_uses_install_quality_delta_semantics() {
        let mut params = minimal_central_ac_params(16.0, 12_000.0);
        params.insert("airflow_defect_ratio".to_string(), json!(0.0));
        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("central AC builder must succeed");
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        let nominal = 400.0_f64 * CFM_TO_M3_S / W_PER_TON;
        assert!((cfg.airflow_m3_s_per_w.expect("airflow") - nominal).abs() < 1e-12);

        params.insert("airflow_defect_ratio".to_string(), json!(-0.25));
        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("central AC builder must succeed");
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        let expected = nominal * 0.75;
        assert!((cfg.airflow_m3_s_per_w.expect("airflow") - expected).abs() < 1e-12);
    }

    #[test]
    fn explicit_cooling_airflow_cfm_overrides_defect_ratio_scaling() {
        let mut params = minimal_central_ac_params(16.0, 12_000.0);
        params.insert("airflow_defect_ratio".to_string(), json!(-0.25));
        params.insert("cooling_airflow_cfm".to_string(), json!(1_500.0));
        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("central AC builder must succeed");
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        let expected = 1_500.0 * CFM_TO_M3_S / 12_000.0;
        assert!((cfg.airflow_m3_s_per_w.expect("airflow") - expected).abs() < 1e-12);
    }

    #[test]
    fn parse_hvac_setpoint_params_reads_realistic_control_xml() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <HVACPlant>
                    <HVACControl>
                      <extension>
                        <WeekdaySetpointTempsHeatingSeason>
                          66,66,66,66,66,66,68,70,70,70,70,70,70,70,70,70,70,68,66,66,66,66,66,66
                        </WeekdaySetpointTempsHeatingSeason>
                        <WeekendSetpointTempsHeatingSeason>
                          66,66,66,66,66,66,67,67,69,69,69,69,69,69,69,69,69,69,66,66,66,66,66,66
                        </WeekendSetpointTempsHeatingSeason>
                        <WeekdaySetpointTempsCoolingSeason>
                          80,80,80,80,80,80,78,76,76,76,76,76,76,76,76,76,76,76,78,80,80,80,80,80
                        </WeekdaySetpointTempsCoolingSeason>
                        <WeekendSetpointTempsCoolingSeason>
                          80,80,80,80,80,80,79,79,77,77,77,77,77,77,77,77,77,77,80,80,80,80,80,80
                        </WeekendSetpointTempsCoolingSeason>
                      </extension>
                    </HVACControl>
                  </HVACPlant>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details node must exist");

        let params = parse_hvac_setpoint_params(details).expect("setpoints parse");
        let mut map = Map::new();
        for (key, value) in params {
            map.insert(key, value);
        }

        let source: ScheduleSourceConfig = serde_json::from_value(
            map.get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");

        match source {
            ScheduleSourceConfig::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            } => {
                assert!((weekday[0] - conv::temperature_f_to_c(66.0)).abs() < 1e-9);
                assert!((weekday[8] - conv::temperature_f_to_c(70.0)).abs() < 1e-9);
                assert!((weekend[6] - conv::temperature_f_to_c(67.0)).abs() < 1e-9);
                assert_eq!(month_multipliers, [1.0; 12]);
                assert_eq!(max_value, 1.0);
            }
            other => panic!("expected DailyProfile source, got {other:?}"),
        }
    }

    #[test]
    fn parse_hvac_setpoint_params_reconciles_inverted_setpoints_to_midpoint() {
        // Inverted setpoints: heating=72°F (22.2 °C), cooling=68°F (20.0 °C).
        // OpenStudio-HPXML moves both axes to the exact midpoint (21.111 °C).
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <HVACPlant>
                    <HVACControl>
                      <extension>
                        <WeekdaySetpointTempsHeatingSeason>
                          72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72
                        </WeekdaySetpointTempsHeatingSeason>
                        <WeekendSetpointTempsHeatingSeason>
                          72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72
                        </WeekendSetpointTempsHeatingSeason>
                        <WeekdaySetpointTempsCoolingSeason>
                          68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68
                        </WeekdaySetpointTempsCoolingSeason>
                        <WeekendSetpointTempsCoolingSeason>
                          68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68,68
                        </WeekendSetpointTempsCoolingSeason>
                      </extension>
                    </HVACControl>
                  </HVACPlant>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details node must exist");

        let params = parse_hvac_setpoint_params(details).expect("setpoints parse");
        let mut map = Map::new();
        for (key, value) in params {
            map.insert(key, value);
        }

        let heating_source: ScheduleSourceConfig = serde_json::from_value(
            map.get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");
        let cooling_source: ScheduleSourceConfig = serde_json::from_value(
            map.get("cooling_setpoint_source")
                .cloned()
                .expect("cooling_setpoint_source must be present"),
        )
        .expect("cooling_setpoint_source must deserialize");

        let (heating_weekday, heating_weekend) = match heating_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => (weekday, weekend),
            other => panic!("expected heating DailyProfile source, got {other:?}"),
        };
        let (cooling_weekday, cooling_weekend) = match cooling_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => (weekday, weekend),
            other => panic!("expected cooling DailyProfile source, got {other:?}"),
        };

        // Midpoint of 72 °F (22.222 °C) and 68 °F (20.0 °C) is 21.111 °C, and
        // both axes move to it.
        let expected_midpoint_c =
            0.5 * (conv::temperature_f_to_c(72.0) + conv::temperature_f_to_c(68.0));

        for h in 0..24 {
            assert!(
                (heating_weekday[h] - expected_midpoint_c).abs() < 1e-9,
                "weekday hour {h}: heating={} expected={}",
                heating_weekday[h],
                expected_midpoint_c,
            );
            assert!(
                (cooling_weekday[h] - expected_midpoint_c).abs() < 1e-9,
                "weekday hour {h}: cooling={} expected={}",
                cooling_weekday[h],
                expected_midpoint_c,
            );
            assert!(
                (heating_weekend[h] - expected_midpoint_c).abs() < 1e-9,
                "weekend hour {h}: heating={} expected={}",
                heating_weekend[h],
                expected_midpoint_c,
            );
            assert!(
                (cooling_weekend[h] - expected_midpoint_c).abs() < 1e-9,
                "weekend hour {h}: cooling={} expected={}",
                cooling_weekend[h],
                expected_midpoint_c,
            );
        }
    }

    /// A valid non-inverted pair narrower than the thermostat's old 2 °C
    /// hardcoded gap passes through verbatim: only strict inversions move.
    #[test]
    fn parse_hvac_setpoint_params_preserves_narrow_non_inverted_setpoints() {
        // 75 F / 78 F on bldg0352714: gap ~1.67 °C, not inverted.
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <HVACPlant>
                    <HVACControl>
                      <extension>
                        <WeekdaySetpointTempsHeatingSeason>
                          75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75
                        </WeekdaySetpointTempsHeatingSeason>
                        <WeekendSetpointTempsHeatingSeason>
                          75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75,75
                        </WeekendSetpointTempsHeatingSeason>
                        <WeekdaySetpointTempsCoolingSeason>
                          78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78
                        </WeekdaySetpointTempsCoolingSeason>
                        <WeekendSetpointTempsCoolingSeason>
                          78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78,78
                        </WeekendSetpointTempsCoolingSeason>
                      </extension>
                    </HVACControl>
                  </HVACPlant>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details node must exist");

        let params = parse_hvac_setpoint_params(details).expect("setpoints parse");
        let map: Map<String, Value> = params.into_iter().collect();
        assert!(
            !map.contains_key("setpoints_reconciled"),
            "a non-inverted pair must not record a reconciliation"
        );

        let heating_source: ScheduleSourceConfig = serde_json::from_value(
            map.get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");
        let cooling_source: ScheduleSourceConfig = serde_json::from_value(
            map.get("cooling_setpoint_source")
                .cloned()
                .expect("cooling_setpoint_source must be present"),
        )
        .expect("cooling_setpoint_source must deserialize");
        let (heating_weekday, _) = match heating_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => (weekday, weekend),
            other => panic!("expected heating DailyProfile source, got {other:?}"),
        };
        let (cooling_weekday, _) = match cooling_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => (weekday, weekend),
            other => panic!("expected cooling DailyProfile source, got {other:?}"),
        };

        let heating_c = conv::temperature_f_to_c(75.0);
        let cooling_c = conv::temperature_f_to_c(78.0);
        for h in 0..24 {
            assert!(
                (heating_weekday[h] - heating_c).abs() < 1e-9,
                "weekday hour {h}: the 75 F heating setpoint must pass through verbatim",
            );
            assert!(
                (cooling_weekday[h] - cooling_c).abs() < 1e-9,
                "weekday hour {h}: the 78 F cooling setpoint must pass through verbatim",
            );
        }
    }

    #[test]
    fn apply_building_setpoint_profiles_reconciles_inverted_setpoints_to_midpoint() {
        // Swapped: heating=22 °C, cooling=20 °C -- both move to the midpoint 21 °C.
        let heating_weekday = [22.0f64; 24];
        let heating_weekend = [22.0f64; 24];
        let cooling_weekday = [20.0f64; 24];
        let cooling_weekend = [20.0f64; 24];
        let building = building_with_setpoint_profiles(
            heating_weekday,
            heating_weekend,
            cooling_weekday,
            cooling_weekend,
        );

        let mut params = Map::new();
        apply_building_setpoint_profiles(&building, &mut params, true, true)
            .expect("the in-band profiles distribute");

        let heating_source: ScheduleSourceConfig = serde_json::from_value(
            params
                .get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");
        let cooling_source: ScheduleSourceConfig = serde_json::from_value(
            params
                .get("cooling_setpoint_source")
                .cloned()
                .expect("cooling_setpoint_source must be present"),
        )
        .expect("cooling_setpoint_source must deserialize");

        if let ScheduleSourceConfig::DailyProfile {
            weekday: h_wd,
            weekend: h_we,
            ..
        } = heating_source
        {
            if let ScheduleSourceConfig::DailyProfile {
                weekday: c_wd,
                weekend: c_we,
                ..
            } = cooling_source
            {
                for h in 0..24 {
                    // Both axes moved to the exact midpoint 21 °C.
                    assert!((h_wd[h] - 21.0).abs() < 1e-9);
                    assert!((c_wd[h] - 21.0).abs() < 1e-9);
                    assert!((h_we[h] - 21.0).abs() < 1e-9);
                    assert!((c_we[h] - 21.0).abs() < 1e-9);
                }
            } else {
                panic!("expected cooling DailyProfile source");
            }
        } else {
            panic!("expected heating DailyProfile source");
        }
    }

    #[test]
    fn building_setpoint_profiles_are_emitted_as_typed_sources() {
        let heating_weekday = [20.0f64; 24];
        let heating_weekend = [19.0f64; 24];
        let cooling_weekday = [26.0f64; 24];
        let cooling_weekend = [25.0f64; 24];
        let building = building_with_setpoint_profiles(
            heating_weekday,
            heating_weekend,
            cooling_weekday,
            cooling_weekend,
        );

        let mut params = Map::new();
        apply_building_setpoint_profiles(&building, &mut params, true, true)
            .expect("the in-band profiles distribute");

        let heating_source: ScheduleSourceConfig = serde_json::from_value(
            params
                .get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");
        let cooling_source: ScheduleSourceConfig = serde_json::from_value(
            params
                .get("cooling_setpoint_source")
                .cloned()
                .expect("cooling_setpoint_source must be present"),
        )
        .expect("cooling_setpoint_source must deserialize");

        match heating_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => {
                assert_eq!(weekday[0], 20.0);
                assert_eq!(weekend[0], 19.0);
            }
            other => panic!("expected heating DailyProfile source, got {other:?}"),
        }
        match cooling_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => {
                assert_eq!(weekday[0], 26.0);
                assert_eq!(weekend[0], 25.0);
            }
            other => panic!("expected cooling DailyProfile source, got {other:?}"),
        }
        assert!(!params.contains_key("heating_weekday_setpoints_c"));
        assert!(!params.contains_key("cooling_weekday_setpoints_c"));
    }

    #[test]
    fn room_ac_builder_rejects_seer_as_eer_substitute() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(3_500.0));
        params.insert("efficiency_seer".to_string(), json!(12.0));
        // No EER present -- must error rather than silently substituting SEER.
        let err = try_build_room_ac_config("Room AC", &params)
            .expect_err("room AC builder must not accept SEER as EER substitute");
        assert!(
            matches!(&err, HpxmlError::MissingField { path, .. } if *path == "CoolingSystem/AnnualCoolingEfficiency"),
            "expected MissingField naming the efficiency element, got: {err}"
        );
    }

    #[test]
    fn room_ac_builder_succeeds_with_eer() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(3_500.0));
        params.insert("efficiency_eer".to_string(), json!(10.5));
        let ec = try_build_room_ac_config("Room AC", &params)
            .expect("room AC builder must succeed when EER is present");
        assert!(ec.is_typed());
        use hares_equipment::hvac::cooling_config::RoomAcConfig;
        let cfg: RoomAcConfig = ec.typed().expect("must deserialize to RoomAcConfig");
        let expected_eir = 3.412_141_633_f64 / 10.5_f64;
        assert!((cfg.eir - expected_eir).abs() < 1e-12);
        assert_eq!(
            cfg.fan_power_w_per_m3_s, None,
            "HPXML Room AC resolution leaves separate blower power absent: the \
             whole-unit rating already includes the condenser fan"
        );
    }

    #[test]
    fn room_ac_builder_propagates_shr_from_params() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(3_500.0));
        params.insert("efficiency_eer".to_string(), json!(10.5));
        params.insert("shr".to_string(), json!(0.82));
        let ec = try_build_room_ac_config("Room AC", &params)
            .expect("room AC builder must succeed when EER and SHR are present");
        use hares_equipment::hvac::cooling_config::RoomAcConfig;
        let cfg: RoomAcConfig = ec.typed().expect("must deserialize to RoomAcConfig");
        assert_eq!(
            cfg.shr,
            Some(0.82),
            "shr should be Some(0.82) when params[\"shr\"] = 0.82, got {:?}",
            cfg.shr
        );
    }

    #[test]
    fn room_ac_builder_shr_is_none_when_not_in_params() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(3_500.0));
        params.insert("efficiency_eer".to_string(), json!(10.5));
        // No "shr" key in params — SensibleHeatFraction absent from HPXML element.
        let ec = try_build_room_ac_config("Room AC", &params)
            .expect("room AC builder must succeed without SHR");
        use hares_equipment::hvac::cooling_config::RoomAcConfig;
        let cfg: RoomAcConfig = ec.typed().expect("must deserialize to RoomAcConfig");
        assert_eq!(
            cfg.shr, None,
            "shr should be None when SensibleHeatFraction is absent"
        );
    }

    #[test]
    fn canonical_cooling_name_maps_mini_split_to_mshp_cooler() {
        // Mini-split cooling-only systems must map to MSHP Cooler (SEER-based,
        // 4-speed variable-speed), not Room AC (EER-based, single-speed only).
        // OCHRE applies the same mapping (equipment.py:24).
        let name = canonical_hvac_cooling_name("mini-split", FuelType::Electric)
            .expect("mini-split must resolve to a known cooling name");
        assert_eq!(
            name, "MSHP Cooler",
            "mini-split CoolingSystem must map to MSHP Cooler, not Room AC"
        );
    }

    #[test]
    fn canonical_cooling_name_maps_room_ac() {
        let name = canonical_hvac_cooling_name("room air conditioner", FuelType::Electric)
            .expect("room AC must resolve");
        assert_eq!(name, "Room AC");
    }

    #[test]
    fn canonical_cooling_name_maps_central_ac() {
        let name = canonical_hvac_cooling_name("central air conditioner", FuelType::Electric)
            .expect("central AC must resolve");
        assert_eq!(name, "Air Conditioner");
    }

    #[test]
    fn heat_pump_cooler_builder_honors_declared_minisplit_speeds() {
        let build = |n_speeds: u64, mode: Option<&str>| {
            let mut params = Map::new();
            params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
            params.insert("efficiency_seer".to_string(), json!(18.0));
            params.insert("number_of_speeds".to_string(), json!(n_speeds));
            if let Some(mode) = mode {
                params.insert("speed_control_mode".to_string(), json!(mode));
            }
            let ec = try_build_heat_pump_cooler_config(
                "MSHP Cooler",
                &params,
                &DuctDseParams::default(),
                true,
            )
            .expect("MSHP cooler typed config should be built");
            use hares_equipment::hvac::heat_pump_config::HeatPumpCoolerConfig;
            ec.typed::<HeatPumpCoolerConfig>()
                .expect("typed cooler config")
        };

        let two = build(2, Some("two_speed"));
        assert!(two.common.is_mini_split);
        assert_eq!(two.common.number_of_speeds, 2);
        assert_eq!(
            two.common.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint)
        );
        assert_eq!(two.effective_number_of_speeds(), 2);

        let single = build(1, Some("single_speed"));
        assert_eq!(single.common.number_of_speeds, 1);
        assert_eq!(
            single.common.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(single.effective_number_of_speeds(), 1);

        // No declared mode: the mini-split keeps its four-speed default.
        let variable = build(4, None);
        assert_eq!(variable.common.number_of_speeds, 4);
        assert_eq!(variable.common.speed_control_mode, None);
        assert_eq!(variable.effective_number_of_speeds(), 4);
    }

    #[test]
    fn heat_pump_cooler_builder_propagates_stage_shrs() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_seer".to_string(), json!(18.0));
        params.insert("number_of_speeds".to_string(), json!(2));
        params.insert("shr_0".to_string(), json!(0.81));
        params.insert("shr_1".to_string(), json!(0.74));
        let ec = try_build_heat_pump_cooler_config(
            "ASHP Cooler",
            &params,
            &DuctDseParams::default(),
            false,
        )
        .expect("ASHP cooler typed config should be built");

        use hares_equipment::hvac::heat_pump_config::HeatPumpCoolerConfig;
        let cfg: HeatPumpCoolerConfig = ec.typed().expect("typed cooler config");
        assert_eq!(cfg.common.number_of_speeds, 2);
        assert_eq!(cfg.stage_shrs, Some(vec![0.81, 0.74]));
    }

    #[test]
    fn heat_pump_heater_builder_propagates_lockout_fields() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_hspf".to_string(), json!(8.5));
        params.insert("hp_lockout_temp_c".to_string(), json!(-12.0));
        params.insert("er_lockout_temp_c".to_string(), json!(2.0));
        params.insert("max_oat_supplemental_c".to_string(), json!(18.0));
        params.insert("er_setpoint_offset_c".to_string(), json!(1.4));
        params.insert("er_hard_lockout_time_s".to_string(), json!(600.0));

        let ec = try_build_heat_pump_heater_config(
            "ASHP Heater",
            &params,
            &DuctDseParams::default(),
            false,
        )
        .expect("ASHP heater typed config should be built");

        use hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig;
        let cfg: HeatPumpHeaterConfig = ec.typed().expect("typed heater config");
        assert_eq!(cfg.hp_lockout_temp_c, Some(-12.0));
        assert_eq!(cfg.er_lockout_temp_c, Some(2.0));
        assert_eq!(cfg.max_oat_supplemental_c, Some(18.0));
        assert_eq!(cfg.er_setpoint_offset_c, Some(1.4));
        assert_eq!(cfg.er_hard_lockout_time_s, Some(600.0));
    }

    #[test]
    fn ideal_hvac_builder_produces_typed_config() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(9_000.0));
        params.insert("cooling_capacity_w".to_string(), json!(8_000.0));
        params.insert("heating_efficiency".to_string(), json!(0.95));
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert("fraction_load_served".to_string(), json!(0.9));
        let ec = try_build_ideal_hvac_config("Ideal HVAC", &params)
            .expect("Ideal HVAC typed config should be built");

        use hares_equipment::hvac::heating_config::IdealHvacConfig;
        let cfg: IdealHvacConfig = ec.typed().expect("typed ideal config");
        assert_eq!(cfg.heating_capacity_w, Some(9_000.0));
        assert_eq!(cfg.cooling_capacity_w, Some(8_000.0));
        assert_eq!(cfg.fraction_heating_load_served, Some(0.9));
        assert_eq!(cfg.fraction_cooling_load_served, Some(0.9));
    }

    #[test]
    fn ideal_hvac_builder_preserves_distinct_axis_fractions() {
        let mut params = Map::new();
        params.insert("fraction_load_served".to_string(), json!(0.9));
        params.insert("fraction_heating_load_served".to_string(), json!(0.9));
        params.insert("fraction_cooling_load_served".to_string(), json!(0.8));

        let ec = try_build_ideal_hvac_config("Ideal HVAC", &params)
            .expect("Ideal HVAC typed config should be built");

        use hares_equipment::hvac::heating_config::IdealHvacConfig;
        let cfg: IdealHvacConfig = ec.typed().expect("typed ideal config");
        assert_eq!(cfg.fraction_heating_load_served, Some(0.9));
        assert_eq!(
            cfg.fraction_cooling_load_served,
            Some(0.8),
            "the rebuild must not erase the cooling channel's distinct declaration"
        );
    }

    #[test]
    fn ideal_hvac_builder_preserves_heating_only_thermostat_source() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(9_000.0));
        params.insert(
            "heating_setpoint_source".to_string(),
            daily_profile_source([19.5; 24], [19.5; 24]),
        );

        let ec = try_build_ideal_hvac_config("Ideal HVAC", &params)
            .expect("Ideal HVAC typed config should be built");

        use hares_equipment::hvac::heating_config::IdealHvacConfig;
        let cfg: IdealHvacConfig = ec.typed().expect("typed ideal config");
        assert_eq!(cfg.setpoint.heating_setpoint_c, Some(19.5));
        assert_eq!(
            cfg.setpoint.heating_setpoint_source,
            Some(ScheduleSourceConfig::DailyProfile {
                weekday: [19.5; 24],
                weekend: [19.5; 24],
                month_multipliers: [1.0; 12],
                max_value: 1.0,
            })
        );
        assert_eq!(cfg.setpoint.cooling_setpoint_c, None);
        assert_eq!(cfg.setpoint.cooling_setpoint_source, None);
    }

    #[test]
    fn ideal_hvac_builder_parses_daily_profile_setpoint_source() {
        let building =
            building_with_setpoint_profiles([20.0; 24], [19.0; 24], [26.0; 24], [25.0; 24]);
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(9_000.0));
        apply_building_setpoint_profiles(&building, &mut params, true, true)
            .expect("the in-band profiles distribute");
        let ec = try_build_ideal_hvac_config("Ideal HVAC", &params)
            .expect("Ideal HVAC typed config should be built");

        use hares_equipment::hvac::heating_config::IdealHvacConfig;
        let cfg: IdealHvacConfig = ec.typed().expect("typed ideal config");
        match cfg.setpoint.heating_setpoint_source {
            Some(ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            }) => {
                assert_eq!(weekday[0], 20.0);
                assert_eq!(weekend[0], 19.0);
            }
            other => panic!("expected DailyProfile setpoint source, got {other:?}"),
        }
        assert_eq!(cfg.setpoint.heating_setpoint_c, Some(20.0));
        assert_eq!(cfg.setpoint.cooling_setpoint_c, Some(26.0));
    }

    #[test]
    fn central_ac_builder_parses_column_ref_setpoint_source() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert(
            "heating_setpoint_source".to_string(),
            setpoint_source_value(ScheduleSourceConfig::ColumnRef {
                col_idx: 3,
                boundary: BoundaryPolicy::Clamp,
            }),
        );
        params.insert(
            "cooling_setpoint_source".to_string(),
            setpoint_source_value(ScheduleSourceConfig::ColumnRef {
                col_idx: 4,
                boundary: BoundaryPolicy::Clamp,
            }),
        );
        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("AC typed config should be built");

        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        let cfg: CentralAirConditionerConfig = ec.typed().expect("typed AC config");
        assert_eq!(
            cfg.setpoint.heating_setpoint_source,
            Some(ScheduleSourceConfig::ColumnRef {
                col_idx: 3,
                boundary: BoundaryPolicy::Clamp
            })
        );
        assert_eq!(
            cfg.setpoint.cooling_setpoint_source,
            Some(ScheduleSourceConfig::ColumnRef {
                col_idx: 4,
                boundary: BoundaryPolicy::Clamp
            })
        );
    }

    #[test]
    fn dehumidifier_builder_produces_typed_config() {
        let mut params = Map::new();
        params.insert("capacity_liters_per_day".to_string(), json!(25.0));
        params.insert("integrated_energy_factor".to_string(), json!(2.0));
        params.insert("dehumidifier_type".to_string(), json!("whole-home"));
        params.insert("zone_id".to_string(), json!(1u16));
        params.insert("fraction_served".to_string(), json!(0.8));
        params.insert("target_rh".to_string(), json!(0.5));
        let ec = try_build_dehumidifier_config("Dehumidifier", &params)
            .expect("dehumidifier typed config should be built");

        use hares_equipment::hvac::cooling_config::{DehumidifierConfig, DehumidifierType};
        let cfg: DehumidifierConfig = ec.typed().expect("typed dehumidifier config");
        assert_eq!(cfg.capacity_liters_per_day, Some(25.0));
        assert_eq!(cfg.integrated_energy_factor, Some(2.0));
        assert_eq!(cfg.dehumidifier_type, Some(DehumidifierType::WholeHome));
        assert_eq!(cfg.zone_id, Some(1));
        assert_eq!(cfg.fraction_served, Some(0.8));
        assert_eq!(cfg.target_rh, Some(0.5));
    }

    #[test]
    fn dehumidifier_rebuild_preserves_operating_limits() {
        let mut params = Map::new();
        params.insert("energy_factor".to_string(), json!(1.8));
        params.insert("min_operating_temp_c".to_string(), Value::Null);
        params.insert("max_operating_temp_c".to_string(), json!(45.0));
        let rebuilt = rebuild_hvac_typed_config("Dehumidifier", &params, &DuctDseParams::default())
            .expect("the rebuild must preserve the configured operating limits");
        let cfg: DehumidifierConfig = rebuilt.typed().expect("typed dehumidifier config");
        assert_eq!(cfg.min_operating_temp_c, Some(None));
        assert_eq!(cfg.max_operating_temp_c, Some(Some(45.0)));
    }

    #[test]
    fn dehumidifier_rebuild_rejects_an_invalid_type() {
        let mut params = Map::new();
        params.insert("integrated_energy_factor".to_string(), json!(2.0));
        params.insert("dehumidifier_type".to_string(), json!("desiccant"));
        let err = rebuild_hvac_typed_config("Dehumidifier", &params, &DuctDseParams::default())
            .expect_err("an unrecognized dehumidifier_type must fail the rebuild");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "Dehumidifier/Type",
                    ..
                }
            ),
            "expected InvalidField naming Dehumidifier/Type, got: {err:?}"
        );
    }

    // -----------------------------------------------------------------------
    // try_build_electric_baseboard_config
    // -----------------------------------------------------------------------

    #[test]
    fn electric_baseboard_builder_populates_zone_id_from_params() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(3_000.0));
        params.insert("heating_efficiency".to_string(), json!(1.0));
        params.insert("zone_id".to_string(), json!(1u16));

        let ec = try_build_electric_baseboard_config("Electric Baseboard", &params)
            .expect("builder must succeed with capacity and zone_id");
        use hares_equipment::hvac::heating_config::ElectricBaseboardConfig;
        let cfg: ElectricBaseboardConfig = ec
            .typed()
            .expect("must deserialize to ElectricBaseboardConfig");
        assert_eq!(
            cfg.zone_id,
            Some(1),
            "zone_id must be populated from params"
        );
        assert!((cfg.capacity_w - 3_000.0).abs() < 1e-9);
        assert!((cfg.eir - 1.0).abs() < 1e-9);
    }

    #[test]
    fn electric_baseboard_builder_zone_id_none_when_param_absent() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(3_000.0));
        params.insert("heating_efficiency".to_string(), json!(1.0));

        let ec = try_build_electric_baseboard_config("Electric Baseboard", &params)
            .expect("builder must succeed with capacity only");
        use hares_equipment::hvac::heating_config::ElectricBaseboardConfig;
        let cfg: ElectricBaseboardConfig = ec
            .typed()
            .expect("must deserialize to ElectricBaseboardConfig");
        assert_eq!(
            cfg.zone_id, None,
            "zone_id must be None when param is absent"
        );
    }

    /// A stated appliance efficiency below unity resolves to `eir = 1.0 / eta`
    /// on every electric resistance builder, so the equipment draws more
    /// electrical input than it delivers as heat (conservation of energy).
    #[test]
    fn electric_resistance_efficiency_resolves_to_reciprocal_eir() {
        let eta = 0.90_f64;
        let expected_eir = 1.0 / eta;
        let duct_params = DuctDseParams::default();

        let furnace_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("heating_efficiency".to_string(), json!(eta)),
        ]);
        let furnace =
            try_build_electric_furnace_config("Electric Furnace", &furnace_params, &duct_params)
                .expect("electric furnace builds");
        use hares_equipment::hvac::heating_config::ElectricFurnaceConfig;
        let furnace: ElectricFurnaceConfig = furnace.typed().expect("typed electric furnace");
        assert!(
            (furnace.eir - expected_eir).abs() < 1e-12,
            "electric furnace eir must be 1/eta={expected_eir}, got {}",
            furnace.eir
        );

        let boiler_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("heating_efficiency".to_string(), json!(eta)),
        ]);
        let boiler = try_build_electric_boiler_config("Electric Boiler", &boiler_params)
            .expect("electric boiler builds");
        use hares_equipment::hvac::heating_config::ElectricBoilerConfig;
        let boiler: ElectricBoilerConfig = boiler.typed().expect("typed electric boiler");
        assert!(
            (boiler.eir - expected_eir).abs() < 1e-12,
            "electric boiler eir must be 1/eta={expected_eir}, got {}",
            boiler.eir
        );

        let baseboard_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(3_000.0)),
            ("heating_efficiency".to_string(), json!(eta)),
        ]);
        let baseboard =
            try_build_electric_baseboard_config("Electric Baseboard", &baseboard_params)
                .expect("electric baseboard builds");
        use hares_equipment::hvac::heating_config::ElectricBaseboardConfig;
        let baseboard: ElectricBaseboardConfig =
            baseboard.typed().expect("typed electric baseboard");
        assert!(
            (baseboard.eir - expected_eir).abs() < 1e-12,
            "electric baseboard eir must be 1/eta={expected_eir}, got {}",
            baseboard.eir
        );
    }

    /// A caller-declared direct `eir` is authoritative and passes through
    /// without an efficiency round-trip, so an explicit override survives both
    /// the direct build and the autosize rebuild that reads the parameter bag.
    #[test]
    fn explicit_eir_param_passes_through_without_inversion() {
        let eir = 1.15_f64;
        let duct_params = DuctDseParams::default();

        let furnace_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("heating_efficiency".to_string(), json!(0.5)),
            ("eir".to_string(), json!(eir)),
        ]);
        let furnace =
            try_build_electric_furnace_config("Electric Furnace", &furnace_params, &duct_params)
                .expect("electric furnace builds");
        use hares_equipment::hvac::heating_config::ElectricFurnaceConfig;
        let furnace: ElectricFurnaceConfig = furnace.typed().expect("typed electric furnace");
        assert!(
            (furnace.eir - eir).abs() < 1e-12,
            "explicit eir must pass through verbatim, got {}",
            furnace.eir
        );

        let boiler_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("heating_efficiency".to_string(), json!(0.5)),
            ("eir".to_string(), json!(eir)),
        ]);
        let boiler = try_build_electric_boiler_config("Electric Boiler", &boiler_params)
            .expect("electric boiler builds");
        use hares_equipment::hvac::heating_config::ElectricBoilerConfig;
        let boiler: ElectricBoilerConfig = boiler.typed().expect("typed electric boiler");
        assert!(
            (boiler.eir - eir).abs() < 1e-12,
            "explicit eir must pass through verbatim, got {}",
            boiler.eir
        );

        let baseboard_params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(3_000.0)),
            ("heating_efficiency".to_string(), json!(0.5)),
            ("eir".to_string(), json!(eir)),
        ]);
        let baseboard =
            try_build_electric_baseboard_config("Electric Baseboard", &baseboard_params)
                .expect("electric baseboard builds");
        use hares_equipment::hvac::heating_config::ElectricBaseboardConfig;
        let baseboard: ElectricBaseboardConfig =
            baseboard.typed().expect("typed electric baseboard");
        assert!(
            (baseboard.eir - eir).abs() < 1e-12,
            "explicit eir must pass through verbatim, got {}",
            baseboard.eir
        );
    }

    /// The alternate COP efficiency channel has the same reciprocal semantics
    /// as `heating_efficiency` on every electric resistance builder.
    #[test]
    fn electric_resistance_cop_efficiency_resolves_to_reciprocal_eir() {
        for name in ["Electric Furnace", "Electric Boiler", "Electric Baseboard"] {
            let params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("efficiency_cop".to_string(), json!(0.90)),
            ]);
            let config = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                .expect("electric resistance equipment builds from COP efficiency");
            let hares_equipment::ConfigPayload::Typed { data, .. } = config.payload else {
                panic!("electric resistance equipment produces a typed config")
            };
            let eir = data
                .get("eir")
                .and_then(Value::as_f64)
                .expect("the typed config carries eir");
            assert!(
                (eir - 1.0 / 0.90).abs() < 1e-12,
                "{name} COP efficiency must resolve to reciprocal eir, got {eir}"
            );
        }
    }

    /// An out-of-domain appliance efficiency fails closed with a structured
    /// `InvalidField` naming the equipment, for every electric resistance
    /// builder, rather than resolving to a physically impossible EIR.
    #[test]
    fn electric_resistance_efficiency_out_of_domain_fails_closed() {
        let duct_params = DuctDseParams::default();
        for bad in [0.0_f64, -0.5, 1.5] {
            let furnace_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("heating_efficiency".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_furnace_config(
                "Electric Furnace",
                &furnace_params,
                &duct_params,
            )
            .expect_err("out-of-domain efficiency must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Furnace"),
                "efficiency={bad} must produce an InvalidField naming the equipment, got {err}"
            );

            let boiler_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("heating_efficiency".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_boiler_config("Electric Boiler", &boiler_params)
                .expect_err("out-of-domain efficiency must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Boiler"),
                "efficiency={bad} must produce an InvalidField naming the equipment, got {err}"
            );

            let baseboard_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(3_000.0)),
                ("heating_efficiency".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_baseboard_config("Electric Baseboard", &baseboard_params)
                .expect_err("out-of-domain efficiency must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Baseboard"),
                "efficiency={bad} must produce an InvalidField naming the equipment, got {err}"
            );
        }
    }

    /// A non-positive direct `eir` fails closed with a structured `InvalidField`
    /// naming the equipment, for every electric resistance builder.
    #[test]
    fn explicit_eir_non_positive_fails_closed() {
        let duct_params = DuctDseParams::default();
        for bad in [0.0_f64, -1.0] {
            let furnace_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("eir".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_furnace_config(
                "Electric Furnace",
                &furnace_params,
                &duct_params,
            )
            .expect_err("non-positive eir must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Furnace"),
                "eir={bad} must produce an InvalidField naming the equipment, got {err}"
            );

            let boiler_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("eir".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_boiler_config("Electric Boiler", &boiler_params)
                .expect_err("non-positive eir must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Boiler"),
                "eir={bad} must produce an InvalidField naming the equipment, got {err}"
            );

            let baseboard_params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(3_000.0)),
                ("eir".to_string(), json!(bad)),
            ]);
            let err = try_build_electric_baseboard_config("Electric Baseboard", &baseboard_params)
                .expect_err("non-positive eir must fail closed");
            assert!(
                matches!(&err, HpxmlError::InvalidField { path, system_id, .. }
                    if *path == "HeatingSystem/AnnualHeatingEfficiency"
                        && system_id == "Electric Baseboard"),
                "eir={bad} must produce an InvalidField naming the equipment, got {err}"
            );
        }
    }

    /// A direct `eir` that is present but not a finite JSON number is invalid,
    /// not absent. In particular, it must not fall through to a valid appliance
    /// efficiency and silently replace the caller's authoritative declaration.
    #[test]
    fn explicit_eir_with_invalid_json_type_fails_closed() {
        for bad in [Value::Null, json!("1.15"), json!(true)] {
            for name in ["Electric Furnace", "Electric Boiler", "Electric Baseboard"] {
                let params = Map::from_iter([
                    ("heating_capacity_w".to_string(), json!(10_000.0)),
                    ("heating_efficiency".to_string(), json!(0.90)),
                    ("eir".to_string(), bad.clone()),
                ]);
                let err = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                    .expect_err("a present malformed eir must not fall back to efficiency");
                assert!(
                    matches!(&err, HpxmlError::InvalidField { system_kind, system_id, .. }
                        if *system_kind == name && system_id == name),
                    "eir={bad} on {name} must produce an InvalidField naming the equipment, got {err}"
                );
                assert!(
                    err.to_string().contains("EIR"),
                    "the error names eir as the invalid field: {err}"
                );
            }
        }
    }

    /// A malformed efficiency declaration is invalid rather than absent. In
    /// particular, a malformed `heating_efficiency` must not fall through to
    /// a valid `efficiency_cop` and silently replace the primary declaration.
    #[test]
    fn malformed_efficiency_param_fails_closed_without_fallback() {
        for bad in [Value::Null, json!("0.90"), json!(true)] {
            for name in ["Electric Furnace", "Electric Boiler", "Electric Baseboard"] {
                let primary = Map::from_iter([
                    ("heating_capacity_w".to_string(), json!(10_000.0)),
                    ("heating_efficiency".to_string(), bad.clone()),
                    ("efficiency_cop".to_string(), json!(0.90)),
                ]);
                let err = rebuild_hvac_typed_config(name, &primary, &DuctDseParams::default())
                    .expect_err("a malformed primary efficiency must not use the COP fallback");
                assert!(
                    matches!(&err, HpxmlError::InvalidField { system_kind, system_id, .. }
                        if *system_kind == name && system_id == name),
                    "heating_efficiency={bad} on {name} must produce an InvalidField, got {err}"
                );

                let alternate = Map::from_iter([
                    ("heating_capacity_w".to_string(), json!(10_000.0)),
                    ("efficiency_cop".to_string(), bad.clone()),
                ]);
                let err = rebuild_hvac_typed_config(name, &alternate, &DuctDseParams::default())
                    .expect_err("a malformed COP efficiency must be invalid, not missing");
                assert!(
                    matches!(&err, HpxmlError::InvalidField { system_kind, system_id, .. }
                        if *system_kind == name && system_id == name),
                    "efficiency_cop={bad} on {name} must produce an InvalidField, got {err}"
                );
            }
        }
    }

    #[test]
    fn conditioned_zone_id_returns_correct_zone_id() {
        let b = empty_building(vec![conditioned_zone(), foundation_zone(false)]);
        assert_eq!(
            conditioned_zone_id(&b, "Unit").unwrap(),
            1,
            "Conditioned zone at index 0 → ZoneId 1"
        );
    }

    #[test]
    fn conditioned_zone_id_errors_when_no_conditioned_zone() {
        let b = empty_building(vec![foundation_zone(false)]);
        assert!(matches!(
            conditioned_zone_id(&b, "Unit"),
            Err(HpxmlError::NoConditionedZone { ref equipment }) if equipment == "Unit"
        ));
    }

    /// One conditioned zone per dwelling unit: a second is rejected, not
    /// resolved to whichever comes first.
    #[test]
    fn conditioned_zone_id_errors_when_two_conditioned_zones_exist() {
        let b = empty_building(vec![conditioned_zone(), conditioned_zone()]);
        assert!(matches!(
            conditioned_zone_id(&b, "Unit"),
            Err(HpxmlError::MultipleConditionedZones(ref err)) if err.count == 2
        ));
    }

    #[test]
    fn conditioned_zone_id_returns_correct_id_when_not_first_zone() {
        let b = empty_building(vec![foundation_zone(false), conditioned_zone()]);
        assert_eq!(
            conditioned_zone_id(&b, "Unit").unwrap(),
            2,
            "Conditioned zone at index 1 → ZoneId 2"
        );
    }

    #[test]
    fn gas_furnace_builder_populates_zone_id_from_params() {
        let mut params = minimal_furnace_params(0.96, 10_000.0);
        params.insert("zone_id".to_string(), json!(2u16));
        let duct_params = DuctDseParams::default();
        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &duct_params)
            .expect("builder must succeed");
        let cfg: GasFurnaceConfig = ec.typed().expect("must deserialize to GasFurnaceConfig");
        assert_eq!(
            cfg.zone_id,
            Some(2),
            "zone_id must be populated from params"
        );
    }

    #[test]
    fn central_ac_builder_populates_zone_id_from_params() {
        let mut params = minimal_central_ac_params(14.0, 12_000.0);
        params.insert("zone_id".to_string(), json!(2u16));
        let duct_params = DuctDseParams::default();
        let ec = try_build_central_ac_config("Air Conditioner", &params, &duct_params)
            .expect("typed config must be present");
        let cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("must deserialize to CentralAirConditionerConfig");
        assert_eq!(
            cfg.zone_id,
            Some(2),
            "zone_id must be populated from params"
        );
    }

    #[test]
    fn heat_pump_heater_builder_populates_zone_id_from_params() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_hspf".to_string(), json!(8.5));
        params.insert("zone_id".to_string(), json!(2u16));
        let duct_params = DuctDseParams::default();
        let ec = try_build_heat_pump_heater_config("ASHP Heater", &params, &duct_params, false)
            .expect("typed config must be present");
        let cfg: HeatPumpHeaterConfig = ec
            .typed()
            .expect("must deserialize to HeatPumpHeaterConfig");
        assert_eq!(
            cfg.common.zone_id,
            Some(2),
            "zone_id must be populated from params for heat pump heater"
        );
    }

    #[test]
    fn heat_pump_cooler_builder_populates_zone_id_from_params() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_seer".to_string(), json!(14.0));
        params.insert("zone_id".to_string(), json!(2u16));
        let duct_params = DuctDseParams::default();
        let ec = try_build_heat_pump_cooler_config("ASHP Cooler", &params, &duct_params, false)
            .expect("typed config must be present");
        let cfg: HeatPumpCoolerConfig = ec
            .typed()
            .expect("must deserialize to HeatPumpCoolerConfig");
        assert_eq!(
            cfg.common.zone_id,
            Some(2),
            "zone_id must be populated from params for heat pump cooler"
        );
    }

    #[test]
    fn room_ac_builder_populates_zone_id_from_params() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(5_000.0));
        params.insert("efficiency_eer".to_string(), json!(10.0));
        params.insert("zone_id".to_string(), json!(3u16));
        let ec =
            try_build_room_ac_config("Room AC", &params).expect("typed config must be present");
        let cfg: RoomAcConfig = ec.typed().expect("must deserialize to RoomAcConfig");
        assert_eq!(
            cfg.zone_id,
            Some(3),
            "zone_id must be populated from params for Room AC"
        );
    }

    #[test]
    fn ideal_hvac_builder_populates_zone_id_from_params() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(20_000.0));
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("heating_efficiency".to_string(), json!(1.0));
        params.insert("cooling_efficiency_seer".to_string(), json!(14.0));
        params.insert("zone_id".to_string(), json!(2u16));
        let ec = try_build_ideal_hvac_config("Ideal HVAC", &params)
            .expect("typed config must be present");
        let cfg: IdealHvacConfig = ec.typed().expect("must deserialize to IdealHvacConfig");
        assert_eq!(
            cfg.zone_id,
            Some(2),
            "zone_id must be populated from params for Ideal HVAC"
        );
    }

    // -----------------------------------------------------------------------
    // resolve_hvac integration: zone_id propagation through full chain
    // -----------------------------------------------------------------------

    fn furnace_xml(capacity_btu_h: &str, afue: &str) -> XmlNode {
        XmlNode {
            name: "HeatingSystem".into(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![
                XmlNode {
                    name: "HeatingSystemType".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![XmlNode {
                        name: "Furnace".into(),
                        attrs: HashMap::new(),
                        text: String::new(),
                        children: vec![],
                    }],
                },
                XmlNode {
                    name: "HeatingSystemFuel".into(),
                    attrs: HashMap::new(),
                    text: "natural gas".into(),
                    children: vec![],
                },
                XmlNode {
                    name: "HeatingCapacity".into(),
                    attrs: HashMap::new(),
                    text: capacity_btu_h.into(),
                    children: vec![],
                },
                XmlNode {
                    name: "AnnualHeatingEfficiency".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![
                        XmlNode {
                            name: "Units".into(),
                            attrs: HashMap::new(),
                            text: "AFUE".into(),
                            children: vec![],
                        },
                        XmlNode {
                            name: "Value".into(),
                            attrs: HashMap::new(),
                            text: afue.into(),
                            children: vec![],
                        },
                    ],
                },
            ],
        }
    }

    #[test]
    fn resolve_hvac_propagates_zone_id_for_conditioned_zone_at_index_1() {
        use hares_equipment::hvac::heating_config::GasFurnaceConfig;

        let mut building = empty_building(vec![foundation_zone(false), conditioned_zone()]);
        building.details_xml = XmlNode {
            name: String::new(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Systems".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![XmlNode {
                    name: "HVAC".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![furnace_xml("36000", "0.80")],
                }],
            }],
        };

        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");

        let gas_furnace = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("must resolve Gas Furnace");

        let typed = gas_furnace
            .typed_config
            .as_ref()
            .expect("must have typed config");
        let cfg: GasFurnaceConfig = typed.typed().expect("must deserialize to GasFurnaceConfig");
        assert_eq!(
            cfg.zone_id,
            Some(2),
            "resolve_hvac must propagate conditioned_zone_id when conditione zone is at index 1"
        );
    }

    /// HVAC conditions the conditioned zone: a heating system in a building
    /// that has none is a typed error naming the equipment, not a spec
    /// with no zone that the equipment would later place on its own.
    #[test]
    fn resolve_hvac_errors_when_no_conditioned_zone_exists() {
        let mut building = empty_building(vec![foundation_zone(false)]);
        building.details_xml = XmlNode {
            name: String::new(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Systems".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![XmlNode {
                    name: "HVAC".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![furnace_xml("36000", "0.80")],
                }],
            }],
        };
        let err = resolve_hvac(
            &building,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("a furnace with no conditioned zone must fail resolution");
        assert!(
            matches!(err, HpxmlError::NoConditionedZone { ref equipment } if equipment == "Gas Furnace"),
            "expected NoConditionedZone naming the furnace, got: {err:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Setpoint reconciliation machine-readable signal
    // -----------------------------------------------------------------------

    /// A strictly inverted pair (`cooling < heating`) moves both axes to the
    /// OpenStudio-HPXML midpoint and emits a machine-readable
    /// `SetpointReconciliation` record under the `"setpoints_reconciled"` key
    /// in the params map so downstream consumers can detect and report the
    /// mutation.
    #[test]
    fn reconcile_setpoint_pair_inverted_emits_reconciliation_record() {
        // Inverted: heating 22 °C, cooling 21 °C.
        let building = building_with_setpoint_profiles(
            [22.0f64; 24],
            [22.0f64; 24],
            [21.0f64; 24],
            [21.0f64; 24],
        );

        let mut params = Map::new();
        apply_building_setpoint_profiles(&building, &mut params, true, true)
            .expect("the in-band profiles distribute");

        let reconciliations = params
            .get("setpoints_reconciled")
            .expect("setpoints_reconciled key must be present after reconciliation");

        let arr = reconciliations
            .as_array()
            .expect("setpoints_reconciled must be an array");

        assert!(!arr.is_empty(), "reconciliations array must be non-empty");

        // Both weekday and weekend are inverted by the same 1 °C, so both
        // carry a reconciliation record.
        assert_eq!(
            arr.len(),
            2,
            "expected weekday and weekend reconciliation records"
        );

        let rec = &arr[0];
        assert_eq!(rec["day"].as_str().expect("day must be string"), "weekday");
        let original_h: Vec<f64> = rec["original_heating_c"]
            .as_array()
            .expect("original_heating_c must be array")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        let original_c: Vec<f64> = rec["original_cooling_c"]
            .as_array()
            .expect("original_cooling_c must be array")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        let adjusted_h: Vec<f64> = rec["adjusted_heating_c"]
            .as_array()
            .expect("adjusted_heating_c must be array")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        let adjusted_c: Vec<f64> = rec["adjusted_cooling_c"]
            .as_array()
            .expect("adjusted_cooling_c must be array")
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();

        // Original values preserved in record.
        assert!(original_h.iter().all(|&v| (v - 22.0).abs() < 1e-9));
        assert!(original_c.iter().all(|&v| (v - 21.0).abs() < 1e-9));

        // Both axes move to the exact midpoint 21.5 °C.
        let expected_midpoint = 0.5 * (22.0 + 21.0);
        assert!(
            adjusted_h
                .iter()
                .all(|&v| (v - expected_midpoint).abs() < 1e-9)
        );
        assert!(
            adjusted_c
                .iter()
                .all(|&v| (v - expected_midpoint).abs() < 1e-9)
        );
    }

    /// A narrow but non-inverted pair passes through verbatim: only strict
    /// inversions are reconciled, so a valid 1 °C gap is never widened to 2 °C.
    #[test]
    fn reconcile_setpoint_pair_narrow_non_inverted_produces_no_reconciliation_key() {
        // Heating 21 °C, cooling 22 °C: a 1 °C gap, below the old 2 °C floor.
        let building = building_with_setpoint_profiles(
            [21.0f64; 24],
            [21.0f64; 24],
            [22.0f64; 24],
            [22.0f64; 24],
        );

        let mut params = Map::new();
        apply_building_setpoint_profiles(&building, &mut params, true, true)
            .expect("the in-band profiles distribute");

        assert!(
            !params.contains_key("setpoints_reconciled"),
            "a non-inverted pair must not be reconciled"
        );
        let heating_source: ScheduleSourceConfig = serde_json::from_value(
            params
                .get("heating_setpoint_source")
                .cloned()
                .expect("heating_setpoint_source must be present"),
        )
        .expect("heating_setpoint_source must deserialize");
        match heating_source {
            ScheduleSourceConfig::DailyProfile { weekday, .. } => {
                assert_eq!(weekday[0], 21.0, "the heating setpoint must be unchanged");
            }
            other => panic!("expected heating DailyProfile source, got {other:?}"),
        }
    }

    #[test]
    fn parse_hvac_setpoint_params_inverted_pair_emits_reconciliation_record() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <HVACPlant>
                    <HVACControl>
                      <extension>
                        <WeekdaySetpointTempsHeatingSeason>
                          72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72
                        </WeekdaySetpointTempsHeatingSeason>
                        <WeekendSetpointTempsHeatingSeason>
                          72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72,72
                        </WeekendSetpointTempsHeatingSeason>
                        <WeekdaySetpointTempsCoolingSeason>
                          70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70
                        </WeekdaySetpointTempsCoolingSeason>
                        <WeekendSetpointTempsCoolingSeason>
                          70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70,70
                        </WeekendSetpointTempsCoolingSeason>
                      </extension>
                    </HVACControl>
                  </HVACPlant>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details node must exist");

        let params = parse_hvac_setpoint_params(details).expect("setpoints parse");

        // Find the setpoints_reconciled entry.
        let key_found = params.iter().any(|(k, _)| k == "setpoints_reconciled");
        assert!(
            key_found,
            "setpoints_reconciled key must be present in output"
        );

        for (k, v) in &params {
            if k == "setpoints_reconciled" {
                let arr = v.as_array().expect("setpoints_reconciled must be an array");
                assert!(!arr.is_empty(), "reconciliations array must be non-empty");
                // 72 °F → 22.22 °C heating, 70 °F → 21.11 °C cooling: inverted,
                // so both weekday and weekend are reconciled to the midpoint.
                assert_eq!(arr.len(), 2);
                // Verify record fields exist.
                for rec in arr {
                    assert!(rec["original_heating_c"].is_array());
                    assert!(rec["original_cooling_c"].is_array());
                    assert!(rec["adjusted_heating_c"].is_array());
                    assert!(rec["adjusted_cooling_c"].is_array());
                }
                break;
            }
        }
    }

    #[test]
    fn setpoints_reconciled_propagates_to_typed_config() {
        // Build params with setpoints_reconciled recorded by HPXML parsing,
        // then verify the typed EquipmentConfig carries them.
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_afue".to_string(), json!(0.96));
        params.insert("fan_power_w".to_string(), json!(0.0));
        params.insert(
            "setpoints_reconciled".to_string(),
            serde_json::to_value(vec![
                SetpointReconciliation {
                    day: "weekday".to_string(),
                    original_heating_c: [21.0; 24],
                    original_cooling_c: [22.0; 24],
                    adjusted_heating_c: [20.5; 24],
                    adjusted_cooling_c: [22.5; 24],
                },
                SetpointReconciliation {
                    day: "weekend".to_string(),
                    original_heating_c: [20.0; 24],
                    original_cooling_c: [22.0; 24],
                    adjusted_heating_c: [20.0; 24],
                    adjusted_cooling_c: [22.0; 24],
                },
            ])
            .expect("SetpointReconciliation must serialize"),
        );

        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &DuctDseParams::default())
            .expect("builder must not error");

        let reconciliations = ec
            .setpoints_reconciled
            .as_ref()
            .expect("setpoints_reconciled must be present");
        assert_eq!(reconciliations.len(), 2);
        assert_eq!(reconciliations[0].day, "weekday");
        assert_eq!(reconciliations[0].original_heating_c, [21.0; 24]);
        assert_eq!(reconciliations[0].original_cooling_c, [22.0; 24]);
        assert_eq!(reconciliations[0].adjusted_heating_c, [20.5; 24]);
        assert_eq!(reconciliations[0].adjusted_cooling_c, [22.5; 24]);
        assert_eq!(reconciliations[1].day, "weekend");
    }

    #[test]
    fn setpoints_reconciled_none_when_not_present_in_params() {
        // No setpoints_reconciled key in params -> EquipmentConfig field is None.
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_afue".to_string(), json!(0.96));
        params.insert("fan_power_w".to_string(), json!(0.0));

        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &DuctDseParams::default())
            .expect("builder must not error");

        assert!(
            ec.setpoints_reconciled.is_none(),
            "setpoints_reconciled must be None when params have no key"
        );
    }

    // -----------------------------------------------------------------------
    // End-to-end AFUE / SEER propagation tests
    // -----------------------------------------------------------------------

    fn make_env() -> hares_types::EnvironmentState {
        use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
        use hares_types::{GridState, WeatherState, ZoneId, ZoneState};
        hares_types::EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 18.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 5.0,
                outdoor_humidity_ratio: 0.003,
                pressure_kpa: 101.325,
                ..WeatherState::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    #[test]
    fn gas_furnace_afue_propagates_end_to_end() {
        use hares_equipment::Equipment;
        use hares_equipment::GasFurnaceConfig;
        use hares_equipment::hvac::furnace::GasFurnace;
        use hares_types::{
            ControlSignal, PortSlots, ThermalAccumulator, ZoneId, telemetry_keys as tk,
        };

        let mut params = Map::new();
        params.insert("efficiency_afue".to_string(), json!(0.96));
        params.insert("heating_capacity_w".to_string(), json!(12_000.0));
        params.insert("zone_id".to_string(), json!(1));
        // Zero fan power so the fuel/thermal ratio equals exactly 1/AFUE.
        params.insert("fan_power_w".to_string(), json!(0.0));

        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &DuctDseParams::default())
            .expect("try_build_gas_furnace_config must not error with AFUE and capacity");

        let typed_cfg: GasFurnaceConfig = ec
            .typed()
            .expect("config must deserialize as GasFurnaceConfig");
        assert!(
            (typed_cfg.afue - 0.96).abs() < 1e-12,
            "AFUE must round-trip: expected 0.96, got {}",
            typed_cfg.afue
        );

        // Verify the equipment's step produces the correct fuel/thermal ratio.
        let env = make_env();
        let mut eq = GasFurnace::new(ec.clone());
        eq.init(&ec, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let _ = eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: f64::MAX,
            degraded: false,
        });
        eq.update_control(&env);
        eq.step(&env, std::time::Duration::from_secs(60), &mut ports)
            .unwrap();

        let thermal_w = eq.telemetry().get(tk::THERMAL_OUTPUT_W).unwrap_or(0.0);
        let fuel_w = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap_or(0.0);
        assert!(thermal_w > 0.0, "thermal output must be positive");
        assert!(fuel_w > 0.0, "fuel input must be positive");
        let ratio = fuel_w / thermal_w;
        assert!(
            (ratio - 1.0 / 0.96).abs() < 0.01,
            "fuel/thermal ratio must equal 1/AFUE=1/0.96≈{:.4}, got {ratio:.4}",
            1.0 / 0.96
        );
    }

    #[test]
    fn central_ac_seer16_eir_propagates_end_to_end() {
        use hares_equipment::Equipment;
        use hares_equipment::hvac::air_conditioner::AirConditioner;
        use hares_equipment::hvac::cooling_config::CentralAirConditionerConfig;
        use hares_types::{
            ControlSignal, PortSlots, ThermalAccumulator, ZoneId, telemetry_keys as tk,
        };

        let mut params = Map::new();
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert("cooling_capacity_w".to_string(), json!(10_000.0));
        params.insert("zone_id".to_string(), json!(1));

        let ec = try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
            .expect("try_build_central_ac_config must succeed with SEER and capacity");

        let typed_cfg: CentralAirConditionerConfig = ec
            .typed()
            .expect("config must deserialize as CentralAirConditionerConfig");
        let expected_eir = 3.412_141_633_f64 / 16.0_f64;
        assert!(
            (typed_cfg.eir - expected_eir).abs() < 1e-12,
            "EIR must equal 3.412141633/16={expected_eir:.9}, got {}",
            typed_cfg.eir
        );

        // Build and init the equipment object.
        let mut eq = AirConditioner::new(ec.clone());
        // AHRI 210/240 A-test rated conditions: indoor DB=26.67°C WB=19.44°C,
        // outdoor DB=35°C. At these conditions the EIR biquadratic ratio ≈ 1.0.
        use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
        use hares_types::{GridState, WeatherState, ZoneState};
        let env = hares_types::EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 26.67,
                humidity_ratio: 0.011_16,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 35.0,
                outdoor_humidity_ratio: 0.010,
                pressure_kpa: 101.325,
                ..WeatherState::default()
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 7, 1, 14, 0, 0)
                .single()
                .expect("valid"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        eq.init(&ec, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        // Cooling takes the negative capacity sign: a large cooling request
        // drives the coil to its rated full-load state at the AHRI conditions.
        let _ = eq.apply_control_unchecked(&ControlSignal::IdealCapacity {
            capacity_w: -20_000.0,
            degraded: false,
        });
        eq.update_control(&env);
        eq.step(&env, std::time::Duration::from_secs(60), &mut ports)
            .unwrap();

        let electric_kw = eq.telemetry().get(tk::ELECTRIC_KW).unwrap_or(0.0);
        let sensible_w = eq.telemetry().get(tk::SENSIBLE_COOLING_W).unwrap_or(0.0);
        let latent_w = eq.telemetry().get(tk::LATENT_COOLING_W).unwrap_or(0.0);
        let total_cooling_w = sensible_w + latent_w;
        // COP = total_cooling / compressor_only (AHRI convention: excludes fan).
        // 1/COP = EIR_effective ≈ EIR_nominal * biquadratic_correction.
        let cop = eq.telemetry().get(tk::COP).unwrap_or(0.0);
        assert!(electric_kw > 0.0, "electric_kw must be positive");
        assert!(
            total_cooling_w > 0.0,
            "total cooling (sensible+latent) must be positive"
        );
        assert!(cop > 0.0, "COP must be positive when cooling");

        // EIR_nominal = 3.412141633 / SEER. The AHRI COP telemetry excludes fan power so
        // 1/COP ≈ EIR. At AHRI rated conditions (WB=19.44, ODB=35) the biquadratic EIR
        // correction evaluates to ≈ 1.02, so 1/COP ≈ EIR * 1.02 ≈ 0.217. A 10% tolerance
        // confirms the SEER value round-tripped through the config and was applied by init.
        let expected_eir = 3.412_141_633_f64 / 16.0;
        let actual_eir = 1.0 / cop;
        assert!(
            (actual_eir - expected_eir).abs() / expected_eir < 0.10,
            "1/COP at AHRI conditions must be within 10% of nominal EIR=3.412/SEER={expected_eir:.4}, got {actual_eir:.4}"
        );
    }

    #[test]
    fn fan_power_from_params_falls_back_to_auxiliary_power_w() {
        let mut params = Map::new();
        params.insert("auxiliary_power_w".to_string(), json!(250.0));

        let result = fan_power_from_params(&params);
        assert_eq!(
            result,
            Some(250.0),
            "auxiliary_power_w must be returned when fan_power_w is absent"
        );
    }

    #[test]
    fn fan_power_from_params_prefers_fan_power_w_over_auxiliary() {
        let mut params = Map::new();
        params.insert("fan_power_w".to_string(), json!(300.0));
        params.insert("auxiliary_power_w".to_string(), json!(250.0));

        let result = fan_power_from_params(&params);
        assert_eq!(
            result,
            Some(300.0),
            "fan_power_w must take precedence over auxiliary_power_w"
        );
    }

    /// The furnace fan-power helper converts `FanPowerWattsPerCFM` to SI and
    /// enforces `FanPowerWattsPerCFM > FanPowerWatts > EAE`, clearing the
    /// absolute channel whenever the specific SI one is present.
    #[test]
    fn furnace_fan_power_from_params_converts_cfm_and_enforces_precedence() {
        let resolve = |params: &Map<String, Value>| {
            furnace_fan_power_from_params(params, "Gas Furnace", "Gas Furnace")
                .expect("valid fan-power parameters resolve")
        };

        // Specific SI value passes through and clears the absolute channel.
        let mut params = Map::new();
        params.insert("fan_power_w_per_m3_s".to_string(), json!(1_059.44));
        params.insert("fan_power_w".to_string(), json!(300.0));
        assert_eq!(resolve(&params), (None, Some(1_059.44)));

        // FanPowerWattsPerCFM converts to SI and clears the absolute channel.
        let mut params = Map::new();
        params.insert("fan_power_w_per_cfm".to_string(), json!(0.5));
        params.insert("fan_power_w".to_string(), json!(300.0));
        let (absolute, specific) = resolve(&params);
        assert_eq!(absolute, None);
        assert!((specific.unwrap() - 0.5 / CFM_TO_M3_S).abs() < 1e-9);

        // FanPowerWatts wins over the EAE average watts.
        let mut params = Map::new();
        params.insert("fan_power_w".to_string(), json!(300.0));
        params.insert("auxiliary_power_w".to_string(), json!(250.0));
        assert_eq!(resolve(&params), (Some(300.0), None));

        // EAE alone carries the absolute channel.
        let mut params = Map::new();
        params.insert("auxiliary_power_w".to_string(), json!(250.0));
        assert_eq!(resolve(&params), (Some(250.0), None));

        // An explicit null optional value is absent, matching typed serde.
        let mut params = Map::new();
        params.insert("fan_power_w_per_m3_s".to_string(), Value::Null);
        params.insert("fan_power_w".to_string(), json!(300.0));
        assert_eq!(resolve(&params), (Some(300.0), None));

        // Nothing declared: both channels stay unset for the default to apply.
        assert_eq!(resolve(&Map::new()), (None, None));
    }

    /// A present malformed specific-fan declaration is invalid, not absent.
    /// In particular, it must not fall through to FanPowerWatts and silently
    /// replace the caller's higher-precedence declaration during autosize.
    #[test]
    fn furnace_specific_fan_power_with_invalid_json_type_fails_closed() {
        for key in ["fan_power_w_per_m3_s", "fan_power_w_per_cfm"] {
            for bad in [json!("1000"), json!(true)] {
                for name in ["Gas Furnace", "Electric Furnace"] {
                    let mut params = Map::from_iter([
                        ("heating_capacity_w".to_string(), json!(10_000.0)),
                        ("efficiency_afue".to_string(), json!(0.92)),
                        ("eir".to_string(), json!(1.0)),
                        ("fan_power_w".to_string(), json!(300.0)),
                    ]);
                    params.insert(key.to_string(), bad.clone());
                    let err = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                        .expect_err("a malformed specific fan power must not use FanPowerWatts");
                    assert!(
                        matches!(&err, HpxmlError::InvalidField { system_id, .. }
                            if system_id == name),
                        "{key}={bad} on {name} must produce an InvalidField, got {err}"
                    );
                    assert!(
                        err.to_string().contains(key),
                        "the error names the offending key {key}: {err}"
                    );
                }
            }
        }
    }

    /// A malformed absolute fan-power declaration is invalid rather than
    /// absent. It cannot fall through to EAE, and a malformed EAE value cannot
    /// silently become the default when every declared channel is unusable.
    #[test]
    fn furnace_absolute_fan_power_with_invalid_json_type_fails_closed() {
        for name in ["Gas Furnace", "Electric Furnace"] {
            let mut params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(10_000.0)),
                ("efficiency_afue".to_string(), json!(0.92)),
                ("eir".to_string(), json!(1.0)),
                ("fan_power_w".to_string(), json!("300")),
                ("auxiliary_power_w".to_string(), json!(250.0)),
            ]);
            let err = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                .expect_err("malformed FanPowerWatts must not fall through to EAE");
            assert!(
                matches!(&err, HpxmlError::InvalidField { system_id, .. }
                    if system_id == name),
                "{name} must reject malformed FanPowerWatts, got {err}"
            );
            assert!(err.to_string().contains("fan_power_w"), "{err}");

            params.insert("fan_power_w".to_string(), Value::Null);
            params.insert("auxiliary_power_w".to_string(), json!("250"));
            let err = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
                .expect_err("malformed EAE watts must not become the default");
            assert!(
                matches!(&err, HpxmlError::InvalidField { system_id, .. }
                    if system_id == name),
                "{name} must reject malformed EAE watts, got {err}"
            );
            assert!(err.to_string().contains("auxiliary_power_w"), "{err}");
        }
    }

    /// The gas furnace builder converts a resolved `FanPowerWattsPerCFM` into
    /// the typed SI field and clears the absolute `fan_power_w`.
    #[test]
    fn gas_furnace_builder_converts_fan_power_watts_per_cfm_to_si() {
        let mut params = minimal_furnace_params(0.96, 10_000.0);
        params.insert("fan_power_w_per_cfm".to_string(), json!(0.5));
        params.insert("fan_power_w".to_string(), json!(300.0));
        let ec = try_build_gas_furnace_config("Gas Furnace", &params, &DuctDseParams::default())
            .expect("gas furnace builder must succeed");
        let cfg: GasFurnaceConfig = ec.typed().expect("typed gas furnace config");
        assert_eq!(
            cfg.fan_power_w, None,
            "the specific channel clears the absolute one"
        );
        assert!(
            (cfg.fan_power_w_per_m3_s.expect("specific fan power") - 0.5 / CFM_TO_M3_S).abs()
                < 1e-9
        );
    }

    /// The electric furnace builder converts a resolved `FanPowerWattsPerCFM`
    /// into the typed SI field and clears the absolute `fan_power_w`.
    #[test]
    fn electric_furnace_builder_converts_fan_power_watts_per_cfm_to_si() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("eir".to_string(), json!(1.0));
        params.insert("fan_power_w_per_cfm".to_string(), json!(0.375));
        params.insert("fan_power_w".to_string(), json!(300.0));
        let ec = try_build_electric_furnace_config(
            "Electric Furnace",
            &params,
            &DuctDseParams::default(),
        )
        .expect("electric furnace builder must succeed");
        let cfg: ElectricFurnaceConfig = ec.typed().expect("typed electric furnace config");
        assert_eq!(
            cfg.fan_power_w, None,
            "the specific channel clears the absolute one"
        );
        assert!(
            (cfg.fan_power_w_per_m3_s.expect("specific fan power") - 0.375 / CFM_TO_M3_S).abs()
                < 1e-9
        );
    }

    #[test]
    fn central_ac_builder_warns_when_seer_absent() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));

        // No SEER and no EER: the efficiency the EIR needs is not stated, and
        // OS-HPXML v1.12.0 has no defaulting rule for it. The pre-fix code
        // skipped the AC with a warning, leaving the home without its
        // cooling equipment.
        let err =
            try_build_central_ac_config("Air Conditioner", &params, &DuctDseParams::default())
                .expect_err("a central AC with no stated efficiency must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("AnnualCoolingEfficiency"),
            "expected the missing-efficiency error, got: {message}"
        );
        assert!(
            message.contains("Central AC") || message.contains("cooling system"),
            "the error must name the system, got: {message}"
        );
    }

    fn repo_defaults() -> DefaultsStore {
        let defaults_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("python/hares/defaults");
        DefaultsStore::load(&defaults_dir).expect("load defaults")
    }

    #[test]
    fn electric_auxiliary_energy_kwh_per_year_converts_to_watts() {
        // ElectricAuxiliaryEnergy is an annual total (kWh/year). Heating
        // systems divide it by HEATING_AUXILIARY_HOURS_PER_YEAR (2080 h) per
        // ANSI/RESNET/ICC 301-2019 Eq. 4.4-5/4.4-6 and DOE 10 CFR 430 App. N:
        // heating-season auxiliary operation, not year-round continuous duty.
        // 876 kWh/yr -> 876 / 2080 * 1000 = 421.153846... W.
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatingSystem>
                          <SystemIdentifier id="htg1"/>
                          <HeatingSystemType><ElectricResistance/></HeatingSystemType>
                          <HeatingSystemFuel>electricity</HeatingSystemFuel>
                          <ElectricAuxiliaryEnergy>876</ElectricAuxiliaryEnergy>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                        </HeatingSystem>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");
        assert_eq!(specs.len(), 1, "expected one heating spec");
        let aux_w = specs[0]
            .parameters
            .get("auxiliary_power_w")
            .and_then(|v| v.as_f64())
            .expect("auxiliary_power_w must be present");
        let expected_w = 876.0 / 2_080.0 * 1_000.0;
        assert!(
            (aux_w - expected_w).abs() < 1e-6,
            "ElectricAuxiliaryEnergy=876 kWh/year must yield {expected_w} W \
             (2080 h/yr divisor), got {aux_w}"
        );
    }

    #[test]
    fn boiler_electric_auxiliary_energy_uses_2080_hour_divisor() {
        // ANSI/RESNET/ICC 301-2019 Eq. 4.4-5: boiler auxiliaries (pumps, controls)
        // operate for 2080 h/yr during heating season, not 8760 h/yr year-round.
        // ElectricAuxiliaryEnergy = 2080 kWh/yr → 2080 / 2080 * 1000 = 1000.0 W.
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatingSystem>
                          <SystemIdentifier id="htg1"/>
                          <HeatingSystemType><Boiler><BoilerType>hot water</BoilerType></Boiler></HeatingSystemType>
                          <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                          <HeatingCapacity>40000</HeatingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>AFUE</Units>
                            <Value>0.85</Value>
                          </AnnualHeatingEfficiency>
                          <ElectricAuxiliaryEnergy>2080</ElectricAuxiliaryEnergy>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                        </HeatingSystem>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");
        assert_eq!(specs.len(), 1, "expected one heating spec");
        let aux_w = specs[0]
            .parameters
            .get("auxiliary_power_w")
            .and_then(|v| v.as_f64())
            .expect("auxiliary_power_w must be present");
        assert!(
            (aux_w - 1000.0).abs() < 1e-6,
            "Boiler ElectricAuxiliaryEnergy=2080 kWh/yr must yield 1000.0 W \
             (2080 h/yr divisor per RESNET Eq. 4.4-5), got {aux_w}"
        );
    }

    fn resolve_gas_furnace_with_specific_fan_power(
        value: &str,
    ) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
        let xml = format!(
            r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatingSystem>
                          <SystemIdentifier id="htg1"/>
                          <HeatingSystemType><Furnace/></HeatingSystemType>
                          <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                          <HeatingCapacity>40000</HeatingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>AFUE</Units>
                            <Value>0.92</Value>
                          </AnnualHeatingEfficiency>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                          <extension>
                            <FanPowerWattsPerCFM>{value}</FanPowerWattsPerCFM>
                            <FanPowerWatts>300</FanPowerWatts>
                          </extension>
                        </HeatingSystem>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())?;
        Ok(specs)
    }

    fn resolved_gas_furnace_specific_fan_power(value: &str) -> GasFurnaceConfig {
        let specs =
            resolve_gas_furnace_with_specific_fan_power(value).expect("the furnace HPXML resolves");
        assert_eq!(specs.len(), 1, "expected one heating spec");
        specs[0]
            .typed_config
            .as_ref()
            .expect("a non-autosized furnace carries a typed config")
            .typed()
            .expect("typed gas furnace config")
    }

    /// A furnace's `<extension><FanPowerWattsPerCFM>` converts at the HPXML
    /// boundary into the typed SI field, and the top-of-ladder element wins
    /// over a declared `<FanPowerWatts>`.
    #[test]
    fn gas_furnace_extension_fan_power_watts_per_cfm_resolves_to_si() {
        let cfg = resolved_gas_furnace_specific_fan_power("0.5");
        assert_eq!(
            cfg.fan_power_w, None,
            "the specific channel clears the absolute FanPowerWatts"
        );
        let specific = cfg
            .fan_power_w_per_m3_s
            .expect("the specific fan power must be present");
        assert!(
            (specific - 0.5 / CFM_TO_M3_S).abs() < 1e-9,
            "FanPowerWattsPerCFM=0.5 must convert to 0.5/CFM_TO_M3_S, got {specific}"
        );
    }

    /// A gravity furnace's zero survives HPXML resolution rather than being
    /// treated as an absent value that should use the forced-air default.
    #[test]
    fn gas_furnace_extension_zero_fan_power_resolves_to_zero() {
        let cfg = resolved_gas_furnace_specific_fan_power("0.0");
        assert_eq!(cfg.fan_power_w_per_m3_s, Some(0.0));
        assert_eq!(cfg.fan_power_w, None);
    }

    /// Non-finite HPXML numbers fail at the XML boundary. A negative number
    /// is finite XML but invalid physics, so equipment initialization rejects
    /// it by name instead of clamping it or falling back to FanPowerWatts.
    #[test]
    fn gas_furnace_extension_invalid_specific_fan_power_fails_closed() {
        use hares_equipment::Equipment;
        use hares_equipment::hvac::furnace::GasFurnace;

        for value in ["NaN", "inf", "-inf"] {
            let err = resolve_gas_furnace_with_specific_fan_power(value)
                .expect_err("non-finite HPXML fan power must be rejected");
            assert!(
                err.to_string().contains("FanPowerWattsPerCFM"),
                "the error names the offending element: {err}"
            );
        }

        let specs = resolve_gas_furnace_with_specific_fan_power("-0.1")
            .expect("finite HPXML parses before domain validation");
        let config = specs[0]
            .typed_config
            .clone()
            .expect("the resolved furnace carries a typed config");
        let mut furnace = GasFurnace::new(config.clone());
        let err = furnace
            .init(&config, &make_env())
            .expect_err("negative specific fan power must fail equipment init");
        assert!(
            err.to_string().contains("fan_power_w_per_m3_s"),
            "the error names the offending field: {err}"
        );
    }

    /// A furnace with `<ElectricAuxiliaryEnergy>` and no fan-power extension
    /// resolves its auxiliary watts with the 2080 h heating divisor, and the
    /// typed config carries the result as the absolute `fan_power_w`.
    #[test]
    fn gas_furnace_electric_auxiliary_energy_uses_2080_hour_divisor() {
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatingSystem>
                          <SystemIdentifier id="htg1"/>
                          <HeatingSystemType><Furnace/></HeatingSystemType>
                          <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                          <HeatingCapacity>40000</HeatingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>AFUE</Units>
                            <Value>0.92</Value>
                          </AnnualHeatingEfficiency>
                          <ElectricAuxiliaryEnergy>2080</ElectricAuxiliaryEnergy>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                        </HeatingSystem>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");
        assert_eq!(specs.len(), 1, "expected one heating spec");
        let typed = specs[0]
            .typed_config
            .as_ref()
            .expect("a non-autosized furnace carries a typed config");
        let cfg: GasFurnaceConfig = typed.typed().expect("typed gas furnace config");
        assert!(
            cfg.fan_power_w_per_m3_s.is_none(),
            "no FanPowerWattsPerCFM leaves the specific channel unset"
        );
        let aux_w = cfg
            .fan_power_w
            .expect("the EAE average watts must be present");
        assert!(
            (aux_w - 1000.0).abs() < 1e-6,
            "ElectricAuxiliaryEnergy=2080 kWh/yr must yield 1000.0 W \
             (2080 h/yr divisor), got {aux_w}"
        );
    }

    // ---- MSHP resolver-level speed forcing ----

    #[test]
    fn mshp_heater_defaults_to_four_speeds_with_no_compressor_type() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_hspf".to_string(), json!(9.0));
        // No CompressorType and no explicit speed metadata: the mini-split
        // model defaults to four variable-speed stages.
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("speed_control_mode".to_string(), json!("variable_speed"));
        let ec = try_build_heat_pump_heater_config(
            "MSHP Heater",
            &params,
            &DuctDseParams::default(),
            true,
        )
        .expect("MSHP heater typed config should be built");

        use hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig;
        let cfg: HeatPumpHeaterConfig = ec.typed().expect("typed heater config");
        assert!(cfg.common.is_mini_split);
        assert_eq!(cfg.common.number_of_speeds, 4);
        assert_eq!(
            cfg.common.speed_control_mode,
            Some(SpeedControlMode::VariableSpeedIdeal)
        );
    }

    #[test]
    fn mshp_heater_honors_single_stage_compressor_type() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_hspf".to_string(), json!(9.0));
        params.insert("number_of_speeds".to_string(), json!(1));
        params.insert("speed_control_mode".to_string(), json!("single_speed"));
        let ec = try_build_heat_pump_heater_config(
            "MSHP Heater",
            &params,
            &DuctDseParams::default(),
            true,
        )
        .expect("MSHP heater typed config should be built");

        use hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig;
        let cfg: HeatPumpHeaterConfig = ec.typed().expect("typed heater config");
        assert!(cfg.common.is_mini_split);
        assert_eq!(cfg.common.number_of_speeds, 1);
        assert_eq!(
            cfg.common.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(cfg.effective_number_of_speeds(), 1);
    }

    // ---- HeatPump FractionHeatLoadServed / FractionCoolLoadServed ----

    /// Regression: HeatPump resolver must read the canonical HPXML 4.x element names
    /// `FractionHeatLoadServed` and `FractionCoolLoadServed`.  Prior to the fix the
    /// resolver only looked for the non-canonical aliases
    /// (`FractionHeatingLoadServed` / `FractionCoolingLoadServed`), so fractions from
    /// real OS-HPXML files were silently dropped and both typed configs defaulted to
    /// `None` (interpreted downstream as 100 % load served regardless of the actual
    /// fraction).
    #[test]
    fn heat_pump_reads_canonical_fraction_element_names() {
        // Canonical names as used in every OS-HPXML sample file.
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatPump>
                          <SystemIdentifier id="hp1"/>
                          <HeatPumpType>air-to-air</HeatPumpType>
                          <HeatPumpFuel>electricity</HeatPumpFuel>
                          <HeatingCapacity>36000.0</HeatingCapacity>
                          <CoolingCapacity>36000.0</CoolingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>HSPF</Units>
                            <Value>8.5</Value>
                          </AnnualHeatingEfficiency>
                          <AnnualCoolingEfficiency>
                            <Units>SEER</Units>
                            <Value>16.0</Value>
                          </AnnualCoolingEfficiency>
                          <BackupType>integrated</BackupType>
                          <BackupSystemFuel>electricity</BackupSystemFuel>
                          <BackupAnnualHeatingEfficiency>
                            <Units>Percent</Units>
                            <Value>1.0</Value>
                          </BackupAnnualHeatingEfficiency>
                          <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
                          <FractionHeatLoadServed>0.8</FractionHeatLoadServed>
                          <FractionCoolLoadServed>0.7</FractionCoolLoadServed>
                        </HeatPump>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");

        // The split produces two specs: ASHP Heater and ASHP Cooler.
        assert_eq!(specs.len(), 2, "expected heater + cooler specs");

        let heater = specs
            .iter()
            .find(|s| s.name.contains("Heater"))
            .expect("heater spec");
        let cooler = specs
            .iter()
            .find(|s| s.name.contains("Cooler"))
            .expect("cooler spec");

        use hares_equipment::hvac::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};
        let heater_cfg: HeatPumpHeaterConfig = heater
            .typed_config
            .clone()
            .expect("heater must have typed config")
            .typed()
            .expect("typed heater config");
        let cooler_cfg: HeatPumpCoolerConfig = cooler
            .typed_config
            .clone()
            .expect("cooler must have typed config")
            .typed()
            .expect("typed cooler config");

        assert_eq!(
            heater_cfg.common.fraction_heating_load_served,
            Some(0.8),
            "FractionHeatLoadServed (canonical) must be parsed for heater"
        );
        assert_eq!(
            cooler_cfg.common.fraction_cooling_load_served,
            Some(0.7),
            "FractionCoolLoadServed (canonical) must be parsed for cooler"
        );
    }

    /// Companion regression: the non-canonical alias names
    /// (`FractionHeatingLoadServed` / `FractionCoolingLoadServed`) must still work
    /// as a fallback so that any existing files using them continue to parse correctly.
    #[test]
    fn heat_pump_reads_alias_fraction_element_names_as_fallback() {
        let xml = r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatPump>
                          <SystemIdentifier id="hp1"/>
                          <HeatPumpType>air-to-air</HeatPumpType>
                          <HeatPumpFuel>electricity</HeatPumpFuel>
                          <HeatingCapacity>36000.0</HeatingCapacity>
                          <CoolingCapacity>36000.0</CoolingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>HSPF</Units>
                            <Value>8.5</Value>
                          </AnnualHeatingEfficiency>
                          <AnnualCoolingEfficiency>
                            <Units>SEER</Units>
                            <Value>16.0</Value>
                          </AnnualCoolingEfficiency>
                          <BackupType>integrated</BackupType>
                          <BackupSystemFuel>electricity</BackupSystemFuel>
                          <BackupAnnualHeatingEfficiency>
                            <Units>Percent</Units>
                            <Value>1.0</Value>
                          </BackupAnnualHeatingEfficiency>
                          <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
                          <FractionHeatingLoadServed>0.6</FractionHeatingLoadServed>
                          <FractionCoolingLoadServed>0.5</FractionCoolingLoadServed>
                        </HeatPump>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("resolve_hvac must succeed");

        assert_eq!(specs.len(), 2, "expected heater + cooler specs");

        let heater = specs
            .iter()
            .find(|s| s.name.contains("Heater"))
            .expect("heater spec");
        let cooler = specs
            .iter()
            .find(|s| s.name.contains("Cooler"))
            .expect("cooler spec");

        use hares_equipment::hvac::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};
        let heater_cfg: HeatPumpHeaterConfig = heater
            .typed_config
            .clone()
            .expect("heater must have typed config")
            .typed()
            .expect("typed heater config");
        let cooler_cfg: HeatPumpCoolerConfig = cooler
            .typed_config
            .clone()
            .expect("cooler must have typed config")
            .typed()
            .expect("typed cooler config");

        assert_eq!(
            heater_cfg.common.fraction_heating_load_served,
            Some(0.6),
            "FractionHeatingLoadServed (alias) must be parsed for heater as fallback"
        );
        assert_eq!(
            cooler_cfg.common.fraction_cooling_load_served,
            Some(0.5),
            "FractionCoolingLoadServed (alias) must be parsed for cooler as fallback"
        );
    }

    // ---- Load-fraction resolution and typed-config wiring ----

    fn heat_pump_cooler_config(specs: &[EquipmentSpec], name: &str) -> HeatPumpCoolerConfig {
        specs
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("missing spec {name}"))
            .typed_config
            .clone()
            .expect("the cooler spec carries a typed config")
            .typed()
            .expect("HeatPumpCoolerConfig")
    }

    fn heat_pump_of_type(heat_pump_type: &str, extra: &str) -> String {
        format!(
            r#"<HVAC><HeatPump>
                <SystemIdentifier id="hp1"/>
                <HeatPumpType>{heat_pump_type}</HeatPumpType>
                <HeatPumpFuel>electricity</HeatPumpFuel>
                <HeatingCapacity>36000.0</HeatingCapacity>
                <CoolingCapacity>36000.0</CoolingCapacity>
                <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
                <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
                <BackupType>integrated</BackupType>
                <BackupSystemFuel>electricity</BackupSystemFuel>
                <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
                <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
                {extra}
            </HeatPump></HVAC>"#
        )
    }

    fn mini_split_cooling_systems(fraction_element: &str) -> String {
        cooling_systems(&format!(
            r#"<CoolingSystemType>mini-split</CoolingSystemType>
               <CoolingSystemFuel>electricity</CoolingSystemFuel>
               <CoolingCapacity>12000.0</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               {fraction_element}"#
        ))
    }

    /// A cooling-only mini-split carrying an optional `<CompressorType>`.
    fn mini_split_cooling_of(compressor_type: Option<&str>) -> String {
        let compressor = compressor_type
            .map(|ct| format!("<CompressorType>{ct}</CompressorType>"))
            .unwrap_or_default();
        cooling_systems(&format!(
            r#"<CoolingSystemType>mini-split</CoolingSystemType>
               <CoolingSystemFuel>electricity</CoolingSystemFuel>
               <CoolingCapacity>12000.0</CoolingCapacity>
               {compressor}
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#
        ))
    }

    /// The resolved per-stage capacity-temperature coefficients, read from the
    /// typed `curves` payload the resolver emits, flattened in speed order.
    fn curve_coefficients(params: &Map<String, Value>) -> Vec<f64> {
        let stages = params["curves"]["stages"]
            .as_array()
            .expect("the axis attached a typed curve set");
        stages
            .iter()
            .flat_map(|stage| {
                stage["capacity_ft"]
                    .as_array()
                    .expect("each stage carries capacity_ft")
                    .iter()
                    .map(|v| v.as_f64().expect("finite capacity coefficient"))
            })
            .collect()
    }

    /// A cooling-only mini-split that omits `<CompressorType>` keeps the
    /// four-speed variable-speed model with its own `Variable_1..4` curves and
    /// no degraded-path warning.
    #[test]
    fn cooling_only_mini_split_without_compressor_type_stays_four_speed_variable() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &mini_split_cooling_of(None),
            &repo_defaults(),
        )
        .expect("a cooling-only mini-split resolves");
        assert!(warnings.is_empty(), "no degraded path: {warnings:?}");

        let params = spec_params(&specs, "MSHP Cooler");
        assert_eq!(params["number_of_speeds"].as_u64(), Some(4));
        assert_eq!(
            params["speed_control_mode"].as_str(),
            Some("variable_speed")
        );
        assert!(
            params.contains_key("cooling_capacity_ratio_stage_3"),
            "the four-stage ladder is populated"
        );
        // MSHP Cooler.csv Variable_1..4: the first capacity curve's leading
        // coefficient is 1.008993522, not the ASHP fallback's 1.55736.
        assert_eq!(curve_coefficients(params)[0], 1.008993522);

        let cfg = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cfg.common.number_of_speeds, 4);
        assert_eq!(
            cfg.common.speed_control_mode,
            Some(SpeedControlMode::VariableSpeedIdeal)
        );
        assert_eq!(cfg.effective_number_of_speeds(), 4);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::VariableSpeedIdeal
        );
    }

    /// A two-stage cooling-only mini-split downsamples `4 -> 2`, preserves the
    /// `1.2` top-capacity ratio, attaches the ASHP `Double_1..2` fallback
    /// curves, and reports both the downsampling and the fallback in one
    /// consolidated warning.
    #[test]
    fn cooling_only_mini_split_two_stage_downsamples_with_ashp_double_curves() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &mini_split_cooling_of(Some("two stage")),
            &repo_defaults(),
        )
        .expect("a two-stage cooling-only mini-split resolves");
        assert_eq!(warnings.len(), 1, "one consolidated warning: {warnings:?}");
        let message = &warnings[0].message;
        assert!(message.contains("downsampled"), "{message}");
        assert!(message.contains("ASHP Cooler Double_1..2"), "{message}");

        let params = spec_params(&specs, "MSHP Cooler");
        assert_eq!(params["number_of_speeds"].as_u64(), Some(2));
        assert_eq!(params["speed_control_mode"].as_str(), Some("two_speed"));
        assert_eq!(params["cooling_capacity_ratio_stage_0"], json!(0.48889));
        assert_eq!(params["cooling_capacity_ratio_stage_1"], json!(1.2));
        // ASHP Cooler.csv Double_1: leading capacity coefficient 1.658788.
        assert_eq!(curve_coefficients(params)[0], 1.658788);

        let cfg = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cfg.common.number_of_speeds, 2);
        assert_eq!(
            cfg.common.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint)
        );
        assert_eq!(cfg.effective_number_of_speeds(), 2);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::TwoSpeedSetpoint
        );
        assert_eq!(
            cfg.common.stage_cooling_capacities_w.as_ref().map(Vec::len),
            Some(2)
        );
    }

    /// A single-stage cooling-only mini-split stays analytical (no CSV stage
    /// COP lookup), attaches the `ASHP Cooler` `Single_1` fallback curve, and
    /// reports that substitution once.
    #[test]
    fn cooling_only_mini_split_single_stage_stays_analytical_with_ashp_single_curve() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &mini_split_cooling_of(Some("single stage")),
            &repo_defaults(),
        )
        .expect("a single-stage cooling-only mini-split resolves");
        assert_eq!(
            warnings.len(),
            1,
            "one curve-fallback warning: {warnings:?}"
        );
        assert!(
            warnings[0].message.contains("ASHP Cooler Single_1"),
            "{}",
            warnings[0].message
        );

        let params = spec_params(&specs, "MSHP Cooler");
        assert_eq!(params["number_of_speeds"].as_u64(), Some(1));
        assert_eq!(params["speed_control_mode"].as_str(), Some("single_speed"));
        assert!(
            !params.contains_key("cooling_capacity_ratio_stage_0"),
            "the analytical single-speed path emits no CSV stage ratios"
        );
        // ASHP Cooler.csv Single_1: leading capacity coefficient 1.55736.
        assert_eq!(curve_coefficients(params)[0], 1.55736);

        let cfg = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cfg.common.number_of_speeds, 1);
        assert_eq!(
            cfg.common.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(cfg.effective_number_of_speeds(), 1);
        assert_eq!(
            cfg.cooling_speed_control_mode(),
            SpeedControlMode::SingleSpeed
        );
        assert_eq!(cfg.common.stage_cooling_capacities_w, None);
        assert!(
            (cfg.common.cooling_eir.expect("analytical EIR") - BTU_PER_HR_PER_W / 16.0).abs()
                < 1e-12
        );
    }

    /// A two-stage mini-split heat pump runs both axes at two speeds with
    /// genuine two-speed control modes and the ASHP `Double_1..2` fallback
    /// curves, reporting one consolidated warning per axis.
    #[test]
    fn mini_split_heat_pump_two_stage_runs_both_axes_at_two_speeds() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &heat_pump_of_type("mini-split", "<CompressorType>two stage</CompressorType>"),
            &repo_defaults(),
        )
        .expect("a two-stage mini-split heat pump resolves");
        assert_eq!(warnings.len(), 2, "one per axis: {warnings:?}");

        let heater_params = spec_params(&specs, "MSHP Heater");
        assert_eq!(heater_params["number_of_speeds"].as_u64(), Some(2));
        assert_eq!(heater_params["heating_capacity_ratio_stage_0"], json!(0.4));
        assert_eq!(heater_params["heating_capacity_ratio_stage_1"], json!(1.2));
        assert_eq!(curve_coefficients(heater_params)[0], 0.84077409);

        let cooler_params = spec_params(&specs, "MSHP Cooler");
        assert_eq!(cooler_params["number_of_speeds"].as_u64(), Some(2));
        assert_eq!(
            cooler_params["cooling_capacity_ratio_stage_0"],
            json!(0.48889)
        );
        assert_eq!(cooler_params["cooling_capacity_ratio_stage_1"], json!(1.2));
        assert_eq!(curve_coefficients(cooler_params)[0], 1.658788);

        let heater = heat_pump_heater_config(&specs);
        assert_eq!(heater.common.number_of_speeds, 2);
        assert_eq!(
            heater.common.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedTime)
        );
        assert_eq!(heater.effective_number_of_speeds(), 2);

        let cooler = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 2);
        assert_eq!(
            cooler.common.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint)
        );
        assert_eq!(cooler.effective_number_of_speeds(), 2);
    }

    /// A mini-split heat pump that omits `<CompressorType>` keeps the
    /// four-speed variable-speed model on both axes with no degraded-path
    /// warning.
    #[test]
    fn mini_split_heat_pump_without_compressor_type_stays_four_speed_variable() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &heat_pump_of_type("mini-split", ""),
            &repo_defaults(),
        )
        .expect("a mini-split heat pump resolves");
        assert!(warnings.is_empty(), "no degraded path: {warnings:?}");

        for name in ["MSHP Heater", "MSHP Cooler"] {
            let params = spec_params(&specs, name);
            assert_eq!(params["number_of_speeds"].as_u64(), Some(4), "{name}");
            assert_eq!(
                params["speed_control_mode"].as_str(),
                Some("variable_speed"),
                "{name}"
            );
        }
        assert_eq!(
            heat_pump_heater_config(&specs).effective_number_of_speeds(),
            4
        );
        assert_eq!(
            heat_pump_cooler_config(&specs, "MSHP Cooler").effective_number_of_speeds(),
            4
        );
    }

    /// A single-stage mini-split heat pump runs both axes at one speed. The
    /// heater keeps its own `MSHP Heater` `Single_1` curve with no fallback
    /// warning; only the cooler borrows `ASHP Cooler` `Single_1` and reports it.
    #[test]
    fn mini_split_heat_pump_single_stage_runs_both_axes_at_one_speed() {
        let (specs, warnings) = resolve_systems_with_defaults_and_warnings(
            &heat_pump_of_type(
                "mini-split",
                "<CompressorType>single stage</CompressorType>",
            ),
            &repo_defaults(),
        )
        .expect("a single-stage mini-split heat pump resolves");
        assert_eq!(warnings.len(), 1, "only the cooler fallback: {warnings:?}");
        assert!(
            warnings[0].message.contains("ASHP Cooler Single_1"),
            "{}",
            warnings[0].message
        );

        let heater_params = spec_params(&specs, "MSHP Heater");
        assert_eq!(heater_params["number_of_speeds"].as_u64(), Some(1));
        assert!(
            !heater_params.contains_key("heating_capacity_ratio_stage_0"),
            "the heater stays analytical"
        );
        // MSHP Heater.csv Single_1: leading capacity coefficient 1.002928121.
        assert_eq!(curve_coefficients(heater_params)[0], 1.002928121);

        let heater = heat_pump_heater_config(&specs);
        assert_eq!(heater.common.number_of_speeds, 1);
        assert_eq!(
            heater.common.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(heater.effective_number_of_speeds(), 1);
        assert_eq!(heater.common.stage_heating_capacities_w, None);

        let cooler = heat_pump_cooler_config(&specs, "MSHP Cooler");
        assert_eq!(cooler.common.number_of_speeds, 1);
        assert_eq!(
            cooler.common.speed_control_mode,
            Some(SpeedControlMode::SingleSpeed)
        );
        assert_eq!(cooler.effective_number_of_speeds(), 1);
    }

    /// The post-autosize rebuild reproduces the direct resolution's stage
    /// tables, control modes, and curves bit for bit across 1-, 2-, and
    /// 4-speed cooling-only mini-splits.
    #[test]
    fn autosized_mini_split_rebuild_reproduces_stage_tables_modes_and_curves() {
        for compressor in [Some("single stage"), Some("two stage"), None] {
            let direct = resolve_systems_with_defaults_and_warnings(
                &mini_split_cooling_of(compressor),
                &repo_defaults(),
            )
            .expect("the sized mini-split resolves");
            let direct_cfg = heat_pump_cooler_config(&direct.0, "MSHP Cooler");
            let direct_params = spec_params(&direct.0, "MSHP Cooler");

            // Autosize: drop the capacity so the typed config is deferred.
            let autosized_xml = mini_split_cooling_of(compressor)
                .replace("<CoolingCapacity>12000.0</CoolingCapacity>", "");
            let (autosized, _) =
                resolve_systems_with_defaults_and_warnings(&autosized_xml, &repo_defaults())
                    .expect("the autosized mini-split resolves");
            let autosized_params = spec_params(&autosized, "MSHP Cooler");
            assert!(
                autosized_params.contains_key("autosize_cooling"),
                "the capacity is deferred to autosizing"
            );

            // The rebuild takes the same params plus the sized capacity.
            let mut rebuilt_params = autosized_params.clone();
            let rated_capacity_w = direct_params["cooling_capacity_w"]
                .as_f64()
                .expect("the sized capacity");
            rebuilt_params.insert("cooling_capacity_w".to_string(), json!(rated_capacity_w));
            let rebuilt = rebuild_hvac_typed_config(
                "MSHP Cooler",
                &rebuilt_params,
                &DuctDseParams::default(),
            )
            .expect("the autosized mini-split rebuilds");
            let rebuilt_cfg: HeatPumpCoolerConfig = rebuilt.typed().expect("typed cooler config");

            assert_eq!(
                rebuilt_cfg, direct_cfg,
                "{compressor:?}: the rebuild must reproduce the direct typed config"
            );
        }
    }

    /// The post-autosize rebuild reproduces the direct resolution's heater
    /// stage table, control mode, and curves for single-, two-, and default
    /// four-speed mini-split heat pumps.
    #[test]
    fn autosized_mini_split_heat_pump_heater_rebuild_matches_direct_resolution() {
        for compressor in [Some("single stage"), Some("two stage"), None] {
            let declaration = compressor
                .map(|value| format!("<CompressorType>{value}</CompressorType>"))
                .unwrap_or_default();
            let direct = resolve_systems_with_defaults_and_warnings(
                &heat_pump_of_type("mini-split", &declaration),
                &repo_defaults(),
            )
            .expect("the sized mini-split heat pump resolves");
            let direct_heater = heat_pump_heater_config(&direct.0);
            let direct_params = spec_params(&direct.0, "MSHP Heater");

            let autosized_xml = heat_pump_of_type("mini-split", &declaration)
                .replace("<HeatingCapacity>36000.0</HeatingCapacity>", "");
            let (autosized, _) =
                resolve_systems_with_defaults_and_warnings(&autosized_xml, &repo_defaults())
                    .expect("the autosized mini-split heat pump resolves");
            let mut rebuilt_params = spec_params(&autosized, "MSHP Heater").clone();
            let rated_capacity_w = direct_params["heating_capacity_w"]
                .as_f64()
                .expect("the sized capacity");
            rebuilt_params.insert("heating_capacity_w".to_string(), json!(rated_capacity_w));
            let rebuilt = rebuild_hvac_typed_config(
                "MSHP Heater",
                &rebuilt_params,
                &DuctDseParams::default(),
            )
            .expect("the autosized heater rebuilds");
            let rebuilt_cfg: HeatPumpHeaterConfig = rebuilt.typed().expect("typed heater config");
            assert_eq!(
                rebuilt_cfg, direct_heater,
                "{compressor:?}: the rebuild must reproduce the direct heater config"
            );
        }
    }

    /// A cooling-only mini-split carries `FractionCoolLoadServed` through to
    /// its cooler's typed config, leaving the heating axis absent.
    #[test]
    fn cooling_only_mini_split_reads_fraction_cool_load_served() {
        for fraction in [0.0, 0.6, 1.0] {
            let specs = resolve_systems(&mini_split_cooling_systems(&format!(
                "<FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>"
            )))
            .expect("a cooling-only mini-split resolves");
            assert_eq!(specs.len(), 1, "one cooling-only spec");
            assert_eq!(specs[0].name, "MSHP Cooler");
            assert_eq!(
                specs[0]
                    .parameters
                    .get("fraction_load_served")
                    .and_then(Value::as_f64),
                Some(fraction)
            );
            let cfg = heat_pump_cooler_config(&specs, "MSHP Cooler");
            assert_eq!(
                cfg.common.fraction_cooling_load_served,
                Some(fraction),
                "the typed cooler preserves fraction {fraction}"
            );
            assert_eq!(cfg.common.fraction_heating_load_served, None);
        }
    }

    /// A `<CoolingSystem>` mini-split and a `<HeatPump>` mini-split carry the
    /// same cooling fraction into their cooler configs.
    #[test]
    fn mini_split_cooling_system_and_heat_pump_agree_on_the_cooler_fraction() {
        let from_cooling_system = resolve_systems(&mini_split_cooling_systems(
            "<FractionCoolLoadServed>0.6</FractionCoolLoadServed>",
        ))
        .expect("a cooling-only mini-split resolves");
        let from_heat_pump = resolve_systems(&heat_pump_of_type(
            "mini-split",
            "<FractionCoolLoadServed>0.6</FractionCoolLoadServed>",
        ))
        .expect("a mini-split heat pump resolves");
        assert_eq!(
            heat_pump_cooler_config(&from_cooling_system, "MSHP Cooler")
                .common
                .fraction_cooling_load_served,
            Some(0.6),
            "the cooling-system mini-split carries the fraction"
        );
        assert_eq!(
            heat_pump_cooler_config(&from_heat_pump, "MSHP Cooler")
                .common
                .fraction_cooling_load_served,
            Some(0.6),
            "the heat-pump mini-split carries the fraction"
        );
    }

    /// The resolver writes a heating system's fraction to the generic
    /// `fraction_load_served` parameter for both canonical and alias elements.
    #[test]
    fn heating_system_resolution_writes_the_load_fraction_param() {
        for (element, value) in [
            ("FractionHeatLoadServed", 0.4),
            ("FractionHeatingLoadServed", 0.7),
        ] {
            let systems = format!(
                r#"<HVAC><HeatingSystem>
                    <SystemIdentifier id="hs1"/>
                    <HeatingSystemType><Furnace/></HeatingSystemType>
                    <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                    <HeatingCapacity>60000.0</HeatingCapacity>
                    <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.96</Value></AnnualHeatingEfficiency>
                    <{element}>{value}</{element}>
                </HeatingSystem></HVAC>"#
            );
            let specs = resolve_systems(&systems).expect("a gas furnace resolves");
            assert_eq!(
                spec_params(&specs, "Gas Furnace")["fraction_load_served"],
                json!(value),
                "{element} must reach the resolver params"
            );
        }
    }

    /// The five heating classes the resolver builds: the equipment name, the
    /// system type and fuel that select it, and the efficiency element its
    /// builder requires.
    const HEATING_LOAD_FRACTION_CASES: [(&str, &str, &str, &str); 5] = [
        (
            "Gas Furnace",
            "Furnace",
            "natural gas",
            "<AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>",
        ),
        (
            "Electric Furnace",
            "Furnace",
            "electricity",
            "<AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>",
        ),
        (
            "Gas Boiler",
            "Boiler",
            "natural gas",
            "<AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>",
        ),
        (
            "Electric Boiler",
            "Boiler",
            "electricity",
            "<AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>",
        ),
        (
            "Electric Baseboard",
            "ElectricResistance",
            "electricity",
            "<AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>",
        ),
    ];

    /// A ducted HPXML ElectricResistance heating system resolves as an
    /// Electric Furnace so its declared air distribution and fan power are
    /// modeled; a ductless ElectricResistance system remains a baseboard.
    #[test]
    fn ducted_electric_resistance_resolves_as_electric_furnace() {
        let ducted = r#"<HVAC><HeatingSystem>
            <SystemIdentifier id="hs1"/>
            <DistributionSystem idref="HVACDistribution1"/>
            <HeatingSystemType><ElectricResistance/></HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity>36000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>
            <extension><FanPowerWattsPerCFM>0.375</FanPowerWattsPerCFM></extension>
        </HeatingSystem></HVAC>"#;
        let specs = resolve_systems(ducted).expect("ducted electric resistance resolves");
        assert_eq!(specs.len(), 1, "one heating spec");
        let spec = &specs[0];
        assert_eq!(spec.name, "Electric Furnace");
        assert_eq!(
            spec.distribution_system_idref.as_deref(),
            Some("HVACDistribution1")
        );
        let cfg: ElectricFurnaceConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("ducted electric resistance must carry ElectricFurnaceConfig");
        assert!(
            cfg.fan_power_w_per_m3_s.is_some(),
            "the declared fan power must reach the electric furnace config"
        );

        let ductless = r#"<HVAC><HeatingSystem>
            <SystemIdentifier id="hs2"/>
            <HeatingSystemType><ElectricResistance/></HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity>36000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>
        </HeatingSystem></HVAC>"#;
        let specs = resolve_systems(ductless).expect("ductless electric resistance resolves");
        assert_eq!(specs.len(), 1, "one heating spec");
        assert_eq!(specs[0].name, "Electric Baseboard");
    }

    /// A single `<HeatingSystem>` fragment whose type and fuel select the
    /// heating class, wrapped in the minimal `<HVAC>` skeleton.
    fn heating_system_systems(
        system_type: &str,
        fuel: &str,
        efficiency: &str,
        fraction_element: &str,
    ) -> String {
        format!(
            r#"<HVAC><HeatingSystem>
                <SystemIdentifier id="hs1"/>
                <HeatingSystemType><{system_type}/></HeatingSystemType>
                <HeatingSystemFuel>{fuel}</HeatingSystemFuel>
                <HeatingCapacity>60000.0</HeatingCapacity>
                {efficiency}
                {fraction_element}
            </HeatingSystem></HVAC>"#
        )
    }

    /// Every heating class carries HPXML `FractionHeatLoadServed` into its
    /// resolver parameters and its typed payload.
    #[test]
    fn heating_paths_read_fraction_heat_load_served() {
        for (expected_name, system_type, fuel, efficiency) in HEATING_LOAD_FRACTION_CASES {
            let systems = heating_system_systems(
                system_type,
                fuel,
                efficiency,
                "<FractionHeatLoadServed>0.4</FractionHeatLoadServed>",
            );
            let specs = resolve_systems(&systems).expect("the heating system resolves");
            assert_eq!(specs.len(), 1, "{expected_name}: one heating spec");
            let spec = &specs[0];
            assert_eq!(spec.name, expected_name);
            assert_eq!(
                spec.parameters
                    .get("fraction_load_served")
                    .and_then(Value::as_f64),
                Some(0.4),
                "{expected_name}: the resolver writes the load-fraction parameter"
            );
            let typed = spec.typed_config.as_ref().expect("typed config");
            let hares_equipment::ConfigPayload::Typed { data, .. } = &typed.payload else {
                panic!("{expected_name} must carry a typed payload");
            };
            assert_eq!(
                data.get("fraction_load_served").and_then(Value::as_f64),
                Some(0.4),
                "{expected_name}: the typed payload carries the load fraction"
            );
        }
    }

    /// The autosize rebuild preserves every heating class's load fraction from
    /// the resolved parameters.
    #[test]
    fn rebuild_preserves_heating_load_fraction() {
        for (expected_name, system_type, fuel, efficiency) in HEATING_LOAD_FRACTION_CASES {
            let systems = heating_system_systems(
                system_type,
                fuel,
                efficiency,
                "<FractionHeatLoadServed>0.4</FractionHeatLoadServed>",
            );
            let specs = resolve_systems(&systems).expect("the heating system resolves");
            let rebuilt = rebuild_hvac_typed_config(
                expected_name,
                spec_params(&specs, expected_name),
                &DuctDseParams::default(),
            )
            .expect("the heating rebuild succeeds");
            let hares_equipment::ConfigPayload::Typed { data, .. } = &rebuilt.payload else {
                panic!("{expected_name} must rebuild to a typed payload");
            };
            assert_eq!(
                data.get("fraction_load_served").and_then(Value::as_f64),
                Some(0.4),
                "{expected_name}: the rebuild preserves the load fraction"
            );
        }
    }

    /// The resolver writes a cooling system's fraction to the generic
    /// `fraction_load_served` parameter for both canonical and alias elements.
    #[test]
    fn cooling_system_resolution_writes_the_load_fraction_param() {
        for (element, value) in [
            ("FractionCoolLoadServed", 0.2),
            ("FractionCoolingLoadServed", 0.5),
        ] {
            let systems = cooling_systems(&format!(
                r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
                   <CoolingCapacity>24000.0</CoolingCapacity>
                   <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
                   <{element}>{value}</{element}>"#
            ));
            let specs = resolve_systems(&systems).expect("a central AC resolves");
            assert_eq!(
                spec_params(&specs, "Air Conditioner")["fraction_load_served"],
                json!(value),
                "{element} must reach the resolver params"
            );
        }
    }

    /// The two HPXML cooling system types that resolve to a `Room AC`. Both
    /// are EER-rated (a Room AC is not SEER-rated).
    const ROOM_AC_SYSTEM_TYPES: [&str; 2] =
        ["room air conditioner", "packaged terminal air conditioner"];

    /// A single `<CoolingSystem>` fragment selecting a `Room AC` by its
    /// system type, wrapped in the minimal `<HVAC>` skeleton.
    fn room_ac_systems(system_type: &str, fraction_element: &str) -> String {
        cooling_systems(&format!(
            r#"<CoolingSystemType>{system_type}</CoolingSystemType>
               <CoolingCapacity>12000.0</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>EER</Units><Value>11.5</Value></AnnualCoolingEfficiency>
               {fraction_element}"#
        ))
    }

    /// Both cooling system types the resolver builds as a `Room AC` carry
    /// HPXML `FractionCoolLoadServed` into their resolver parameters and
    /// typed payload.
    #[test]
    fn room_ac_paths_read_fraction_cool_load_served() {
        for system_type in ROOM_AC_SYSTEM_TYPES {
            let systems = room_ac_systems(
                system_type,
                "<FractionCoolLoadServed>0.4</FractionCoolLoadServed>",
            );
            let specs = resolve_systems(&systems).expect("the room AC resolves");
            assert_eq!(specs.len(), 1, "{system_type}: one cooling spec");
            let spec = &specs[0];
            assert_eq!(spec.name, "Room AC");
            assert_eq!(
                spec.parameters
                    .get("fraction_load_served")
                    .and_then(Value::as_f64),
                Some(0.4),
                "{system_type}: the resolver writes the load-fraction parameter"
            );
            let typed = spec.typed_config.as_ref().expect("typed config");
            let hares_equipment::ConfigPayload::Typed { data, .. } = &typed.payload else {
                panic!("{system_type} must carry a typed payload");
            };
            assert_eq!(
                data.get("fraction_load_served").and_then(Value::as_f64),
                Some(0.4),
                "{system_type}: the typed payload carries the load fraction"
            );
        }
    }

    /// The autosize rebuild preserves a room AC's load fraction from the
    /// resolved parameters for both cooling system types.
    #[test]
    fn rebuild_preserves_room_ac_load_fraction() {
        for system_type in ROOM_AC_SYSTEM_TYPES {
            let systems = room_ac_systems(
                system_type,
                "<FractionCoolLoadServed>0.4</FractionCoolLoadServed>",
            );
            let specs = resolve_systems(&systems).expect("the room AC resolves");
            let rebuilt = rebuild_hvac_typed_config(
                "Room AC",
                spec_params(&specs, "Room AC"),
                &DuctDseParams::default(),
            )
            .expect("the room AC rebuild succeeds");
            let hares_equipment::ConfigPayload::Typed { data, .. } = &rebuilt.payload else {
                panic!("{system_type} must rebuild to a typed payload");
            };
            assert_eq!(
                data.get("fraction_load_served").and_then(Value::as_f64),
                Some(0.4),
                "{system_type}: the rebuild preserves the load fraction"
            );
        }
    }

    /// A heat pump's heating and cooling fractions are extracted and written
    /// independently, so neither axis leaks into the other.
    #[test]
    fn heat_pump_resolution_keeps_the_two_load_fractions_distinct() {
        let specs = resolve_systems(&heat_pump_of_type(
            "air-to-air",
            "<FractionHeatLoadServed>0.8</FractionHeatLoadServed>\
             <FractionCoolLoadServed>0.7</FractionCoolLoadServed>",
        ))
        .expect("an air-to-air heat pump resolves");
        let heater = spec_params(&specs, "ASHP Heater");
        assert_eq!(heater["fraction_heating_load_served"], json!(0.8));
        assert_eq!(heater["fraction_cooling_load_served"], json!(0.7));
        let cooler = spec_params(&specs, "ASHP Cooler");
        assert_eq!(cooler["fraction_heating_load_served"], json!(0.8));
        assert_eq!(cooler["fraction_cooling_load_served"], json!(0.7));
    }

    /// An out-of-range load fraction fails resolution naming the element,
    /// system kind, system id, and received value rather than being accepted
    /// or silently dropped.
    #[test]
    fn resolution_rejects_out_of_range_load_fraction() {
        let systems =
            mini_split_cooling_systems("<FractionCoolLoadServed>1.2</FractionCoolLoadServed>");
        let err = resolve_systems(&systems).expect_err("an out-of-range fraction is rejected");
        match err {
            HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "FractionCoolLoadServed");
                assert_eq!(system_kind, "CoolingSystem");
                assert_eq!(system_id, "cs1");
                assert_eq!(value_received, "1.2");
            }
            other => panic!("expected InvalidField, got {other}"),
        }
    }

    /// The autosize rebuild preserves a cooling-only mini-split's fraction
    /// from the resolved parameters.
    #[test]
    fn rebuild_preserves_mini_split_cooler_load_fraction() {
        let specs = resolve_systems(&mini_split_cooling_systems(
            "<FractionCoolLoadServed>0.6</FractionCoolLoadServed>",
        ))
        .expect("a cooling-only mini-split resolves");
        let rebuilt = rebuild_hvac_typed_config(
            "MSHP Cooler",
            spec_params(&specs, "MSHP Cooler"),
            &DuctDseParams::default(),
        )
        .expect("the cooler rebuild succeeds");
        let cfg: HeatPumpCoolerConfig = rebuilt.typed().expect("HeatPumpCoolerConfig");
        assert_eq!(cfg.common.fraction_cooling_load_served, Some(0.6));
        assert_eq!(cfg.common.fraction_heating_load_served, None);
    }

    /// The rebuild also preserves a `<HeatPump>` mini-split cooler's fraction
    /// from its explicit cooling key.
    #[test]
    fn rebuild_preserves_heat_pump_cooler_load_fraction() {
        let specs = resolve_systems(&heat_pump_of_type(
            "mini-split",
            "<FractionCoolLoadServed>0.7</FractionCoolLoadServed>",
        ))
        .expect("a mini-split heat pump resolves");
        let rebuilt = rebuild_hvac_typed_config(
            "MSHP Cooler",
            spec_params(&specs, "MSHP Cooler"),
            &DuctDseParams::default(),
        )
        .expect("the cooler rebuild succeeds");
        let cfg: HeatPumpCoolerConfig = rebuilt.typed().expect("HeatPumpCoolerConfig");
        assert_eq!(cfg.common.fraction_cooling_load_served, Some(0.7));
    }

    // ---- BackupAnnualHeatingEfficiency unit handling ----

    /// Helper: build a minimal HeatPump XML fragment with the given backup efficiency
    /// units and value, run resolve_hvac, and return the `backup_eir` from the heater
    /// spec params map.
    fn resolve_backup_eir(units: &str, value: f64) -> Option<f64> {
        let xml = format!(
            r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatPump>
                          <SystemIdentifier id="hp1"/>
                          <HeatPumpType>air-to-air</HeatPumpType>
                          <HeatPumpFuel>electricity</HeatPumpFuel>
                          <HeatingCapacity>36000.0</HeatingCapacity>
                          <CoolingCapacity>36000.0</CoolingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>HSPF</Units>
                            <Value>8.5</Value>
                          </AnnualHeatingEfficiency>
                          <AnnualCoolingEfficiency>
                            <Units>SEER</Units>
                            <Value>16.0</Value>
                          </AnnualCoolingEfficiency>
                          <BackupType>integrated</BackupType>
                          <BackupSystemFuel>electricity</BackupSystemFuel>
                          <BackupAnnualHeatingEfficiency>
                            <Units>{units}</Units>
                            <Value>{value}</Value>
                          </BackupAnnualHeatingEfficiency>
                          <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                          <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
                        </HeatPump>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new()).ok()?;
        let heater = specs.iter().find(|s| s.name.contains("Heater"))?;
        heater.parameters.get("backup_eir").and_then(Value::as_f64)
    }

    /// Percent with value 1.0 (fraction form, 0–1) → EIR = 1.0 (COP = 1).
    /// This is the conventional form used by all OpenStudio-HPXML sample files.
    #[test]
    fn backup_eir_percent_fraction_form_yields_eir_one() {
        // <Units>Percent</Units><Value>1.0</Value> means 100% efficiency as a fraction.
        // EIR = 1 / 1.0 = 1.0 (COP = 1, i.e., electric resistance).
        let eir = resolve_backup_eir("Percent", 1.0).expect("backup_eir must be present");
        assert!(
            (eir - 1.0).abs() < 1e-9,
            "Percent/1.0 must yield EIR=1.0, got {eir}"
        );
    }

    /// Regression: Percent with value 100.0 (percent-out-of-100 form) must be normalized
    /// by dividing by 100 before inverting, yielding EIR = 1.0 (COP = 1).
    #[test]
    fn backup_eir_percent_out_of_100_must_normalize_to_eir_one() {
        // <Units>Percent</Units><Value>100.0</Value> expressing 100% efficiency
        // as percent-out-of-100 must be normalized to fraction before EIR inversion.
        let eir = resolve_backup_eir("Percent", 100.0).expect("backup_eir must be present");
        assert!(
            (eir - 1.0).abs() < 1e-9,
            "Percent/100.0 must yield EIR=1.0 after normalization, got {eir}"
        );
    }

    /// AFUE with value 0.95 → EIR ≈ 1.0526 (gas backup at 95% AFUE).
    #[test]
    fn backup_eir_afue_fraction_yields_correct_eir() {
        let eir = resolve_backup_eir("AFUE", 0.95).expect("backup_eir must be present");
        let expected = 1.0 / 0.95;
        assert!(
            (eir - expected).abs() < 1e-9,
            "AFUE/0.95 must yield EIR≈{expected:.4}, got {eir}"
        );
    }

    /// COP with value 3.5 → EIR ≈ 0.2857.
    #[test]
    fn backup_eir_cop_yields_correct_eir() {
        let eir = resolve_backup_eir("COP", 3.5).expect("backup_eir must be present");
        let expected = 1.0 / 3.5;
        assert!(
            (eir - expected).abs() < 1e-6,
            "COP/3.5 must yield EIR≈{expected:.4}, got {eir}"
        );
    }

    /// Helper: build a minimal HeatPump XML fragment with the given backup efficiency
    /// units and value, run resolve_hvac, and return the `Result<backup_eir>` — propagating
    /// parse errors so error-path tests can assert on the error.
    fn resolve_backup_eir_result(units: &str, value: f64) -> Result<Option<f64>, HpxmlError> {
        let xml = format!(
            r#"
            <HPXML>
              <Building>
                <BuildingDetails>
                  <Systems>
                    <HVAC>
                      <HVACPlant>
                        <HeatPump>
                          <SystemIdentifier id="hp1"/>
                          <HeatPumpType>air-to-air</HeatPumpType>
                          <HeatPumpFuel>electricity</HeatPumpFuel>
                          <HeatingCapacity>36000.0</HeatingCapacity>
                          <CoolingCapacity>36000.0</CoolingCapacity>
                          <AnnualHeatingEfficiency>
                            <Units>HSPF</Units>
                            <Value>8.5</Value>
                          </AnnualHeatingEfficiency>
                          <AnnualCoolingEfficiency>
                            <Units>SEER</Units>
                            <Value>16.0</Value>
                          </AnnualCoolingEfficiency>
                          <BackupType>integrated</BackupType>
                          <BackupSystemFuel>electricity</BackupSystemFuel>
                          <BackupAnnualHeatingEfficiency>
                            <Units>{units}</Units>
                            <Value>{value}</Value>
                          </BackupAnnualHeatingEfficiency>
                          <BackupHeatingCapacity>10000.0</BackupHeatingCapacity>
                          <FractionHeatLoadServed>1.0</FractionHeatLoadServed>
                          <FractionCoolLoadServed>1.0</FractionCoolLoadServed>
                        </HeatPump>
                      </HVACPlant>
                    </HVAC>
                  </Systems>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist");
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details.clone();
        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())?;
        let heater = specs
            .iter()
            .find(|s| s.name.contains("Heater"))
            .ok_or_else(|| HpxmlError::Parse("no heater spec found".into()))?;
        Ok(heater.parameters.get("backup_eir").and_then(Value::as_f64))
    }

    /// Unrecognized units (e.g. "Joules") must produce a loud invalid-field error, not a
    /// silent default.
    #[test]
    fn backup_eir_unknown_units_produces_invalid_field() {
        let err = resolve_backup_eir_result("Joules", 1.0).unwrap_err();
        assert!(
            matches!(err, HpxmlError::InvalidField { .. }),
            "unrecognized units must produce HpxmlError::InvalidField, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("Joules"),
            "error message must name the unrecognized unit, got: {msg}"
        );
    }

    /// HSPF and HSPF2 are valid HeatingEfficiencyUnits per the HPXML XSD, but are seasonal
    /// metrics that do not apply to a backup resistance or gas strip. They must be rejected
    /// with a loud invalid-field error.
    #[test]
    fn backup_eir_hspf_rejected_for_backup_strip() {
        let err = resolve_backup_eir_result("HSPF", 8.5).unwrap_err();
        assert!(
            matches!(err, HpxmlError::InvalidField { .. }),
            "HSPF for backup must produce HpxmlError::InvalidField, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("HSPF"),
            "error message must name HSPF, got: {msg}"
        );
    }

    // HSPF2_TO_HSPF_FACTOR must be 1/0.85, not 1/0.95.
    // Per MINHERS Addendum 71f (RESNET, adopted from AHRI), the HSPF2/HSPF ratio for
    // ducted split-system heat pumps is 0.85 (≈15% reduction), whereas the SEER2/SEER
    // ratio is 0.95 (≈5% reduction). Using 0.95 for HSPF2 overstates COP by ~10%.
    #[test]
    fn hspf2_to_hspf_factor_is_one_over_0_85() {
        let canonical = canonicalize_rating(HvacRatingKind::Hspf2, 9.0, false);
        assert_eq!(
            canonical.kind.unit_label(),
            "HSPF",
            "unit label must be HSPF after conversion"
        );

        let expected = 9.0_f64 / 0.85;
        assert!(
            (canonical.value - expected).abs() < expected * 0.001,
            "HSPF2=9.0 must convert to HSPF≈{expected:.4}, got {}",
            canonical.value
        );
    }

    // Sanity check: SEER2→SEER factor for ducted systems must remain 1/0.95, independent of
    // the HSPF2→HSPF correction. The two conversion factors are distinct (0.85 vs. 0.95).
    #[test]
    fn seer2_to_seer_factor_is_one_over_0_95() {
        let canonical = canonicalize_rating(HvacRatingKind::Seer2, 14.0, false);
        assert_eq!(canonical.kind.unit_label(), "SEER");
        let expected = 14.0_f64 / 0.95;
        assert!(
            (canonical.value - expected).abs() < expected * 0.001,
            "SEER2=14.0 must convert to SEER≈{expected:.4}, got {}",
            canonical.value
        );
    }

    // EER2 must be converted to EER by the RESNET 301-2022 Addendum C-2024
    // factor: 1/0.95 for ducted split/packaged systems.
    #[test]
    fn eer2_ducted_is_converted_to_eer_with_resnet_301_2022_factor() {
        let canonical = canonicalize_rating(HvacRatingKind::Eer2, 10.0, false);
        assert_eq!(
            canonical.kind.unit_label(),
            "EER",
            "EER2 must normalize to label 'EER'"
        );
        assert_eq!(canonical.conversion, RatingConversion::ResnetRegression);

        let expected = 10.0_f64 / 0.95;
        assert!(
            (canonical.value - expected).abs() < expected * 0.001,
            "EER2=10.0 must convert to EER≈{expected:.4} (factor 1/0.95), got {}",
            canonical.value
        );
        assert!(
            canonical.value > 10.0,
            "EER2=10.0 must yield EER > 10.0 since EER2 < EER for same unit"
        );
    }

    // A ductless system's EER2 equals its EER: RESNET 301-2022 Addendum
    // C-2024 Table 4.4.4.1(1) gives a ratio of 1.00 for ductless equipment.
    #[test]
    fn eer2_ductless_passes_through_unchanged() {
        let canonical = canonicalize_rating(HvacRatingKind::Eer2, 10.0, true);
        assert_eq!(canonical.kind.unit_label(), "EER");
        assert!(
            (canonical.value - 10.0).abs() < 1e-12,
            "ductless EER2=10.0 must equal EER=10.0, got {}",
            canonical.value
        );
    }

    // Plain EER must pass through canonicalization unchanged: no conversion applied.
    #[test]
    fn eer_passthrough_unchanged() {
        let canonical = canonicalize_rating(HvacRatingKind::Eer, 10.0, false);
        assert_eq!(canonical.kind.unit_label(), "EER");
        assert_eq!(canonical.conversion, RatingConversion::Direct);
        assert!(
            (canonical.value - 10.0).abs() < 1e-9,
            "EER=10.0 must pass through unchanged, got {}",
            canonical.value
        );
    }

    // Ductless/mini-split heat pumps use HSPF2/HSPF ratio ≈ 0.90 (≈10% reduction)
    // per RESNET MINHERS Addendum 71f. Ductless units have no external static pressure
    // duct penalty, so the test-procedure impact is milder than for ducted units (0.85).
    #[test]
    fn hspf2_to_hspf_factor_is_one_over_0_90_for_ductless() {
        let canonical = canonicalize_rating(HvacRatingKind::Hspf2, 9.0, true);
        assert_eq!(
            canonical.kind.unit_label(),
            "HSPF",
            "unit label must be HSPF after conversion"
        );

        let expected = 9.0_f64 / 0.90;
        assert!(
            (canonical.value - expected).abs() < expected * 0.001,
            "HSPF2=9.0 ductless must convert to HSPF≈{expected:.4} (1/0.90), got {}",
            canonical.value
        );
        // Ductless HSPF (10.0 = 9.0/0.90) must be GREATER than the wrong
        // SEER2 factor (1/0.95 → 9.47) and LESS than the ducted HSPF2 factor
        // (1/0.85 → 10.59), proving the conversion uses the ductless factor.
        assert!(
            canonical.value > 9.0 / 0.95,
            "ductless HSPF2 must NOT use the SEER2 factor 1/0.95, got {}",
            canonical.value
        );
        assert!(
            canonical.value < 9.0 / 0.85,
            "ductless HSPF2 must NOT use the ducted factor 1/0.85, got {}",
            canonical.value
        );
    }

    // Ductless/mini-split SEER2 = SEER (ratio 1.00) per RESNET MINHERS Addendum 71f.
    // The AHRI 210/240-2023 test-procedure change for external static pressure
    // does not affect ductless units, so SEER2 = SEER for mini-splits.
    #[test]
    fn seer2_to_seer_factor_is_one_for_ductless() {
        let canonical = canonicalize_rating(HvacRatingKind::Seer2, 14.0, true);
        assert_eq!(
            canonical.kind.unit_label(),
            "SEER",
            "unit label must be SEER after conversion"
        );
        // SEER2 = SEER for ductless (factor 1.0), so value unchanged.
        assert!(
            (canonical.value - 14.0).abs() < 1e-9,
            "SEER2=14.0 ductless must equal SEER=14.0 (factor 1.0), got {}",
            canonical.value
        );
        // Must NOT equal the ducted conversion (14.0 / 0.95 ≈ 14.74).
        let ducted = 14.0_f64 / 0.95;
        assert!(
            (canonical.value - ducted).abs() > 0.5,
            "SEER2=14.0 ductless must NOT equal ducted conversion {ducted:.2}, got {}",
            canonical.value
        );
    }

    // PERCENT values > 1.0 are interpreted as percent-out-of-100 form and
    // divided by 100 to yield a fraction. A HPXML <Value>95</Value> with
    // <Units>Percent</Units> should normalize to 0.95 (fraction form).
    #[test]
    fn percent_value_above_one_divided_by_100() {
        let canonical = canonicalize_rating(HvacRatingKind::Percent, 95.0, false);
        assert_eq!(
            canonical.kind.unit_label(),
            "Percent",
            "unit label must be Percent after normalization"
        );
        assert!(
            (canonical.value - 0.95).abs() < 1e-9,
            "95% must normalize to 0.95 fraction, got {}",
            canonical.value
        );
    }

    // PERCENT values ≤ 1.0 are already in fraction form (the HPXML convention).
    // 1.0 means 100% efficient, 0.95 means 95% efficient — value passes through.
    #[test]
    fn percent_value_at_one_passes_through() {
        let canonical = canonicalize_rating(HvacRatingKind::Percent, 1.0, false);
        assert_eq!(canonical.kind.unit_label(), "Percent");
        assert!(
            (canonical.value - 1.0).abs() < 1e-9,
            "1.0 fraction must pass through unchanged, got {}",
            canonical.value
        );
    }

    // PERCENT value already in fraction form (e.g. 0.95) passes through
    // without modification — no false-positive reinterpretation.
    #[test]
    fn percent_value_below_one_passes_through() {
        let canonical = canonicalize_rating(HvacRatingKind::Percent, 0.95, false);
        assert_eq!(canonical.kind.unit_label(), "Percent");
        assert!(
            (canonical.value - 0.95).abs() < 1e-9,
            "0.95 fraction must pass through unchanged, got {}",
            canonical.value
        );
    }

    // PERCENT values in percent-out-of-100 form that are still ≤ 1.0 after
    // division by 100 (e.g. 0.99 → 0.0099) pass through as-is. The threshold
    // check is on the input, not the output — a value of 0.99 is already in
    // fraction form and represents 99% efficiency.
    #[test]
    fn percent_value_near_zero_passes_through() {
        let canonical = canonicalize_rating(HvacRatingKind::Percent, 0.01, false);
        assert_eq!(canonical.kind.unit_label(), "Percent");
        assert!(
            (canonical.value - 0.01).abs() < 1e-9,
            "0.01 fraction must pass through unchanged, got {}",
            canonical.value
        );
    }

    // -----------------------------------------------------------------------
    // MSHP Cooler SEER-dependent SHR and capacity ratio scaling tests
    // -----------------------------------------------------------------------

    /// Reference SHR vector for MSHP Cooler at 20 SEER (per CSV).
    const REF_SHR: [f64; 4] = [0.86256, 0.7987, 0.75709, 0.70255];

    /// Reference capacity ratio vector for MSHP Cooler at 20 SEER (per CSV).
    const REF_CAPS: [f64; 4] = [0.40741, 0.55556, 0.70370, 1.0];

    #[test]
    fn mshp_cooler_shr_differentiates_at_least_three_seer_tiers() {
        let shr_13 = scale_mshp_cooler_shrs_for_seer(13.0, &REF_SHR);
        let shr_20 = scale_mshp_cooler_shrs_for_seer(20.0, &REF_SHR);
        let shr_33 = scale_mshp_cooler_shrs_for_seer(33.0, &REF_SHR);

        // At the reference SEER, SHR values should be close to the CSV originals.
        for (i, (s, r)) in shr_20.iter().zip(REF_SHR.iter()).enumerate() {
            assert!(
                (s - r).abs() < 1e-6,
                "SEER 20 speed {i}: scaling should preserve reference SHR at reference SEER; \
                 got {s}, expected {r}"
            );
        }

        // Higher SEER → lower SHR (more dehumidification) at every speed.
        for i in 0..4 {
            assert!(
                shr_33[i] < shr_20[i],
                "SEER 33 speed {i}: expected SHR ({}) < SEER 20 SHR ({})",
                shr_33[i],
                shr_20[i]
            );
            assert!(
                shr_13[i] > shr_20[i],
                "SEER 13 speed {i}: expected SHR ({}) > SEER 20 SHR ({})",
                shr_13[i],
                shr_20[i]
            );
        }

        // The SHR spread is measurable (≥ 0.01 at rated speed).
        let rated_spread = shr_13[3] - shr_33[3];
        assert!(
            rated_spread >= 0.01,
            "rated SHR spread {rated_spread} across 13-33 SEER too small to distinguish"
        );

        // All SHR values are bounded in the valid range.
        for (i, s) in shr_13.iter().enumerate() {
            assert!(
                (0.6..=1.0).contains(s),
                "SEER 13 speed {i}: SHR {s} out of valid [0.6, 1.0] range"
            );
        }
        for (i, s) in shr_33.iter().enumerate() {
            assert!(
                (0.6..=1.0).contains(s),
                "SEER 33 speed {i}: SHR {s} out of valid [0.6, 1.0] range"
            );
        }
    }

    #[test]
    fn mshp_cooler_capacity_ratios_not_bit_identical_across_seer_tiers() {
        let caps_13 = scale_mshp_cooler_capacity_ratios_for_seer(13.0, &REF_CAPS);
        let caps_20 = scale_mshp_cooler_capacity_ratios_for_seer(20.0, &REF_CAPS);
        let caps_33 = scale_mshp_cooler_capacity_ratios_for_seer(33.0, &REF_CAPS);

        // At reference SEER, ratios are unchanged.
        for (i, (c, r)) in caps_20.iter().zip(REF_CAPS.iter()).enumerate() {
            assert!(
                (c - r).abs() < 1e-6,
                "SEER 20 speed {i}: scaling should preserve reference cap ratio at reference SEER; \
                 got {c}, expected {r}"
            );
        }

        // Higher SEER → lower capacity ratio (better turndown) for non-max speeds.
        for i in 0..3 {
            assert!(
                caps_33[i] < caps_20[i],
                "SEER 33 speed {i}: expected cap ratio ({}) < SEER 20 cap ratio ({})",
                caps_33[i],
                caps_20[i]
            );
            assert!(
                caps_13[i] > caps_20[i],
                "SEER 13 speed {i}: expected cap ratio ({}) > SEER 20 cap ratio ({})",
                caps_13[i],
                caps_20[i]
            );
        }

        // Max speed (index 3) stays at 1.0 for all SEER tiers.
        for seer_label in ["13", "20", "33"] {
            let caps = match seer_label {
                "13" => &caps_13,
                "20" => &caps_20,
                _ => &caps_33,
            };
            assert!(
                (caps[3] - 1.0).abs() < 1e-9,
                "SEER {seer_label} max speed cap ratio must be 1.0, got {}",
                caps[3]
            );
        }

        // Minimum capacity ratio (speed 0) spreads measurably.
        let turndown_spread = caps_13[0] - caps_33[0];
        assert!(
            turndown_spread >= 0.05,
            "minimum capacity ratio spread {turndown_spread} across 13-33 SEER too small; \
             turndown should differ measurably"
        );

        // All ratios are in the valid range.
        for caps in [&caps_13, &caps_20, &caps_33] {
            for (i, c) in caps.iter().enumerate() {
                assert!(
                    (0.0..=1.0).contains(c),
                    "speed {i}: capacity ratio {c} out of valid range"
                );
            }
            // Monotonic: ratios increase with each speed.
            for i in 1..caps.len() {
                assert!(
                    caps[i] > caps[i - 1],
                    "capacity ratios must be monotonically increasing; \
                     speed {i} = {} ≤ speed {} = {}",
                    caps[i],
                    i - 1,
                    caps[i - 1]
                );
            }
        }
    }

    #[test]
    fn mshp_cooler_single_element_cap_ratio_treated_as_rated_speed_anchor() {
        // Single-speed equipment: the single SHR element is scaled normally.
        let shrs_1 = [0.75];
        let scaled = scale_mshp_cooler_shrs_for_seer(25.0, &shrs_1);
        assert_eq!(scaled.len(), 1);
        // With a single element (i=0), ALPHA[0] = -0.0008 applies, so:
        // 0.75 + (-0.0008)*(25-20) = 0.75 - 0.004 = 0.746
        assert!((scaled[0] - 0.746).abs() < 1e-6);

        let caps_1 = [0.85];
        let scaled_caps = scale_mshp_cooler_capacity_ratios_for_seer(25.0, &caps_1);
        // Single element = last element = max speed → stays at 1.0
        assert!((scaled_caps[0] - 1.0).abs() < 1e-9);
    }

    /// A required input a builder cannot find is `MissingField` naming the
    /// HPXML element, never a silent "no typed config" outcome: a spec
    /// silently left raw would run its defaults with the input's value
    /// nowhere in the error log.
    #[test]
    fn hvac_builder_missing_input_names_the_element() {
        let duct_params = DuctDseParams::default();
        let ac_params = Map::from_iter([
            ("cooling_capacity_w".to_string(), json!(12_000.0)),
            ("zone_id".to_string(), json!(2u16)),
        ]);
        let err = try_build_central_ac_config("Air Conditioner", &ac_params, &duct_params)
            .expect_err("an Air Conditioner without an efficiency rating is a MissingField");
        assert!(
            matches!(&err, HpxmlError::MissingField { path, .. } if *path == "CoolingSystem/AnnualCoolingEfficiency"),
            "expected MissingField naming the efficiency element, got: {err}"
        );
        assert!(
            err.to_string().contains("CSPF"),
            "the missing-efficiency guidance must include CSPF: {err}"
        );

        let room_params = Map::from_iter([
            ("cooling_capacity_w".to_string(), json!(5_000.0)),
            ("zone_id".to_string(), json!(3u16)),
        ]);
        let err = try_build_room_ac_config("Room AC", &room_params)
            .expect_err("a Room AC without an efficiency rating is a MissingField");
        assert!(
            matches!(&err, HpxmlError::MissingField { path, .. } if *path == "CoolingSystem/AnnualCoolingEfficiency"),
            "expected MissingField naming the efficiency element, got: {err}"
        );
        assert!(
            err.to_string().contains("CSPF"),
            "the room-AC efficiency guidance must include CSPF: {err}"
        );

        let furnace_params = Map::from_iter([
            ("efficiency_cop".to_string(), json!(1.0)),
            ("zone_id".to_string(), json!(2u16)),
        ]);
        let err = try_build_electric_furnace_config(
            "Electric Furnace",
            &furnace_params,
            &duct_params,
        )
        .expect_err(
            "an Electric Furnace without a capacity and without autosize_heating is a MissingField",
        );
        assert!(
            matches!(&err, HpxmlError::MissingField { path, .. } if *path == "HeatingSystem/HeatingCapacity"),
            "expected MissingField naming the capacity element, got: {err}"
        );
    }

    /// A rebuild error is the builder's own named error, not the generic
    /// rebuild message: the dispatch's former `None` → `rebuild_failed`
    /// mapping (which swallowed the missing-input name) is gone, and a
    /// rebuild that fails construction carries the element and cause.
    #[test]
    fn hvac_typed_config_rebuild_error_fails_construction() {
        let duct_params = DuctDseParams::default();
        for (name, kind, params, needle) in [
            (
                "Air Conditioner",
                "Central AC",
                json!({
                    "cooling_capacity_w": 12_000.0,
                    "zone_id": 2,
                }),
                "CoolingSystem/AnnualCoolingEfficiency",
            ),
            (
                "Room AC",
                "Room AC",
                json!({
                    "cooling_capacity_w": 5_000.0,
                    "zone_id": 3,
                }),
                "CoolingSystem/AnnualCoolingEfficiency",
            ),
            (
                "Electric Furnace",
                "Electric Furnace",
                json!({
                    "efficiency_cop": 1.0,
                    "zone_id": 2,
                }),
                "HeatingSystem/HeatingCapacity",
            ),
        ] {
            let params: Map<String, Value> = params.as_object().cloned().unwrap();
            let err = rebuild_hvac_typed_config(name, &params, &duct_params)
                .expect_err("the rebuild propagates the builder's named error");
            let message = err.to_string();
            assert!(
                message.contains(kind) && message.contains(needle),
                "the rebuild's error names the equipment and the missing element, got: {message}"
            );
        }

        // The unknown-name error names the name (the dispatch's own arm).
        let err = rebuild_hvac_typed_config("Not An Equipment", &Map::new(), &duct_params)
            .expect_err("an unrecognized name is an error naming it");
        assert!(
            err.to_string().contains("Not An Equipment"),
            "the error names the equipment, got: {err}"
        );
    }

    /// A malformed nested `curves` payload fails the rebuild with an error
    /// naming the equipment rather than being silently dropped.
    #[test]
    fn rebuild_rejects_malformed_curves() {
        let duct_params = DuctDseParams::default();
        let params: Map<String, Value> = json!({
            "cooling_capacity_w": 12_000.0,
            "efficiency_seer": 16.0,
            "number_of_speeds": 2,
            "zone_id": 1,
            "curves": { "stages": [], "unknown_key": 1 },
        })
        .as_object()
        .cloned()
        .unwrap();
        let err = rebuild_hvac_typed_config("Air Conditioner", &params, &duct_params)
            .expect_err("an unknown curves key must fail the rebuild");
        assert!(
            err.to_string().contains("curves"),
            "the error names the curve payload, got: {err}"
        );
    }

    /// The autosize rebuild reads `number_of_speeds` and the setpoint sources
    /// fail-closed: absent and JSON-null keep their defaults, valid values
    /// succeed, and a malformed value is a `Parse` naming the equipment, key,
    /// received value, and underlying cause.
    #[test]
    fn autosize_rebuild_rejects_malformed_speed_and_setpoint_params() {
        let duct_params = DuctDseParams::default();
        let base = || {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(10_000.0));
            params.insert("efficiency_cop".to_string(), json!(1.0));
            params
        };

        // Absent and JSON-null number_of_speeds keep the 1 default.
        for absent in [None, Some(Value::Null)] {
            let mut params = base();
            if let Some(v) = absent {
                params.insert("number_of_speeds".to_string(), v);
            }
            let rebuilt = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
                .expect("absent or null number_of_speeds defaults to 1");
            let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("ElectricFurnaceConfig");
            assert_eq!(cfg.number_of_speeds, 1);
        }

        // A valid unsigned integer in 1..=255 is accepted.
        for valid in [1u64, 3, 255] {
            let mut params = base();
            params.insert("number_of_speeds".to_string(), json!(valid));
            let rebuilt = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
                .expect("a valid speed count rebuilds");
            let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("ElectricFurnaceConfig");
            assert_eq!(u64::from(cfg.number_of_speeds), valid);
        }

        // Malformed values fail with a Parse naming equipment, key, and value.
        for bad in [
            json!(0),
            json!(2.0),
            json!(-1),
            json!("2"),
            json!(256),
            json!(true),
        ] {
            let mut params = base();
            params.insert("number_of_speeds".to_string(), bad.clone());
            let err = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
                .expect_err("a malformed speed count must fail the rebuild");
            let message = err.to_string();
            assert!(
                matches!(&err, HpxmlError::Parse(_))
                    && message.contains("Electric Furnace")
                    && message.contains("number_of_speeds")
                    && message.contains(&bad.to_string()),
                "bad number_of_speeds {bad}: got {message}"
            );
        }

        // Absent and JSON-null setpoint sources are Ok(None); a valid source
        // parses; a malformed one is a Parse naming equipment, key, and value.
        for absent in [None, Some(Value::Null)] {
            let mut params = base();
            if let Some(v) = absent {
                params.insert("heating_setpoint_source".to_string(), v);
            }
            let rebuilt = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
                .expect("absent or null setpoint source is accepted");
            let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("ElectricFurnaceConfig");
            assert_eq!(cfg.setpoint.heating_setpoint_source, None);
        }

        let mut params = base();
        params.insert(
            "heating_setpoint_source".to_string(),
            json!({"kind": "column_ref", "col_idx": 3}),
        );
        let rebuilt = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
            .expect("a valid setpoint source rebuilds");
        let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("ElectricFurnaceConfig");
        assert!(matches!(
            cfg.setpoint.heating_setpoint_source,
            Some(ScheduleSourceConfig::ColumnRef { col_idx: 3, .. })
        ));

        let mut params = base();
        let bad = json!({"kind": "column_ref", "col_idx": "not-a-number"});
        params.insert("heating_setpoint_source".to_string(), bad.clone());
        let err = rebuild_hvac_typed_config("Electric Furnace", &params, &duct_params)
            .expect_err("a malformed setpoint source must fail the rebuild");
        let message = err.to_string();
        assert!(
            matches!(&err, HpxmlError::Parse(_))
                && message.contains("Electric Furnace")
                && message.contains("heating_setpoint_source")
                && message.contains("not-a-number"),
            "bad setpoint source: got {message}"
        );
    }

    /// The rebuild validates the original zone parameter before a typed `u16`
    /// conversion can truncate it or a wrong type can read as an absent zone.
    #[test]
    fn autosize_rebuild_rejects_malformed_zone_id_params() {
        for bad in [
            json!(70_000),
            json!(0),
            json!(-1),
            json!(1.5),
            json!("bad"),
            json!(true),
            json!([1]),
            json!({"zone": 1}),
        ] {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(10_000.0));
            params.insert("efficiency_cop".to_string(), json!(1.0));
            params.insert("zone_id".to_string(), bad.clone());

            let err =
                rebuild_hvac_typed_config("Electric Furnace", &params, &DuctDseParams::default())
                    .expect_err("a malformed zone id must fail the rebuild");
            let message = err.to_string();
            assert!(
                matches!(&err, HpxmlError::Parse(_))
                    && message.contains("Electric Furnace")
                    && message.contains("zone_id")
                    && message.contains(&bad.to_string()),
                "bad zone_id {bad}: got {message}"
            );
        }

        for (zone, expected) in [
            (json!(1), Some(1)),
            (json!(1.0), Some(1)),
            (json!(65_535), Some(65_535)),
            (json!(65_535.0), Some(65_535)),
            (Value::Null, None),
        ] {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(10_000.0));
            params.insert("efficiency_cop".to_string(), json!(1.0));
            params.insert("zone_id".to_string(), zone.clone());

            let rebuilt =
                rebuild_hvac_typed_config("Electric Furnace", &params, &DuctDseParams::default())
                    .expect("a valid or null zone id rebuilds");
            let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("ElectricFurnaceConfig");
            assert_eq!(cfg.zone_id, expected, "zone_id {zone}");
        }
    }

    /// A missing capacity is "typed config pending autosizing" only when the
    /// spec is flagged for autosizing: the resolver maps a capacity
    /// `MissingField` to a pending spec when `autosize_heating` is set, and
    /// a missing input autosizing cannot supply (the efficiency) is an error.
    #[test]
    fn missing_capacity_is_pending_only_when_autosizing() {
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = XmlNode {
            name: String::new(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Systems".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![XmlNode {
                    name: "HVAC".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![electric_furnace_xml(None, Some("1.0"))],
                }],
            }],
        };

        let defaults = DefaultsStore::empty();
        let mut specs = Vec::new();
        resolve_hvac(&building, None, &defaults, &mut specs, &mut Vec::new())
            .expect("the flagged furnace stays pending for autosizing");
        let spec = specs
            .iter()
            .find(|s| s.name == "Electric Furnace")
            .expect("must resolve Electric Furnace");
        assert!(
            spec.typed_config.is_none() && spec.parameters.contains_key("autosize_heating"),
            "the capacity MissingField maps to a pending spec under the autosize flag"
        );

        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = XmlNode {
            name: String::new(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Systems".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![XmlNode {
                    name: "HVAC".into(),
                    attrs: HashMap::new(),
                    text: String::new(),
                    children: vec![electric_furnace_xml(Some("36000"), None)],
                }],
            }],
        };
        let err = resolve_hvac(
            &building,
            None,
            &DefaultsStore::empty(),
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .expect_err("a missing efficiency is not a capacity autosizing supplies");
        assert!(
            matches!(&err, HpxmlError::MissingField { path, .. } if *path == "HeatingSystem/AnnualHeatingEfficiency"),
            "expected MissingField naming the efficiency element, got: {err}"
        );
    }

    fn electric_furnace_xml(capacity_btu_h: Option<&str>, cop: Option<&str>) -> XmlNode {
        let mut children = vec![XmlNode {
            name: "HeatingSystemType".into(),
            attrs: HashMap::new(),
            text: String::new(),
            children: vec![XmlNode {
                name: "Furnace".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![],
            }],
        }];
        children.push(XmlNode {
            name: "HeatingSystemFuel".into(),
            attrs: HashMap::new(),
            text: "electricity".into(),
            children: vec![],
        });
        if let Some(capacity) = capacity_btu_h {
            children.push(XmlNode {
                name: "HeatingCapacity".into(),
                attrs: HashMap::new(),
                text: capacity.into(),
                children: vec![],
            });
        }
        if let Some(cop) = cop {
            children.push(XmlNode {
                name: "AnnualHeatingEfficiency".into(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![
                    XmlNode {
                        name: "Units".into(),
                        attrs: HashMap::new(),
                        text: "COP".into(),
                        children: vec![],
                    },
                    XmlNode {
                        name: "Value".into(),
                        attrs: HashMap::new(),
                        text: cop.into(),
                        children: vec![],
                    },
                ],
            });
        }
        XmlNode {
            name: "HeatingSystem".into(),
            attrs: HashMap::new(),
            text: String::new(),
            children,
        }
    }

    // ---- Units-aware capacity routing ----

    /// Resolve HVAC specs from a `<Systems>` fragment wrapped in the minimal
    /// building skeleton, returning the resolver's result.
    fn resolve_systems(systems: &str) -> Result<Vec<EquipmentSpec>, HpxmlError> {
        resolve_systems_with_warnings(systems).map(|(specs, _)| specs)
    }

    fn gas_furnace_systems(capacity_element: &str) -> String {
        format!(
            r#"<HVAC><HeatingSystem>
                <SystemIdentifier id="hs1"/>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                {capacity_element}
                <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
            </HeatingSystem></HVAC>"#
        )
    }

    fn gas_furnace_capacity_w(specs: &[EquipmentSpec]) -> f64 {
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec");
        let cfg: GasFurnaceConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("GasFurnaceConfig");
        cfg.capacity_w
    }

    #[test]
    fn heating_capacity_declared_units_are_converted_to_watts() {
        for (units, value, expected_w) in [
            ("W", "18000", 18_000.0),
            ("kW", "18", 18_000.0),
            ("kBtu/h", "18", 5_275.279_26),
            ("Btu/h", "18000", 5_275.279_26),
        ] {
            let systems = gas_furnace_systems(&format!(
                "<HeatingCapacity units=\"{units}\">{value}</HeatingCapacity>"
            ));
            let specs = resolve_systems(&systems).expect("valid capacity resolves");
            let cap_w = gas_furnace_capacity_w(&specs);
            assert!(
                (cap_w - expected_w).abs() < 0.01,
                "units={units} value={value} must resolve to {expected_w} W, got {cap_w}"
            );
        }
    }

    #[test]
    fn cooling_capacity_declared_units_are_converted_to_watts() {
        let systems = r#"<HVAC><CoolingSystem>
                <SystemIdentifier id="cs1"/>
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingCapacity units="kW">7</CoolingCapacity>
                <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
            </CoolingSystem></HVAC>"#;
        let specs = resolve_systems(systems).expect("valid cooling capacity resolves");
        let spec = specs
            .iter()
            .find(|s| s.name == "Air Conditioner")
            .expect("Air Conditioner spec");
        let cfg: CentralAirConditionerConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("CentralAirConditionerConfig");
        assert_eq!(
            cfg.capacity_w, 7_000.0,
            "CoolingCapacity 7 kW must be read as 7000 W"
        );
    }

    #[test]
    fn heating_capacity_without_units_stays_bit_exact_btu_h() {
        let systems = gas_furnace_systems("<HeatingCapacity>36000</HeatingCapacity>");
        let specs = resolve_systems(&systems).expect("valid capacity resolves");
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec");
        let cap_w = spec.parameters["heating_capacity_w"]
            .as_f64()
            .expect("capacity");
        assert_eq!(cap_w, conv::power_btu_h_to_w(36_000.0));
    }

    #[test]
    fn malformed_heating_capacity_is_an_error_not_autosizing() {
        for text in ["abc", "NaN"] {
            let systems =
                gas_furnace_systems(&format!("<HeatingCapacity>{text}</HeatingCapacity>"));
            let err = resolve_systems(&systems)
                .expect_err("a present but malformed capacity must fail, not autosize");
            assert!(
                matches!(err, HpxmlError::Parse(_)),
                "capacity text {text:?}: {err}"
            );
        }
    }

    #[test]
    fn unknown_capacity_unit_is_an_error() {
        let systems = gas_furnace_systems("<HeatingCapacity units=\"ton\">3</HeatingCapacity>");
        let err = resolve_systems(&systems).expect_err("an ambiguous unit must fail, not autosize");
        assert!(
            matches!(err, HpxmlError::UnrecognisedUnit { .. }),
            "got: {err}"
        );
    }

    #[test]
    fn malformed_capacity_on_a_second_system_is_caught() {
        let systems = r#"<HVAC>
                <HeatingSystem>
                    <SystemIdentifier id="hs1"/>
                    <HeatingSystemType><Furnace/></HeatingSystemType>
                    <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                    <HeatingCapacity>36000</HeatingCapacity>
                    <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
                </HeatingSystem>
                <HeatingSystem>
                    <SystemIdentifier id="hs2"/>
                    <HeatingSystemType><Furnace/></HeatingSystemType>
                    <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                    <HeatingCapacity>not-a-number</HeatingCapacity>
                    <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
                </HeatingSystem>
            </HVAC>"#;
        let err = resolve_systems(systems)
            .expect_err("the second system's malformed capacity must be caught");
        assert!(matches!(err, HpxmlError::Parse(_)), "got: {err}");
    }

    #[test]
    fn autosizing_limit_capacity_units_are_converted_to_watts() {
        let systems = r#"<HVAC><HeatingSystem>
                <SystemIdentifier id="hs1"/>
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
                <AutosizingLimits>
                    <MinCapacity units="W">5000</MinCapacity>
                    <MaxCapacity units="kW">20</MaxCapacity>
                </AutosizingLimits>
            </HeatingSystem></HVAC>"#;
        let specs = resolve_systems(systems).expect("an autosized furnace stays pending");
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec");
        assert!(
            spec.typed_config.is_none(),
            "an absent capacity leaves the typed config pending autosizing"
        );
        assert_eq!(
            spec.parameters["autosize_heating_min_w"].as_f64(),
            Some(5_000.0)
        );
        assert_eq!(
            spec.parameters["autosize_heating_max_w"].as_f64(),
            Some(20_000.0)
        );
    }

    fn heat_pump_systems(extra: &str) -> String {
        format!(
            r#"<HVAC><HVACPlant><HeatPump>
                <SystemIdentifier id="hp1"/>
                <HeatPumpType>air-to-air</HeatPumpType>
                <HeatPumpFuel>electricity</HeatPumpFuel>
                <HeatingCapacity>36000</HeatingCapacity>
                <CoolingCapacity>36000</CoolingCapacity>
                {extra}
                <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
                <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
                <BackupType>integrated</BackupType>
                <BackupSystemFuel>electricity</BackupSystemFuel>
                <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
            </HeatPump></HVACPlant></HVAC>"#
        )
    }

    fn heat_pump_heater_config(specs: &[EquipmentSpec]) -> HeatPumpHeaterConfig {
        let spec = specs
            .iter()
            .find(|s| s.name.contains("Heater"))
            .expect("heat-pump heater spec");
        spec.typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("HeatPumpHeaterConfig")
    }

    #[test]
    fn minimum_capacity_units_scale_the_compressor_fraction() {
        // 3 kW of 36000 Btu/h (10550.56 W) is 0.284; read as Btu/h it would
        // be 879 W and clamp to the 0.1 floor, so the units are observable.
        let systems = heat_pump_systems("<MinimumCapacity units=\"kW\">3</MinimumCapacity>");
        let specs = resolve_systems(&systems).expect("valid heat pump resolves");
        let cfg = heat_pump_heater_config(&specs);
        let frac = cfg.common.min_compressor_fraction.expect("min fraction");
        assert!(
            (frac - 3_000.0 / conv::power_btu_h_to_w(36_000.0)).abs() < 1e-9,
            "MinimumCapacity 3 kW must be read as 3000 W, got fraction {frac}"
        );
    }

    #[test]
    fn heating_capacity_17f_units_scale_the_capacity_ratio() {
        let systems =
            heat_pump_systems("<HeatingCapacity17F units=\"W\">5000</HeatingCapacity17F>");
        let specs = resolve_systems(&systems).expect("valid heat pump resolves");
        let cfg = heat_pump_heater_config(&specs);
        let ratio = cfg.capacity_ratio_at_17f.expect("17F ratio");
        assert!(
            (ratio - 5_000.0 / conv::power_btu_h_to_w(36_000.0)).abs() < 1e-9,
            "HeatingCapacity17F 5000 W must be read as 5000 W, got ratio {ratio}"
        );
    }

    #[test]
    fn heating_capacity_17f_without_rated_capacity_fails_closed() {
        let systems = heat_pump_systems("<HeatingCapacity17F>21600</HeatingCapacity17F>")
            .replace("<HeatingCapacity>36000</HeatingCapacity>", "");
        let err = resolve_systems(&systems)
            .expect_err("an H3 anchor without its rated capacity must not be silently dropped");
        assert!(
            err.to_string().contains("HeatingCapacity"),
            "the error must name the missing rated capacity, got: {err}"
        );
    }

    #[test]
    fn out_of_domain_heating_capacity_17f_fails_closed() {
        for capacity in ["0", "60000"] {
            let systems = heat_pump_systems(&format!(
                "<HeatingCapacity17F>{capacity}</HeatingCapacity17F>"
            ));
            let err = resolve_systems(&systems)
                .expect_err("an H3 ratio outside the retention domain must fail closed");
            assert!(
                err.to_string().contains("retention"),
                "HeatingCapacity17F={capacity}: error must name the retention domain, got: {err}"
            );
        }
    }

    #[test]
    fn heating_capacity_retention_extension_reaches_the_typed_config() {
        let systems = heat_pump_systems(
            "<extension><HeatingCapacityRetention>\
             <Fraction>0.425</Fraction><Temperature>5.0</Temperature>\
             </HeatingCapacityRetention></extension>",
        );
        let specs = resolve_systems(&systems).expect("canonical retention resolves");
        let cfg = heat_pump_heater_config(&specs);
        assert_eq!(cfg.heating_capacity_retention_fraction, Some(0.425));
        // The temperature element defaults to Fahrenheit, so 5 F is -15 C.
        assert!(
            (cfg.heating_capacity_retention_temp_c.unwrap() - conv::temperature_f_to_c(5.0)).abs()
                < 1e-9,
            "<Temperature>5.0</Temperature> must read as -15 C"
        );
        assert_eq!(cfg.capacity_ratio_at_17f, None);
    }

    #[test]
    fn heating_capacity_retention_direct_child_alias_reaches_the_typed_config() {
        let systems = heat_pump_systems(
            "<HeatingCapacityRetention><Fraction>0.5</Fraction>\
             <Temperature units=\"C\">-10.0</Temperature></HeatingCapacityRetention>",
        );
        let specs = resolve_systems(&systems).expect("the direct-child alias resolves");
        let cfg = heat_pump_heater_config(&specs);
        assert_eq!(cfg.heating_capacity_retention_fraction, Some(0.5));
        assert_eq!(cfg.heating_capacity_retention_temp_c, Some(-10.0));
    }

    #[test]
    fn duplicate_heating_capacity_retention_fails_closed() {
        // Both the canonical extension location and the direct-child alias.
        let systems = heat_pump_systems(
            "<extension><HeatingCapacityRetention><Fraction>0.425</Fraction>\
             <Temperature>5.0</Temperature></HeatingCapacityRetention></extension>\
             <HeatingCapacityRetention><Fraction>0.5</Fraction>\
             <Temperature>5.0</Temperature></HeatingCapacityRetention>",
        );
        let err = resolve_systems(&systems).expect_err("a duplicate wrapper must fail closed");
        assert!(err.to_string().contains("duplicate"), "got: {err}");
    }

    #[test]
    fn heating_capacity_retention_conflicting_with_17f_fails_closed() {
        let systems = heat_pump_systems(
            "<HeatingCapacity17F>21600</HeatingCapacity17F>\
             <extension><HeatingCapacityRetention><Fraction>0.425</Fraction>\
             <Temperature>5.0</Temperature></HeatingCapacityRetention></extension>",
        );
        let err = resolve_systems(&systems).expect_err("declaring both forms must fail closed");
        assert!(err.to_string().contains("conflicts"), "got: {err}");
    }

    #[test]
    fn partial_heating_capacity_retention_fails_closed() {
        for partial in [
            "<extension><HeatingCapacityRetention><Fraction>0.425</Fraction>\
             </HeatingCapacityRetention></extension>",
            "<extension><HeatingCapacityRetention><Temperature>5.0</Temperature>\
             </HeatingCapacityRetention></extension>",
        ] {
            let systems = heat_pump_systems(partial);
            let err = resolve_systems(&systems).expect_err("a partial wrapper must fail closed");
            assert!(
                err.to_string().contains("Fraction") || err.to_string().contains("Temperature"),
                "got: {err}"
            );
        }
    }

    #[test]
    fn non_finite_heating_capacity_retention_fails_closed() {
        let systems = heat_pump_systems(
            "<extension><HeatingCapacityRetention><Fraction>NaN</Fraction>\
             <Temperature>5.0</Temperature></HeatingCapacityRetention></extension>",
        );
        let err = resolve_systems(&systems).expect_err("a non-finite fraction must fail closed");
        assert!(matches!(err, HpxmlError::Parse(_)), "got: {err}");
    }

    #[test]
    fn out_of_domain_heating_capacity_retention_fails_closed() {
        for (fraction, temperature) in [("0.0", "5.0"), ("1.6", "5.0"), ("0.5", "50.0")] {
            let systems = heat_pump_systems(&format!(
                "<extension><HeatingCapacityRetention><Fraction>{fraction}</Fraction>\
                 <Temperature>{temperature}</Temperature></HeatingCapacityRetention></extension>"
            ));
            let err =
                resolve_systems(&systems).expect_err("an out-of-domain anchor must fail closed");
            assert!(
                matches!(err, HpxmlError::InvalidField { .. }),
                "fraction={fraction} temperature={temperature}: got {err}"
            );
        }

        let systems = heat_pump_systems(
            "<HeatingCapacityRetention><Fraction>1.6</Fraction>\
             <Temperature>5.0</Temperature></HeatingCapacityRetention>",
        );
        let err = resolve_systems(&systems).expect_err("the alias must use the same domain");
        assert!(
            matches!(
                err,
                HpxmlError::InvalidField {
                    path: "HeatPump/HeatingCapacityRetention",
                    ..
                }
            ),
            "the error must name the direct-child path, got: {err}"
        );
    }

    #[test]
    fn ground_and_water_source_heat_pumps_reject_heating_capacity_retention() {
        for heat_pump_type in ["ground-to-air", "water-loop-to-air", "water-to-air"] {
            for (label, element) in [
                (
                    "HeatingCapacityRetention",
                    "<extension><HeatingCapacityRetention><Fraction>0.425</Fraction>\
                     <Temperature>5.0</Temperature></HeatingCapacityRetention></extension>",
                ),
                (
                    "HeatingCapacity17F",
                    "<HeatingCapacity17F>21600</HeatingCapacity17F>",
                ),
            ] {
                let systems = format!(
                    r#"<HVAC><HVACPlant><HeatPump>
                        <SystemIdentifier id="hp1"/>
                        <HeatPumpType>{heat_pump_type}</HeatPumpType>
                        <HeatPumpFuel>electricity</HeatPumpFuel>
                        <HeatingCapacity>36000</HeatingCapacity>
                        {element}
                        <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
                    </HeatPump></HVACPlant></HVAC>"#
                );
                let err = resolve_systems(&systems)
                    .expect_err("a source-loop heat pump must reject outdoor-air retention");
                let message = err.to_string();
                assert!(
                    matches!(&err, HpxmlError::InvalidField { .. })
                        && message.contains("outdoor-air rating"),
                    "{heat_pump_type} ({label}): got: {message}"
                );
            }
        }
    }

    #[test]
    fn resistive_defrost_zone_fraction_reaches_typed_config_and_fails_closed_out_of_bounds() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".into(), json!(10_000.0));
        params.insert("heating_eir".into(), json!(0.3));
        params.insert("defrost_control".into(), json!("OnDemand"));
        params.insert("defrost_strategy".into(), json!("Resistive"));
        params.insert("resistive_defrost_capacity_w".into(), json!(2_000.0));
        params.insert("resistive_defrost_zone_fraction".into(), json!(0.35));

        let duct_params = DuctDseParams::default();
        let ec = try_build_heat_pump_heater_config("ASHP Heater", &params, &duct_params, false)
            .expect("valid resistive_defrost_zone_fraction resolves");
        let cfg = ec
            .require_typed::<HeatPumpHeaterConfig>("ASHP Heater")
            .expect("typed heater config");
        assert_eq!(cfg.defrost.resistive_defrost_capacity_w, 2_000.0);
        assert_eq!(cfg.defrost.resistive_defrost_zone_fraction, 0.35);

        for invalid in [json!(-0.01), json!(1.01), json!("0.5")] {
            let mut bad = params.clone();
            bad.insert("resistive_defrost_zone_fraction".into(), invalid.clone());
            let err = try_build_heat_pump_heater_config("ASHP Heater", &bad, &duct_params, false)
                .expect_err("invalid resistive_defrost_zone_fraction must fail closed");
            assert!(
                matches!(
                    err,
                    HpxmlError::InvalidField {
                        path: "resistive_defrost_zone_fraction",
                        ..
                    }
                ),
                "invalid value {invalid}: expected InvalidField, got {err}"
            );
        }
    }

    #[test]
    fn resstock_heating_capacity_retention_reaches_the_typed_config() {
        let xml = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/resstock/2025.1/bldg0000004/home.xml"),
        )
        .expect("the ResStock fixture reads");
        let building = crate::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
        let specs = crate::hpxml::equipment::resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("the fixture's equipment resolves");
        let cfg = heat_pump_heater_config(&specs);
        assert_eq!(
            cfg.heating_capacity_retention_fraction,
            Some(0.425),
            "the fixture's <Fraction>0.425</Fraction> must reach the typed config"
        );
    }

    #[test]
    fn backup_heating_capacity_units_are_converted_to_watts() {
        let systems =
            heat_pump_systems("<BackupHeatingCapacity units=\"kW\">5</BackupHeatingCapacity>");
        let specs = resolve_systems(&systems).expect("valid heat pump resolves");
        let cfg = heat_pump_heater_config(&specs);
        assert_eq!(
            cfg.common.backup_capacity_w,
            Some(5_000.0),
            "BackupHeatingCapacity 5 kW must be read as 5000 W"
        );
    }

    #[test]
    fn zero_backup_heating_capacity_reaches_the_typed_config() {
        let systems = heat_pump_systems("<BackupHeatingCapacity>0</BackupHeatingCapacity>");
        let specs = resolve_systems(&systems).expect("an explicit zero backup capacity resolves");
        let heater = specs
            .iter()
            .find(|spec| spec.name == "ASHP Heater")
            .expect("ASHP Heater spec");
        assert!(
            !heater.parameters.contains_key("autosize_backup"),
            "an explicit zero must not be treated as an omitted capacity"
        );
        assert_eq!(
            heat_pump_heater_config(&specs).common.backup_capacity_w,
            Some(0.0),
            "the typed heater must retain the declared zero backup capacity"
        );
    }

    #[test]
    fn malformed_backup_heating_capacity_is_an_error_not_autosizing() {
        let systems = heat_pump_systems("<BackupHeatingCapacity>NaN</BackupHeatingCapacity>");
        let err = resolve_systems(&systems)
            .expect_err("a malformed backup capacity must fail, not autosize");
        assert!(matches!(err, HpxmlError::Parse(_)), "got: {err}");
    }

    // ---- Efficiency precedence and unit conversion in resolution ----

    /// Resolve a `<Systems>` fragment and return both the specs and the
    /// warnings the resolver collected.
    fn resolve_systems_with_warnings(
        systems: &str,
    ) -> Result<(Vec<EquipmentSpec>, Vec<Warning>), HpxmlError> {
        resolve_systems_with_defaults_and_warnings(systems, &DefaultsStore::empty())
    }

    fn resolve_systems_with_defaults_and_warnings(
        systems: &str,
        defaults: &DefaultsStore,
    ) -> Result<(Vec<EquipmentSpec>, Vec<Warning>), HpxmlError> {
        let xml = format!(
            r#"<HPXML><Building><BuildingDetails>
                <Systems>{systems}</Systems>
            </BuildingDetails></Building></HPXML>"#
        );
        let root = parse_xml_document(&xml).expect("XML must parse");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("details must exist")
            .clone();
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details;
        let mut specs = Vec::new();
        let mut warnings = Vec::new();
        resolve_hvac(&building, None, defaults, &mut specs, &mut warnings)?;
        Ok((specs, warnings))
    }

    fn cooling_systems(inner: &str) -> String {
        format!(
            r#"<HVAC><CoolingSystem>
                <SystemIdentifier id="cs1"/>
                {inner}
            </CoolingSystem></HVAC>"#
        )
    }

    fn spec_params<'a>(specs: &'a [EquipmentSpec], name: &str) -> &'a Map<String, Value> {
        &specs
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("missing spec {name}"))
            .parameters
    }

    /// The standard `AnnualCoolingEfficiency` must win over a legacy direct
    /// `SEER2` child when the resolver reads the system's rating.
    #[test]
    fn annual_efficiency_takes_precedence_over_legacy_direct_child_in_resolution() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
               <SEER2>22.0</SEER2>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let seer = spec_params(&specs, "Air Conditioner")["efficiency_seer"]
            .as_f64()
            .expect("SEER");
        let expected = 15.0 / 0.95;
        assert!(
            (seer - expected).abs() < 1e-9,
            "the standard SEER2 must win over the legacy direct child: expected {expected}, got {seer}"
        );
    }

    /// `AnnualCoolingEfficiency` is `maxOccurs="unbounded"`; distinct metrics
    /// on one system all reach the parameter channels.
    #[test]
    fn multi_entry_annual_efficiency_keeps_distinct_metrics_in_resolution() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>EER</Units><Value>11.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let params = spec_params(&specs, "Air Conditioner");
        assert_eq!(params["efficiency_eer"].as_f64(), Some(11.0));
        assert_eq!(params["efficiency_seer"].as_f64(), Some(16.0));
    }

    /// A transition-era pair resolves with the newer `SEER2` metric winning.
    #[test]
    fn transition_pair_prefers_seer2_in_resolution() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER2</Units><Value>14.0</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let seer = spec_params(&specs, "Air Conditioner")["efficiency_seer"]
            .as_f64()
            .expect("SEER");
        assert!(
            (seer - 14.0 / 0.95).abs() < 1e-9,
            "SEER2 must take precedence over SEER, got {seer}"
        );
    }

    /// A cooling-only mini-split is ductless, so its `SEER2` is not converted.
    #[test]
    fn cooling_only_mini_split_seer2_uses_ductless_factor() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>mini-split</CoolingSystemType>
               <CoolingCapacity>12000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>SEER2</Units><Value>14.0</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid mini-split resolves");
        let seer = spec_params(&specs, "MSHP Cooler")["efficiency_seer"]
            .as_f64()
            .expect("SEER");
        assert!(
            (seer - 14.0).abs() < 1e-9,
            "a ductless SEER2 must pass through unchanged, got {seer}"
        );
    }

    /// A room AC's `CEER` converts to EER through the 1.01 factor and warns
    /// that standby and off-mode power are folded into the rating.
    #[test]
    fn room_ac_ceer_converts_to_eer_with_warning() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>room air conditioner</CoolingSystemType>
               <CoolingCapacity>12000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>CEER</Units><Value>11.0</Value></AnnualCoolingEfficiency>"#,
        );
        let (specs, warnings) =
            resolve_systems_with_warnings(&systems).expect("valid room AC resolves");
        let eer = spec_params(&specs, "Room AC")["efficiency_eer"]
            .as_f64()
            .expect("EER");
        let expected = 11.0 * 1.01;
        assert!(
            (eer - expected).abs() < 1e-9,
            "CEER 11 must convert to EER {expected}, got {eer}"
        );
        assert_eq!(
            warnings.len(),
            1,
            "the CEER conversion must warn: {warnings:?}"
        );
        assert!(
            warnings[0].message.contains("CEER"),
            "the warning must name CEER: {}",
            warnings[0].message
        );
    }

    /// An explicit `EER` or `EER2` on a room AC takes precedence over
    /// `CEER`, and the conversion warning is not emitted. A room AC is
    /// ductless, so an `EER2` rating equals its `EER` (the ductless 10.0
    /// witness for the RESNET 301-2022 conversion).
    #[test]
    fn room_ac_ceer_prefers_explicit_eer_family() {
        for (units, value, expected_eer) in [("EER", 10.5, 10.5), ("EER2", 10.0, 10.0)] {
            let systems = cooling_systems(&format!(
                r#"<CoolingSystemType>room air conditioner</CoolingSystemType>
                   <CoolingCapacity>12000</CoolingCapacity>
                   <AnnualCoolingEfficiency><Units>{units}</Units><Value>{value}</Value></AnnualCoolingEfficiency>
                   <AnnualCoolingEfficiency><Units>CEER</Units><Value>11.0</Value></AnnualCoolingEfficiency>"#
            ));
            let (specs, warnings) =
                resolve_systems_with_warnings(&systems).expect("valid room AC resolves");
            let eer = spec_params(&specs, "Room AC")["efficiency_eer"]
                .as_f64()
                .expect("EER");
            assert!(
                (eer - expected_eer).abs() < 1e-12,
                "explicit {units} must win over CEER: expected {expected_eer}, got {eer}"
            );
            assert!(
                warnings
                    .iter()
                    .all(|warning| !warning.message.contains("CEER")),
                "explicit {units} must suppress the CEER conversion warning: {warnings:?}"
            );
        }
    }

    /// `CEER` is a room-AC metric and is rejected on central equipment.
    #[test]
    fn ceer_on_central_ac_is_rejected() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>CEER</Units><Value>11.0</Value></AnnualCoolingEfficiency>"#,
        );
        let err = resolve_systems(&systems).expect_err("CEER on a central AC must be rejected");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "got: {err}");
        assert!(
            err.to_string().contains("CSPF"),
            "the supported-rating guidance must include CSPF: {err}"
        );
    }

    /// `kW/ton` converts to EER as `EER = 12 / value`.
    #[test]
    fn cooling_kw_per_ton_converts_to_eer() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>kW/ton</Units><Value>0.8</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let eer = spec_params(&specs, "Air Conditioner")["efficiency_eer"]
            .as_f64()
            .expect("EER");
        assert!(
            (eer - 15.0).abs() < 1e-9,
            "kW/ton 0.8 must convert to EER 15.0, got {eer}"
        );
    }

    /// Zero or negative `kW/ton` fails with `InvalidField` before inverting.
    #[test]
    fn non_positive_kw_per_ton_is_rejected_with_invalid_field() {
        for raw in ["0.0", "-0.5"] {
            let systems = cooling_systems(&format!(
                r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
                   <CoolingCapacity>36000</CoolingCapacity>
                   <AnnualCoolingEfficiency><Units>kW/ton</Units><Value>{raw}</Value></AnnualCoolingEfficiency>"#
            ));
            let err = resolve_systems(&systems)
                .expect_err("non-positive kW/ton must fail resolution with InvalidField");
            assert!(
                matches!(err, HpxmlError::InvalidField { .. }),
                "kW/ton {raw} must return InvalidField, got: {err}"
            );
        }
    }

    /// An explicit `EER` wins over `kW/ton` regardless of document order.
    #[test]
    fn explicit_eer_wins_over_kw_per_ton_regardless_of_order() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>kW/ton</Units><Value>0.8</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>EER</Units><Value>11.0</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let eer = spec_params(&specs, "Air Conditioner")["efficiency_eer"]
            .as_f64()
            .expect("EER");
        assert_eq!(eer, 11.0, "explicit EER must win over kW/ton, got {eer}");
    }

    /// A cooling `COP` converts to EER as `EER = COP * BTU_PER_HR_PER_W`.
    #[test]
    fn cooling_cop_converts_to_eer() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>COP</Units><Value>3.5</Value></AnnualCoolingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid cooling system resolves");
        let eer = spec_params(&specs, "Air Conditioner")["efficiency_eer"]
            .as_f64()
            .expect("EER");
        let expected = 3.5 * BTU_PER_HR_PER_W;
        assert!(
            (eer - expected).abs() < 1e-9,
            "cooling COP 3.5 must convert to EER {expected}, got {eer}"
        );
    }

    /// A heat pump rated by cooling COP must carry the converted efficiency
    /// into the typed cooler's EIR, not just an unused resolver parameter.
    #[test]
    fn heat_pump_cooling_cop_reaches_typed_cooling_eir() {
        let systems = r#"<HVAC><HVACPlant><HeatPump>
                <SystemIdentifier id="hp-cop"/>
                <HeatPumpType>air-to-air</HeatPumpType>
                <HeatPumpFuel>electricity</HeatPumpFuel>
                <HeatingCapacity>36000</HeatingCapacity>
                <CoolingCapacity>36000</CoolingCapacity>
                <CompressorType>single stage</CompressorType>
                <AnnualHeatingEfficiency><Units>HSPF</Units><Value>8.5</Value></AnnualHeatingEfficiency>
                <AnnualCoolingEfficiency><Units>COP</Units><Value>3.5</Value></AnnualCoolingEfficiency>
                <BackupType>integrated</BackupType>
                <BackupSystemFuel>electricity</BackupSystemFuel>
                <BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>
                <BackupHeatingCapacity>10000</BackupHeatingCapacity>
            </HeatPump></HVACPlant></HVAC>"#;
        let specs = resolve_systems(systems).expect("a COP-rated heat pump resolves");
        let cooler = specs
            .iter()
            .find(|spec| spec.name == "ASHP Cooler")
            .expect("ASHP Cooler spec");
        let config: HeatPumpCoolerConfig = cooler
            .typed_config
            .as_ref()
            .expect("typed cooler config")
            .typed()
            .expect("HeatPumpCoolerConfig");
        let cooling_eir = config
            .common
            .cooling_eir
            .expect("the cooling COP must supply the typed cooler's EIR");
        assert!(
            (cooling_eir - 1.0 / 3.5).abs() < 1e-12,
            "cooling COP 3.5 must produce EIR 1/3.5, got {cooling_eir}"
        );
    }

    /// A single-speed air-source heat pump converts its seasonal `HSPF` to the
    /// AHRI 210/240 47 F gross rated `EIR` on both the heater and the paired
    /// cooler typed config, rather than the seasonal `3.412 / HSPF`
    /// reciprocal.
    #[test]
    fn single_speed_ashp_hspf_resolves_the_47f_rated_eir_on_both_sides() {
        let expected = ashp_single_speed_hspf_to_eir_47(8.5).expect("8.5 HSPF converts");
        assert!(
            (expected - BTU_PER_HR_PER_W / 8.5).abs() > 0.05,
            "the 47 F EIR {expected} must differ from the seasonal 3.412/HSPF reciprocal"
        );
        for name in ["ASHP Heater", "MSHP Heater"] {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(12_000.0));
            params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
            params.insert("efficiency_hspf".to_string(), json!(8.5));
            params.insert("number_of_speeds".to_string(), json!(1));
            params.insert("backup_capacity_w".to_string(), json!(5_000.0));
            let duct_params = DuctDseParams::default();
            let is_mini_split = name.starts_with("MSHP");

            let heater =
                try_build_heat_pump_heater_config(name, &params, &duct_params, is_mini_split)
                    .expect("the single-speed heater builds");
            let heater: HeatPumpHeaterConfig = heater.typed().expect("typed heater");
            assert_eq!(
                heater.common.heating_eir,
                Some(expected),
                "{name} heater must carry the 47 F rated EIR"
            );

            let cooler_name = name.replace("Heater", "Cooler");
            let cooler = try_build_heat_pump_cooler_config(
                &cooler_name,
                &params,
                &duct_params,
                is_mini_split,
            )
            .expect("the paired cooler builds");
            let cooler: HeatPumpCoolerConfig = cooler.typed().expect("typed cooler");
            assert_eq!(
                cooler.common.heating_eir,
                Some(expected),
                "{name} cooler must carry the same 47 F heating EIR"
            );
        }
    }

    /// An explicit measured scalar EIR remains authoritative over a seasonal
    /// rating on both sides of the heat-pump pair.
    #[test]
    fn explicit_heating_eir_wins_over_hspf_on_both_sides() {
        let params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(12_000.0)),
            ("cooling_capacity_w".to_string(), json!(12_000.0)),
            ("backup_capacity_w".to_string(), json!(5_000.0)),
            ("efficiency_hspf".to_string(), json!(8.5)),
            ("heating_eir".to_string(), json!(0.3)),
        ]);
        let duct_params = DuctDseParams::default();

        let heater = try_build_heat_pump_heater_config("ASHP Heater", &params, &duct_params, false)
            .expect("the heater builds");
        let heater: HeatPumpHeaterConfig = heater.typed().expect("typed heater");
        assert_eq!(heater.common.heating_eir, Some(0.3));

        let cooler = try_build_heat_pump_cooler_config("ASHP Cooler", &params, &duct_params, false)
            .expect("the cooler builds");
        let cooler: HeatPumpCoolerConfig = cooler.typed().expect("typed cooler");
        assert_eq!(cooler.common.heating_eir, Some(0.3));
    }

    /// A single-speed air-source heat pump resolves its 47 F rated EIR with no
    /// multi-speed stage lookup, so no `RatingMatch::Extrapolated` warning is
    /// emitted.
    #[test]
    fn single_speed_ashp_hspf_resolution_emits_no_warnings() {
        let systems = heat_pump_systems("<CompressorType>single stage</CompressorType>");
        let (specs, warnings) =
            resolve_systems_with_warnings(&systems).expect("the single-speed ASHP resolves");
        assert!(
            warnings.is_empty(),
            "single-speed HSPF must not trigger a multi-speed lookup: {warnings:?}"
        );
        let expected = ashp_single_speed_hspf_to_eir_47(8.5).expect("8.5 HSPF converts");
        assert_eq!(
            heat_pump_heater_config(&specs).common.heating_eir,
            Some(expected)
        );
    }

    /// The post-autosize rebuild reproduces the direct single-speed resolve
    /// on both paired configs when no multi-speed defaults are available.
    #[test]
    fn single_speed_ashp_hspf_survives_autosize_rebuild_on_both_sides() {
        let systems = heat_pump_systems("<CompressorType>single stage</CompressorType>");
        let (direct_specs, direct_warnings) =
            resolve_systems_with_warnings(&systems).expect("the sized ASHP resolves");
        assert!(direct_warnings.is_empty(), "{direct_warnings:?}");
        let rated_capacity_w = spec_params(&direct_specs, "ASHP Heater")["heating_capacity_w"]
            .as_f64()
            .expect("the rated heating capacity");

        let autosized_systems = systems.replace("<HeatingCapacity>36000</HeatingCapacity>", "");
        let (autosized_specs, autosized_warnings) =
            resolve_systems_with_warnings(&autosized_systems).expect("the autosized ASHP resolves");
        assert!(autosized_warnings.is_empty(), "{autosized_warnings:?}");
        assert!(
            spec_params(&autosized_specs, "ASHP Heater").contains_key("autosize_heating"),
            "the omitted capacity must defer heating sizing"
        );

        for name in ["ASHP Heater", "ASHP Cooler"] {
            let direct_config = direct_specs
                .iter()
                .find(|spec| spec.name == name)
                .and_then(|spec| spec.typed_config.as_ref())
                .unwrap_or_else(|| panic!("the direct {name} carries a typed config"));
            let mut rebuilt_params = spec_params(&autosized_specs, name).clone();
            rebuilt_params.insert("heating_capacity_w".to_string(), json!(rated_capacity_w));
            let rebuilt =
                rebuild_hvac_typed_config(name, &rebuilt_params, &DuctDseParams::default())
                    .unwrap_or_else(|err| panic!("the autosized {name} rebuilds: {err}"));

            assert_eq!(
                typed_data(&rebuilt),
                typed_data(direct_config),
                "the {name} autosize rebuild must match the direct resolve bit-for-bit"
            );
        }
    }

    /// An `HSPF2` rating canonicalizes to `HSPF` through the RESNET transition
    /// factor before the 47 F regression, so a ducted `HSPF2 = 7.5` unit
    /// carries the `HSPF = 8.8235` rated EIR.
    #[test]
    fn hspf2_canonicalizes_before_the_47f_rated_eir() {
        let systems = heat_pump_systems(
            "<CompressorType>single stage</CompressorType>\
             <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>7.5</Value></AnnualHeatingEfficiency>",
        );
        let specs = resolve_systems(&systems).expect("the HSPF2 heat pump resolves");
        let hspf = spec_params(&specs, "ASHP Heater")["efficiency_hspf"]
            .as_f64()
            .expect("canonical HSPF");
        assert!(
            (hspf - 7.5 / 0.85).abs() < 1e-9,
            "HSPF2 7.5 must canonicalize to HSPF 8.8235, got {hspf}"
        );
        let expected = ashp_single_speed_hspf_to_eir_47(7.5 / 0.85).expect("8.8235 HSPF converts");
        assert_eq!(
            heat_pump_heater_config(&specs).common.heating_eir,
            Some(expected),
            "the canonical HSPF must feed the 47 F regression"
        );
    }

    /// A ductless `HSPF2` rating canonicalizes with the 0.90 factor before
    /// the same single-speed 47 F regression on both paired configs.
    #[test]
    fn single_speed_ductless_hspf2_canonicalizes_before_the_47f_rated_eir() {
        let systems = heat_pump_of_type(
            "mini-split",
            "<CompressorType>single stage</CompressorType>",
        )
        .replace("HSPF</Units><Value>8.5", "HSPF2</Units><Value>9.0");
        let specs = resolve_systems(&systems).expect("the ductless HSPF2 heat pump resolves");
        let expected = ashp_single_speed_hspf_to_eir_47(9.0 / 0.90).expect("HSPF 10 converts");

        assert_eq!(
            heat_pump_heater_config(&specs).common.heating_eir,
            Some(expected)
        );
        assert_eq!(
            heat_pump_cooler_config(&specs, "MSHP Cooler")
                .common
                .heating_eir,
            Some(expected)
        );
    }

    /// A ground/water-source heat pump keeps the legacy seasonal
    /// `BTU_PER_HR_PER_W / HSPF` heating EIR rather than the air-source 47 F
    /// regression.
    #[test]
    fn ground_and_water_source_hspf_keeps_the_seasonal_reciprocal() {
        for name in ["GSHP Heater", "WSHP Heater"] {
            let params = Map::from_iter([
                ("heating_capacity_w".to_string(), json!(12_000.0)),
                ("efficiency_hspf".to_string(), json!(8.5)),
                ("backup_capacity_w".to_string(), json!(5_000.0)),
            ]);
            let duct_params = DuctDseParams::default();
            let heater = try_build_heat_pump_heater_config(name, &params, &duct_params, false)
                .unwrap_or_else(|err| panic!("{name} builds: {err}"));
            let heater: HeatPumpHeaterConfig = heater.typed().expect("typed heater");
            assert_eq!(
                heater.common.heating_eir,
                Some(BTU_PER_HR_PER_W / 8.5),
                "{name} must keep the seasonal HSPF reciprocal"
            );

            let cooler_name = name.replace("Heater", "Cooler");
            let cooler =
                try_build_heat_pump_cooler_config(&cooler_name, &params, &duct_params, false)
                    .unwrap_or_else(|err| panic!("{cooler_name} builds: {err}"));
            let cooler: HeatPumpCoolerConfig = cooler.typed().expect("typed cooler");
            assert_eq!(
                cooler.common.heating_eir,
                Some(BTU_PER_HR_PER_W / 8.5),
                "{cooler_name} must keep the seasonal HSPF reciprocal"
            );
        }
    }

    /// A multi-speed air-source heater keeps its rating-derived stage EIRs;
    /// the single-speed regression does not replace them.
    #[test]
    fn multi_speed_ashp_hspf_keeps_the_stage_eirs() {
        let systems = heat_pump_systems("<CompressorType>two stage</CompressorType>")
            .replace("HSPF</Units><Value>8.5", "HSPF</Units><Value>9.0");
        let (specs, warnings) =
            resolve_systems_with_defaults_and_warnings(&systems, &repo_defaults())
                .expect("the two-speed ASHP resolves");
        assert!(warnings.is_empty(), "{warnings:?}");
        let expected = Some(vec![1.0 / 4.31947, 1.0 / 3.81925]);

        assert_eq!(
            heat_pump_heater_config(&specs).common.stage_heating_eirs,
            expected
        );
    }

    /// A zero or negative `HSPF` reaching the shared heating-EIR resolver
    /// fails closed with `HpxmlError::InvalidField` rather than silently
    /// dropping the rated EIR.
    #[test]
    fn invalid_hspf_fails_closed_in_the_heating_eir_resolver() {
        for hspf in [0.0, -5.0] {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(12_000.0));
            params.insert("efficiency_hspf".to_string(), json!(hspf));
            let err = try_build_heat_pump_heater_config(
                "ASHP Heater",
                &params,
                &DuctDseParams::default(),
                false,
            )
            .expect_err("an invalid HSPF must fail closed");
            assert!(
                matches!(err, HpxmlError::InvalidField { .. }),
                "HSPF {hspf} must be an InvalidField, got {err:?}"
            );
        }
    }

    /// A non-finite or `<= 0.0` `HSPF`/`HSPF2` rating fails closed at the
    /// efficiency-insertion boundary instead of silently dropping the rated
    /// point.
    #[test]
    fn invalid_hspf_and_hspf2_ratings_fail_closed_at_the_reader_boundary() {
        for (metric, label) in [
            (HvacRatingKind::Hspf, "HSPF"),
            (HvacRatingKind::Hspf2, "HSPF2"),
        ] {
            for value in [0.0, -5.0, f64::NAN, f64::INFINITY] {
                let system = HvacSystem {
                    id: Some("hp1".to_string()),
                    kind: HvacSystemKind::HeatPump,
                    heating_capacity_w: Some(12_000.0),
                    cooling_capacity_w: Some(12_000.0),
                    backup_heating_capacity_w: None,
                    fraction_heat_load_served: None,
                    fraction_cool_load_served: None,
                    efficiencies: vec![HvacEfficiency {
                        channel: EfficiencyChannel::Heating,
                        metric,
                        value,
                        is_legacy_direct: false,
                    }],
                };
                let mut params = Map::new();
                let err = insert_efficiency_params(
                    &mut params,
                    &system,
                    EfficiencyChannel::Heating,
                    false,
                    "ASHP Heater",
                    &mut Vec::new(),
                )
                .expect_err("an invalid seasonal rating must fail closed");
                assert!(
                    matches!(err, HpxmlError::InvalidField { .. }),
                    "{label} {value} must be an InvalidField, got {err:?}"
                );
                assert!(
                    err.to_string().contains(label),
                    "the error must name {label}, got {err}"
                );
            }
        }
    }

    /// An HPXML `HSPF`/`HSPF2` rating that is zero or negative fails the whole
    /// resolution with `HpxmlError::InvalidField`.
    #[test]
    fn invalid_hpxml_hspf_ratings_fail_resolution() {
        for (units, value) in [("HSPF", "0.0"), ("HSPF", "-5.0"), ("HSPF2", "0.0")] {
            let systems = heat_pump_systems("").replace(
                "HSPF</Units><Value>8.5",
                &format!("{units}</Units><Value>{value}"),
            );
            let err = resolve_systems(&systems).expect_err("an invalid HSPF must fail");
            assert!(
                matches!(err, HpxmlError::InvalidField { .. }),
                "{units}={value} must be an InvalidField, got {err:?}"
            );
        }
    }

    /// A duplicate identical metric on the same axis is rejected with
    /// `HpxmlError::InvalidField` before any equipment is built.
    #[test]
    fn duplicate_annual_efficiency_metric_fails_resolution() {
        let systems = cooling_systems(
            r#"<CoolingSystemType>central air conditioner</CoolingSystemType>
               <CoolingCapacity>36000</CoolingCapacity>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
               <AnnualCoolingEfficiency><Units>SEER</Units><Value>17.0</Value></AnnualCoolingEfficiency>"#,
        );
        let err = resolve_systems(&systems).expect_err("a duplicate metric must fail");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "got: {err}");
    }

    /// A channel-mismatched unit (a cooling metric on `AnnualHeatingEfficiency`)
    /// is rejected with `HpxmlError::InvalidField`.
    #[test]
    fn channel_mismatched_annual_efficiency_fails_resolution() {
        let systems = r#"<HVAC><HeatingSystem>
            <SystemIdentifier id="hs1"/>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingCapacity>36000</HeatingCapacity>
            <AnnualHeatingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualHeatingEfficiency>
        </HeatingSystem></HVAC>"#;
        let err = resolve_systems(systems).expect_err("a channel-mismatched unit must fail");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "got: {err}");
    }

    /// A mini-split heat pump is ductless on both axes, so its `SEER2` passes
    /// through unchanged while its `HSPF2` uses the milder ductless factor.
    #[test]
    fn mini_split_heat_pump_uses_ductless_transition_factors() {
        let systems = r#"<HVAC><HVACPlant><HeatPump>
                <SystemIdentifier id="hp1"/>
                <HeatPumpType>mini-split</HeatPumpType>
                <HeatPumpFuel>electricity</HeatPumpFuel>
                <HeatingCapacity>12000</HeatingCapacity>
                <CoolingCapacity>12000</CoolingCapacity>
                <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>9.0</Value></AnnualHeatingEfficiency>
                <AnnualCoolingEfficiency><Units>SEER2</Units><Value>20.0</Value></AnnualCoolingEfficiency>
            </HeatPump></HVACPlant></HVAC>"#;
        let specs = resolve_systems(systems).expect("valid mini-split heat pump resolves");
        let params = spec_params(&specs, "MSHP Heater");
        let hspf = params["efficiency_hspf"].as_f64().expect("HSPF");
        assert!(
            (hspf - 9.0 / 0.90).abs() < 1e-9,
            "a ductless HSPF2 must use the 1/0.90 factor, got {hspf}"
        );
        assert_eq!(
            params["efficiency_seer"].as_f64(),
            Some(20.0),
            "a ductless SEER2 must pass through unchanged"
        );
    }

    /// A transition-era heat-pump pair resolves with the newer `HSPF2` winning.
    #[test]
    fn heat_pump_transition_pair_prefers_hspf2() {
        let systems = heat_pump_systems(
            r#"<AnnualHeatingEfficiency><Units>HSPF2</Units><Value>8.0</Value></AnnualHeatingEfficiency>"#,
        );
        let specs = resolve_systems(&systems).expect("valid heat pump resolves");
        let hspf = spec_params(&specs, "ASHP Heater")["efficiency_hspf"]
            .as_f64()
            .expect("HSPF");
        assert!(
            (hspf - 8.0 / 0.85).abs() < 1e-9,
            "HSPF2 must take precedence over HSPF, got {hspf}"
        );
    }

    /// A standard low-HSPF rating must drive heating startup degradation;
    /// the former generic-only channel silently selected the 8.0 fallback.
    #[test]
    fn standard_low_hspf_drives_heat_pump_startup_degradation() {
        let systems = heat_pump_systems("<CompressorType>single stage</CompressorType>")
            .replace("HSPF</Units><Value>8.5", "HSPF</Units><Value>6.5");
        let specs = resolve_systems(&systems).expect("valid heat pump resolves");
        assert_eq!(
            spec_params(&specs, "ASHP Heater")["startup_cd"].as_f64(),
            Some(0.20),
            "HSPF 6.5 must select the low-efficiency single-speed coefficient"
        );
    }

    /// A zero backup efficiency is rejected as an invalid field instead of
    /// being masked by a `max(0.01)` floor.
    #[test]
    fn backup_efficiency_zero_is_rejected() {
        let err = resolve_backup_eir_result("Percent", 0.0)
            .expect_err("a zero backup efficiency must fail");
        assert!(matches!(err, HpxmlError::InvalidField { .. }), "got: {err}");
    }

    /// A `Percent` backup rating in percent-out-of-100 form normalizes before
    /// inversion: 95 -> 0.95 -> EIR = 1 / 0.95.
    #[test]
    fn backup_efficiency_percent_95_normalizes() {
        let backup_eir = resolve_backup_eir("Percent", 95.0).expect("backup_eir");
        let expected = 1.0 / 0.95;
        assert!(
            (backup_eir - expected).abs() < 1e-9,
            "Percent 95 must normalize to 0.95 before inversion: expected {expected}, got {backup_eir}"
        );
    }

    /// Every combustion fuel reaches the spec, the parameter bag, and the
    /// typed config on the real HPXML resolution path for both furnace and
    /// boiler classes.
    #[test]
    fn combustion_heating_systems_resolve_their_fuel() {
        for (fuel_label, expected) in [
            ("natural gas", FuelType::Gas),
            ("propane", FuelType::Propane),
            ("fuel oil", FuelType::Oil),
            ("wood", FuelType::Wood),
            ("coal", FuelType::Coal),
            ("wood pellets", FuelType::WoodPellet),
        ] {
            let expected_variant = serde_json::to_value(expected).expect("fuel serializes");
            for (expected_name, system_type) in
                [("Gas Furnace", "Furnace"), ("Gas Boiler", "Boiler")]
            {
                let systems = heating_system_systems(
                    system_type,
                    fuel_label,
                    "<AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.85</Value></AnnualHeatingEfficiency>",
                    "",
                );
                let specs = resolve_systems(&systems)
                    .unwrap_or_else(|err| panic!("{expected_name} {fuel_label}: {err}"));
                assert_eq!(specs.len(), 1, "{expected_name} {fuel_label}: one spec");
                let spec = &specs[0];
                assert_eq!(spec.name, expected_name);
                assert_eq!(
                    spec.fuel_type, expected,
                    "{expected_name} {fuel_label}: spec fuel"
                );
                assert_eq!(
                    spec.parameters.get("fuel_type").and_then(Value::as_str),
                    Some(fuel_label),
                    "{expected_name} {fuel_label}: parameter bag fuel"
                );
                let typed = spec.typed_config.as_ref().expect("typed config");
                let hares_equipment::ConfigPayload::Typed { data, .. } = &typed.payload else {
                    panic!("{expected_name} {fuel_label} must carry a typed payload");
                };
                assert_eq!(
                    data.get("fuel_type"),
                    Some(&expected_variant),
                    "{expected_name} {fuel_label}: typed payload fuel"
                );
            }
        }
    }

    /// The gas furnace and boiler builders reject the electric and no-fuel
    /// variants fail-closed, naming the rejected fuel.
    #[test]
    fn gas_builders_reject_electric_and_no_fuel() {
        for (fuel, rejected) in [("electricity", "Electric"), ("none", "None")] {
            let mut params = Map::new();
            params.insert("heating_capacity_w".to_string(), json!(10_000.0));
            params.insert("efficiency_afue".to_string(), json!(0.80));
            params.insert("fuel_type".to_string(), json!(fuel));

            let err =
                try_build_gas_furnace_config("Gas Furnace", &params, &DuctDseParams::default())
                    .expect_err("the furnace builder rejects a non-combustion fuel");
            assert!(err.to_string().contains("Gas Furnace"), "{fuel}: {err}");
            assert!(err.to_string().contains("fuel_type"), "{fuel}: {err}");
            assert!(err.to_string().contains(rejected), "{fuel}: {err}");

            let err = try_build_gas_boiler_config("Gas Boiler", &params)
                .expect_err("the boiler builder rejects a non-combustion fuel");
            assert!(err.to_string().contains("Gas Boiler"), "{fuel}: {err}");
            assert!(err.to_string().contains("fuel_type"), "{fuel}: {err}");
            assert!(err.to_string().contains(rejected), "{fuel}: {err}");
        }
    }

    // -----------------------------------------------------------------------
    // HPXML source-sequence ranks and aggregate load fractions
    // -----------------------------------------------------------------------

    /// A gas furnace element with an optional shared `HVACDistribution`.
    fn gas_furnace_system_xml(id: &str, distribution: Option<&str>, fraction: &str) -> String {
        let distribution = distribution
            .map(|distribution| format!("<DistributionSystem idref=\"{distribution}\"/>"))
            .unwrap_or_default();
        format!(
            r#"<HeatingSystem>
                <SystemIdentifier id="{id}"/>
                {distribution}
                <HeatingSystemType><Furnace/></HeatingSystemType>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingCapacity>40000</HeatingCapacity>
                <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
                <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
            </HeatingSystem>"#
        )
    }

    /// A ducted electric-resistance heating element with an optional shared
    /// `HVACDistribution`.
    fn electric_resistance_system_xml(
        id: &str,
        distribution: Option<&str>,
        fraction: &str,
    ) -> String {
        let distribution = distribution
            .map(|distribution| format!("<DistributionSystem idref=\"{distribution}\"/>"))
            .unwrap_or_default();
        format!(
            r#"<HeatingSystem>
                <SystemIdentifier id="{id}"/>
                {distribution}
                <HeatingSystemType><ElectricResistance/></HeatingSystemType>
                <HeatingSystemFuel>electricity</HeatingSystemFuel>
                <HeatingCapacity>40000</HeatingCapacity>
                <AnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></AnnualHeatingEfficiency>
                <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
            </HeatingSystem>"#
        )
    }

    /// A central air conditioner element with an optional shared
    /// `HVACDistribution`.
    fn central_ac_system_xml(id: &str, distribution: Option<&str>, fraction: &str) -> String {
        let distribution = distribution
            .map(|distribution| format!("<DistributionSystem idref=\"{distribution}\"/>"))
            .unwrap_or_default();
        format!(
            r#"<CoolingSystem>
                <SystemIdentifier id="{id}"/>
                {distribution}
                <CoolingSystemType>central air conditioner</CoolingSystemType>
                <CoolingSystemFuel>electricity</CoolingSystemFuel>
                <CoolingCapacity>36000</CoolingCapacity>
                <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
                <FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>
            </CoolingSystem>"#
        )
    }

    /// A room air conditioner element.
    fn room_ac_system_xml(id: &str, fraction: &str) -> String {
        format!(
            r#"<CoolingSystem>
                <SystemIdentifier id="{id}"/>
                <CoolingSystemType>room air conditioner</CoolingSystemType>
                <CoolingSystemFuel>electricity</CoolingSystemFuel>
                <CoolingCapacity>12000</CoolingCapacity>
                <AnnualCoolingEfficiency><Units>CSPF</Units><Value>5.5</Value></AnnualCoolingEfficiency>
                <FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>
            </CoolingSystem>"#
        )
    }

    /// An air-to-air heat pump with an optional separate backup reference and
    /// an equal served fraction on both axes.
    fn air_to_air_heat_pump_xml(id: &str, backup_idref: Option<&str>, fraction: &str) -> String {
        let backup = backup_idref.map_or_else(
            || {
                r#"<BackupType>integrated</BackupType>
                <BackupHeatingCapacity>3412</BackupHeatingCapacity>
                <BackupSystemFuel>electricity</BackupSystemFuel>
                <BackupAnnualHeatingEfficiency><Units>AFUE</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>"#
                    .to_string()
            },
            |backup| {
                format!(
                    r#"<BackupType>separate</BackupType>
                <BackupSystem idref="{backup}"/>"#
                )
            },
        );
        format!(
            r#"<HeatPump>
                <SystemIdentifier id="{id}"/>
                <HeatPumpType>air-to-air</HeatPumpType>
                <HeatPumpFuel>electricity</HeatPumpFuel>
                <HeatingCapacity>18000</HeatingCapacity>
                <CoolingCapacity>18000</CoolingCapacity>
                {backup}
                <FractionHeatLoadServed>{fraction}</FractionHeatLoadServed>
                <FractionCoolLoadServed>{fraction}</FractionCoolLoadServed>
                <AnnualCoolingEfficiency><Units>SEER2</Units><Value>15.0</Value></AnnualCoolingEfficiency>
                <AnnualHeatingEfficiency><Units>HSPF2</Units><Value>8.5</Value></AnnualHeatingEfficiency>
            </HeatPump>"#
        )
    }

    fn is_cooling_spec(spec: &EquipmentSpec) -> bool {
        spec.name.ends_with(" Cooler")
            || matches!(spec.name.as_str(), "Air Conditioner" | "Room AC")
    }

    fn axis_rank(specs: &[EquipmentSpec], id: &str, cooling: bool) -> u32 {
        specs
            .iter()
            .find(|spec| spec.system_id.as_deref() == Some(id) && is_cooling_spec(spec) == cooling)
            .and_then(|spec| spec.hvac_sequence_rank)
            .unwrap_or_else(|| panic!("missing rank for {id} (cooling={cooling})"))
    }

    /// Resolve the HVAC systems of a checked-in OpenStudio-HPXML sample.
    fn resolve_ochre_fixture(file: &str) -> Vec<EquipmentSpec> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/hpxml/ochre_samples")
            .join(file);
        let xml = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("fixture {file} reads: {err}"));
        let root = parse_xml_document(&xml).expect("fixture XML parses");
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .expect("fixture carries BuildingDetails")
            .clone();
        let mut building = empty_building(vec![conditioned_zone()]);
        building.details_xml = details;
        let mut specs = Vec::new();
        resolve_hvac(
            &building,
            None,
            &repo_defaults(),
            &mut specs,
            &mut Vec::new(),
        )
        .expect("fixture HVAC resolves");
        specs
    }

    #[test]
    fn furnace_and_central_ac_specs_carry_their_distribution_system_idref() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems>
                    <PrimaryHeatingSystem idref="hs1"/>
                    <PrimaryCoolingSystem idref="cs1"/>
                </PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", Some("HVACDistribution1"), "1.0"),
            central_ac_system_xml("cs1", Some("HVACDistribution1"), "1.0"),
        );
        let specs = resolve_systems(&systems).expect("a paired furnace and AC resolve");
        let furnace = specs
            .iter()
            .find(|spec| spec.name == "Gas Furnace")
            .expect("the furnace spec");
        assert_eq!(
            furnace.distribution_system_idref.as_deref(),
            Some("HVACDistribution1"),
            "the furnace must carry the DistributionSystem idref it references"
        );
        let ac = specs
            .iter()
            .find(|spec| spec.name == "Air Conditioner")
            .expect("the central AC spec");
        assert_eq!(
            ac.distribution_system_idref.as_deref(),
            Some("HVACDistribution1"),
            "the central AC must carry the same DistributionSystem idref"
        );

        let unpaired = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems>
                    <PrimaryHeatingSystem idref="hs1"/>
                    <PrimaryCoolingSystem idref="cs1"/>
                </PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "1.0"),
            central_ac_system_xml("cs1", None, "1.0"),
        );
        let specs = resolve_systems(&unpaired).expect("an unpaired furnace and AC resolve");
        for spec in &specs {
            assert_eq!(
                spec.distribution_system_idref, None,
                "a system without a DistributionSystem reference must carry None"
            );
        }
    }

    /// A ducted electric-resistance furnace pairs with central AC on its
    /// shared distribution before unpaired heating systems, just like a gas
    /// furnace, regardless of heating declaration order.
    #[test]
    fn ducted_electric_resistance_pairs_with_shared_distribution_cooling() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems>
                    <PrimaryHeatingSystem idref="hs_other"/>
                    <PrimaryCoolingSystem idref="cs1"/>
                </PrimarySystems>
                {}{}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs_other", None, "0.6"),
            electric_resistance_system_xml("hs_electric", Some("HVACDistribution1"), "0.4"),
            central_ac_system_xml("cs1", Some("HVACDistribution1"), "1.0"),
        );
        let specs = resolve_systems(&systems).expect("the mixed electric furnace plant resolves");
        assert_eq!(axis_rank(&specs, "hs_electric", false), 0);
        assert_eq!(axis_rank(&specs, "hs_other", false), 1);
        assert_eq!(axis_rank(&specs, "cs1", true), 0);
    }

    /// A standalone Central AC or Room AC named `<PrimaryCoolingSystem>` must
    /// resolve and carry the cooling role, in either declaration order. The
    /// primary check used to start at the heat-pump boundary, so it never saw
    /// a standalone cooling system and failed the home closed.
    #[test]
    fn standalone_cooling_system_can_be_the_primary_cooling_system() {
        for (first, second) in [
            (
                central_ac_system_xml("cs1", None, "0.6"),
                room_ac_system_xml("cs2", "0.4"),
            ),
            (
                room_ac_system_xml("cs1", "0.6"),
                central_ac_system_xml("cs2", None, "0.4"),
            ),
        ] {
            let systems = format!(
                r#"<HVAC><HVACPlant>
                    <PrimarySystems><PrimaryCoolingSystem idref="cs1"/></PrimarySystems>
                    {first}{second}
                </HVACPlant></HVAC>"#
            );
            let specs = resolve_systems(&systems).expect("a standalone cooling primary resolves");
            let primary = specs
                .iter()
                .find(|spec| spec.system_id.as_deref() == Some("cs1"))
                .expect("the primary cooling spec");
            assert_eq!(
                primary.primary_role.as_deref(),
                Some("cooling"),
                "the standalone system named primary must carry the cooling role"
            );
            let secondary = specs
                .iter()
                .find(|spec| spec.system_id.as_deref() == Some("cs2"))
                .expect("the secondary cooling spec");
            assert_eq!(
                secondary.primary_role, None,
                "the non-designated system must not carry a primary role"
            );
        }
    }

    /// A multi-cooling home still fails closed when its primary cooling
    /// designation is absent, names no parsed system, or is ambiguous.
    #[test]
    fn multi_cooling_primary_designation_fails_closed_when_invalid_or_ambiguous() {
        let cases = [
            (
                "a dangling primary idref must fail",
                format!(
                    r#"<HVAC><HVACPlant>
                        <PrimarySystems><PrimaryCoolingSystem idref="missing"/></PrimarySystems>
                        {}{}
                    </HVACPlant></HVAC>"#,
                    central_ac_system_xml("cs1", None, "0.5"),
                    room_ac_system_xml("cs2", "0.5"),
                ),
            ),
            (
                "a missing designation must fail",
                format!(
                    "<HVAC><HVACPlant>{}{}</HVACPlant></HVAC>",
                    central_ac_system_xml("cs1", None, "0.5"),
                    room_ac_system_xml("cs2", "0.5"),
                ),
            ),
            (
                "a primary idref matching two cooling systems must fail",
                format!(
                    r#"<HVAC><HVACPlant>
                        <PrimarySystems><PrimaryCoolingSystem idref="shared"/></PrimarySystems>
                        {}{}
                    </HVACPlant></HVAC>"#,
                    central_ac_system_xml("shared", None, "0.5"),
                    room_ac_system_xml("shared", "0.5"),
                ),
            ),
            (
                "a primary idref shared by standalone and heat-pump cooling must fail",
                format!(
                    r#"<HVAC><HVACPlant>
                        <PrimarySystems><PrimaryCoolingSystem idref="shared"/></PrimarySystems>
                        {}{}
                    </HVACPlant></HVAC>"#,
                    central_ac_system_xml("shared", None, "0.5"),
                    air_to_air_heat_pump_xml("shared", None, "0.5"),
                ),
            ),
            (
                "conflicting primary cooling designations must fail",
                format!(
                    r#"<HVAC><HVACPlant>
                        <PrimarySystems>
                            <PrimaryCoolingSystem idref="cs1"/>
                            <PrimaryCoolingSystem idref="cs2"/>
                        </PrimarySystems>
                        {}{}
                    </HVACPlant></HVAC>"#,
                    central_ac_system_xml("cs1", None, "0.5"),
                    room_ac_system_xml("cs2", "0.5"),
                ),
            ),
        ];
        for (case, systems) in cases {
            let err = resolve_systems(&systems).expect_err(case);
            assert!(
                matches!(err, HpxmlError::SchemaValidation(_)),
                "{case}: expected a schema validation error, got {err:?}"
            );
        }
    }

    /// A `<PrimaryHeatingSystem>` naming a standalone cooling system must fail
    /// closed as a schema validation error rather than matching the cooling
    /// spec across the shared spec slice and accepting the document with no
    /// heating primary marked.
    #[test]
    fn primary_heating_designation_naming_a_cooling_system_fails_closed() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="cs1"/></PrimarySystems>
                {}{}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "0.6"),
            gas_furnace_system_xml("hs2", None, "0.4"),
            central_ac_system_xml("cs1", None, "1.0"),
        );
        let err = resolve_systems(&systems)
            .expect_err("a heating primary designation pointing at a cooling system must fail");
        assert!(
            matches!(err, HpxmlError::SchemaValidation(_)),
            "expected a schema validation error, got {err:?}"
        );
    }

    /// A wrong-axis designation is invalid even when only one heating system
    /// exists. The single-system exemption removes the requirement to name a
    /// primary; it does not make a designation naming the cooling system valid.
    #[test]
    fn primary_heating_designation_is_axis_checked_with_one_heating_system() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="cs1"/></PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "1.0"),
            central_ac_system_xml("cs1", None, "1.0"),
        );
        let err = resolve_systems(&systems)
            .expect_err("one heating system must not excuse a cooling-system heating primary");
        assert!(
            matches!(err, HpxmlError::SchemaValidation(_)),
            "expected a schema validation error, got {err:?}"
        );
    }

    /// The attached central furnace shares its distribution with the central
    /// AC and precedes the unpaired heating systems, standalone cooling
    /// systems precede the heat-pump coolers, and heat pumps keep document
    /// order (all three declare no separate backup).
    #[test]
    fn base_hvac_multiple_sequence_ranks_match_openstudio_hpxml_order() {
        let specs = resolve_ochre_fixture("base-hvac-multiple.xml");
        assert_eq!(axis_rank(&specs, "HeatingSystem2", false), 0);
        assert_eq!(axis_rank(&specs, "HeatingSystem1", false), 1);
        assert_eq!(axis_rank(&specs, "HeatingSystem7", false), 6);
        assert_eq!(axis_rank(&specs, "HeatPump1", false), 7);
        assert_eq!(axis_rank(&specs, "HeatPump2", false), 8);
        assert_eq!(axis_rank(&specs, "HeatPump3", false), 9);
        assert_eq!(axis_rank(&specs, "CoolingSystem1", true), 0);
        assert_eq!(axis_rank(&specs, "CoolingSystem2", true), 1);
        assert_eq!(axis_rank(&specs, "CoolingSystem3", true), 2);
        assert_eq!(axis_rank(&specs, "HeatPump1", true), 3);
        assert_eq!(axis_rank(&specs, "HeatPump2", true), 4);
        assert_eq!(axis_rank(&specs, "HeatPump3", true), 5);
    }

    /// Heat pumps sort by `BackupSystem/@idref` lexicographically with the
    /// absent reference first, so reversed declaration order does not decide
    /// the ranks and the primary designation does not either.
    #[test]
    fn heat_pump_ranks_follow_backup_system_idref_lexicographically() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems>
                    <PrimaryHeatingSystem idref="hp_zzz"/>
                    <PrimaryCoolingSystem idref="hp_zzz"/>
                </PrimarySystems>
                {}{}{}
            </HVACPlant></HVAC>"#,
            air_to_air_heat_pump_xml("hp_absent", None, "0.4"),
            air_to_air_heat_pump_xml("hp_zzz", Some("zzz"), "0.35"),
            air_to_air_heat_pump_xml("hp_aaa", Some("aaa"), "0.25"),
        );
        let specs = resolve_systems(&systems).expect("backup-bearing heat pumps resolve");
        for cooling in [false, true] {
            assert_eq!(axis_rank(&specs, "hp_absent", cooling), 0);
            assert_eq!(axis_rank(&specs, "hp_aaa", cooling), 1);
            assert_eq!(axis_rank(&specs, "hp_zzz", cooling), 2);
        }
    }

    /// A per-axis aggregate above 1.01 fails closed, naming the zone, axis,
    /// sum, and participating systems.
    #[test]
    fn aggregate_heating_fractions_above_the_maximum_fail_closed() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="hs2"/></PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "0.6"),
            gas_furnace_system_xml("hs2", None, "0.5"),
        );
        let err = resolve_systems(&systems).expect_err("a 1.1 heating aggregate must fail");
        let HpxmlError::SchemaValidation(validation) = err else {
            panic!("expected a schema validation error, got {err:?}");
        };
        let message = validation.to_string();
        assert!(message.contains("zone 1"), "{message}");
        assert!(message.contains("heating"), "{message}");
        assert!(message.contains("1.1"), "{message}");
        assert!(
            message.contains("hs1") && message.contains("hs2"),
            "{message}"
        );
        assert!(message.contains("FractionHeatLoadServed"), "{message}");
    }

    /// The comparison itself must reject a genuine exceedance even when it is
    /// close enough to the maximum to be vulnerable to floating-point slack.
    #[test]
    fn aggregate_fraction_just_above_the_maximum_fails_closed() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="hs2"/></PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "0.6"),
            gas_furnace_system_xml("hs2", None, "0.4100000005"),
        );
        let err = resolve_systems(&systems)
            .expect_err("an aggregate above 1.01 must fail without extra comparison slack");
        let HpxmlError::SchemaValidation(validation) = err else {
            panic!("expected a schema validation error, got {err:?}");
        };
        let message = validation.to_string();
        assert!(message.contains("1.0100000005"), "{message}");
    }

    /// Ideal HVAC serves both axes from the heating system's one declared
    /// fraction, so its cooling claim counts at the HPXML boundary just as it
    /// does in the roster planner.
    #[test]
    fn ideal_hvac_counts_in_the_cooling_aggregate() {
        let ideal = r#"<HeatingSystem>
            <SystemIdentifier id="ideal"/>
            <HeatingSystemType><IdealHVAC/></HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity>18000</HeatingCapacity>
            <CoolingCapacity>18000</CoolingCapacity>
            <FractionHeatLoadServed>0.6</FractionHeatLoadServed>
        </HeatingSystem>"#;
        let systems = format!(
            "<HVAC><HVACPlant>{ideal}{}</HVACPlant></HVAC>",
            central_ac_system_xml("cs1", None, "0.5"),
        );
        let err = resolve_systems(&systems)
            .expect_err("Ideal HVAC's 0.6 plus the cooler's 0.5 must over-serve cooling");
        let HpxmlError::SchemaValidation(validation) = err else {
            panic!("expected a schema validation error, got {err:?}");
        };
        let message = validation.to_string();
        assert!(message.contains("cooling"), "{message}");
        assert!(message.contains("1.1"), "{message}");
        assert!(
            message.contains("ideal") && message.contains("cs1"),
            "the rejection must name both cooling claimants: {message}"
        );
        assert!(message.contains("FractionCoolLoadServed"), "{message}");
    }

    /// A heating-system-backed `Ideal HVAC` carries its heating-group rank on
    /// the heating axis and a distinct cooling-axis rank strictly behind
    /// standalone `CoolingSystem` entries and ahead of `HeatPump` entries.
    #[test]
    fn ideal_hvac_receives_a_distinct_cooling_rank_behind_standalone_coolers() {
        let ideal = r#"<HeatingSystem>
            <SystemIdentifier id="ideal"/>
            <HeatingSystemType><IdealHVAC/></HeatingSystemType>
            <HeatingSystemFuel>electricity</HeatingSystemFuel>
            <HeatingCapacity>18000</HeatingCapacity>
            <CoolingCapacity>18000</CoolingCapacity>
            <FractionHeatLoadServed>0.3</FractionHeatLoadServed>
        </HeatingSystem>"#;
        let systems = format!(
            "<HVAC><HVACPlant>\
                <PrimarySystems>\
                    <PrimaryHeatingSystem idref=\"ideal\"/>\
                    <PrimaryCoolingSystem idref=\"cs1\"/>\
                </PrimarySystems>\
                {ideal}{}{}\
             </HVACPlant></HVAC>",
            central_ac_system_xml("cs1", None, "0.4"),
            air_to_air_heat_pump_xml("hp1", None, "0.3"),
        );
        let specs = resolve_systems(&systems).expect("valid mixed plant resolves");
        let ideal_spec = specs
            .iter()
            .find(|s| s.system_id.as_deref() == Some("ideal"))
            .expect("ideal spec");
        let ac_spec = specs
            .iter()
            .find(|s| s.system_id.as_deref() == Some("cs1"))
            .expect("standalone AC spec");
        let hp_heater = specs
            .iter()
            .find(|s| s.system_id.as_deref() == Some("hp1") && s.name == "ASHP Heater")
            .expect("heat pump heater spec");
        let hp_cooler = specs
            .iter()
            .find(|s| s.system_id.as_deref() == Some("hp1") && s.name == "ASHP Cooler")
            .expect("heat pump cooler spec");

        assert_eq!(ideal_spec.hvac_sequence_rank, Some(0));
        assert_eq!(hp_heater.hvac_sequence_rank, Some(1));
        assert_eq!(ac_spec.hvac_sequence_rank, Some(0));
        assert_eq!(ideal_spec.hvac_cooling_sequence_rank, Some(1));
        assert_eq!(hp_cooler.hvac_sequence_rank, Some(2));
    }

    /// The cooling axis enforces the same aggregate limit and identifies all
    /// participating standalone cooling systems.
    #[test]
    fn aggregate_cooling_fractions_above_the_maximum_fail_closed() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryCoolingSystem idref="cs2"/></PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            central_ac_system_xml("cs1", None, "0.6"),
            room_ac_system_xml("cs2", "0.5"),
        );
        let err = resolve_systems(&systems).expect_err("a 1.1 cooling aggregate must fail");
        let HpxmlError::SchemaValidation(validation) = err else {
            panic!("expected a schema validation error, got {err:?}");
        };
        let message = validation.to_string();
        assert!(message.contains("zone 1"), "{message}");
        assert!(message.contains("cooling"), "{message}");
        assert!(message.contains("1.1"), "{message}");
        assert!(
            message.contains("cs1") && message.contains("cs2"),
            "{message}"
        );
        assert!(message.contains("FractionCoolLoadServed"), "{message}");
    }

    /// A separate heat-pump backup ranks last but does not add its served
    /// fraction to the zone's non-backup heating aggregate.
    #[test]
    fn separate_heat_pump_backup_is_excluded_from_the_heating_aggregate() {
        let heat_pump = air_to_air_heat_pump_xml("hp1", Some("backup1"), "1.0");
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="hp1"/></PrimarySystems>
                {}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("backup1", None, "1.0"),
            heat_pump,
        );
        let specs = resolve_systems(&systems)
            .expect("a full-fraction heat pump and its separate backup resolve");
        assert_eq!(axis_rank(&specs, "hp1", false), 0);
        assert_eq!(axis_rank(&specs, "backup1", false), 1);
        assert_eq!(
            specs
                .iter()
                .find(|spec| spec.system_id.as_deref() == Some("backup1"))
                .and_then(|spec| spec.primary_role.as_deref()),
            None
        );
    }

    /// An aggregate of exactly 1.01 is rounding tolerance and is accepted
    /// without clamping any fraction (`base-hvac-furnace-x3-dse.xml`).
    #[test]
    fn aggregate_fraction_of_exactly_the_maximum_is_accepted_without_clamping() {
        let systems = format!(
            r#"<HVAC><HVACPlant>
                <PrimarySystems><PrimaryHeatingSystem idref="hs3"/></PrimarySystems>
                {}{}{}
            </HVACPlant></HVAC>"#,
            gas_furnace_system_xml("hs1", None, "0.33"),
            gas_furnace_system_xml("hs2", None, "0.33"),
            gas_furnace_system_xml("hs3", None, "0.35"),
        );
        let specs = resolve_systems(&systems).expect("a 1.01 heating aggregate is accepted");
        for (id, expected) in [("hs1", 0.33), ("hs2", 0.33), ("hs3", 0.35)] {
            let fraction = specs
                .iter()
                .find(|spec| spec.system_id.as_deref() == Some(id))
                .and_then(|spec| spec.parameters.get("fraction_load_served"))
                .and_then(Value::as_f64)
                .unwrap_or_else(|| panic!("missing fraction for {id}"));
            assert!(
                (fraction - expected).abs() < 1e-12,
                "{id}: the accepted aggregate must not clamp its fraction, got {fraction}"
            );
        }
    }

    /// The multi-system sample accepts a 1.0 heating and 0.9999 cooling
    /// aggregate and leaves the cooling fractions unclamped, preserving the
    /// `0.0001` residual the sequential allocation later models.
    #[test]
    fn base_hvac_multiple_aggregate_is_accepted_and_unclamped() {
        let specs = resolve_ochre_fixture("base-hvac-multiple.xml");
        let cooling_sum: f64 = specs
            .iter()
            .filter(|spec| is_cooling_spec(spec))
            .filter_map(|spec| {
                spec.parameters
                    .get("fraction_cooling_load_served")
                    .or_else(|| spec.parameters.get("fraction_load_served"))
                    .and_then(Value::as_f64)
            })
            .sum();
        assert!(
            (cooling_sum - 0.9999).abs() < 1e-9,
            "the fixture's cooling aggregate must stay 0.9999, got {cooling_sum}"
        );
    }
    mod connected_device_tests;
    mod crankcase_tests;
    mod defrost_tests;
}
