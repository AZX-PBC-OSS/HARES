//! Water heater resolution from HPXML into canonical equipment specs.

use serde::Serialize;

use serde_json::{Map, Value, json};

use hares_equipment::{
    BranchCircuitConfig, ElectricResistanceWaterHeaterConfig, EquipmentConfig,
    GasWaterHeaterConfig, HeatPumpWaterHeaterConfig, IndirectTankConfig, TanklessWaterHeaterConfig,
};
use hares_types::{FuelType, Warning, parse_trimmed_f64};

use super::building::{
    Building, XmlNode, convert_power_to_w, parse_power_reading, parse_power_reading_node,
    units_attr,
};
use super::data_patches::HpxmlDataPatches;
use super::equipment::EquipmentSpec;
use super::water_heater_ua::{UaInputs, WhCategory, ua_from_energy_factor};
use super::xml_helpers::{
    child_bool, child_f64, child_f64_in_system, child_temperature_c, child_text, descendants_named,
    element_id, param_fuel, parse_usage_multiplier,
};
use hares_physics::units as conv;

use super::elements::*;
use crate::defaults::DefaultsStore;
use crate::draw_profile::{DistributionSystem, FixtureEfficiency, combined_daily_hot_water_l};

/// ANSI/RESNET 301 on-time fractions for combustion tankless parasitic power,
/// indexed by 1-5 bedrooms. OCHRE assigns the bedroom-indexed
/// `5 + 60 * on_time_frac` standby parasitic to every non-electric
/// instantaneous unit (`ochre/utils/hpxml.py:1188-1190`).
const TANKLESS_ON_TIME_FRACS: [f64; 5] = [0.0269, 0.0333, 0.0397, 0.0462, 0.0529];

/// Compute combustion tankless parasitic power (W) from bedroom count.
///
/// Formula: `5 + 60 * on_time_frac` where `on_time_frac` is from the RESNET 301 table.
/// Bedroom count rounded to nearest integer, clamped to [1, 5].
fn tankless_parasitic_power_w(n_bedrooms: f64) -> f64 {
    let idx = (n_bedrooms.round() as usize).clamp(1, 5) - 1;
    5.0 + 60.0 * TANKLESS_ON_TIME_FRACS[idx]
}

/// Resolve a bedroom count, trying multiple sources in priority order:
/// 1. The provided `n_bedrooms` (from HPXML)
/// 2. The `data_patches.number_of_bedrooms` field
///
/// The field is required input: OCHRE reads it with a direct index and
/// fails on absence (hpxml.py:263, `construction["NumberofBedrooms"]`; the
/// OS-HPXML defaults apply no default either, defaults.rb `apply_water_heaters`
/// reads it directly, :3303), so an unavailable count is a typed error naming
/// the field, never a substituted count (the same rule
/// [`extract_bedroom_count`] applies).
fn resolve_bedroom_count(
    n_bedrooms: Option<f64>,
    data_patches: Option<&HpxmlDataPatches>,
) -> std::result::Result<f64, super::HpxmlError> {
    n_bedrooms
        .or_else(|| data_patches.and_then(|p| p.number_of_bedrooms))
        .ok_or_else(|| super::HpxmlError::MissingField {
            path: "BuildingSummary/BuildingConstruction/NumberofBedrooms",
            system_kind: "BuildingConstruction",
            system_id: "Building".to_string(),
            reason: "the water heater tank volume, first-hour rating and hot-water \
                     draw are sized by the bedroom count; OCHRE reads the field \
                     with a direct index and fails on absence (hpxml.py:263), so \
                     no count may be substituted for it",
        })
}

/// Resolve the numeric `zone_id` (1-indexed) corresponding to an HPXML
/// `<Location>` string (e.g. "garage", "conditioned space"), by matching
/// canonical space kinds and conditioning in the parsed `Building`.
///
/// Returns `None` when no zone or more than one zone matches, so a modeled
/// location never resolves to an arbitrary zone.
fn zone_id_for_location(building: &Building, location_text: &str) -> Option<u16> {
    let zone_type = super::building::parse_zone_label(location_text);
    let mut matches = building.zones.iter().enumerate().filter(|(_, zone)| {
        use hares_types::SpaceKind;
        match &zone_type {
            super::building::ZoneType::Conditioned => {
                zone.kind == SpaceKind::Indoor && zone.is_conditioned()
            }
            super::building::ZoneType::Attic => zone.kind == SpaceKind::Attic,
            super::building::ZoneType::Garage => zone.kind == SpaceKind::Garage,
            super::building::ZoneType::Foundation => zone.kind == SpaceKind::Foundation,
            super::building::ZoneType::Outdoor
            | super::building::ZoneType::Ground
            | super::building::ZoneType::Adjacent
            | super::building::ZoneType::Other(_) => false,
        }
    });
    let (idx, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    u16::try_from(idx + 1).ok()
}

/// Share of a heat pump water heater's sensible gain that lands on interior
/// partition walls instead of the zone air, by HPXML `Location`. OCHRE
/// splits 0.5 to the "Interior Wall" surface it builds only in the living
/// zone (WaterHeater.py "HPWH Wall Interaction Factor", hpxml.py
/// "Interior Wall"); every other zone has no such wall and OS-HPXML adds all
/// HPWH gains convectively to the zone air (waterheater.rb,
/// apply_hpwh_zone_heat_gain_program, frac_radiant 0), so the share there is
/// 0.0, including a conditioned attic, garage, basement or crawlspace.
fn hpwh_wall_heat_fraction(location: &str) -> f64 {
    if super::building::is_living_space_label(location) {
        0.5
    } else {
        0.0
    }
}

/// The same surfaces as declared elements (the descendants_named reads),
/// the set OS-HPXML's `HPXML::Building#surfaces` searches in
/// `has_location` (hpxml.rb:1790-1797).
const ENCLOSURE_SURFACE_ELEMENTS: [&super::elements::HpxmlElement; 7] = [
    &ROOF,
    &RIM_JOIST,
    &WALL,
    &FOUNDATION_WALL,
    &FLOOR,
    &FRAME_FLOOR,
    &SLAB,
];

/// Whether any enclosure surface is adjacent to `location` (OS-HPXML
/// `has_location`, hpxml.rb:1790-1797).
fn has_surface_adjacent_to(building: &Building, location: &str) -> bool {
    let Some(enclosure) = building.details_xml.child(&ENCLOSURE) else {
        return false;
    };
    ENCLOSURE_SURFACE_ELEMENTS.iter().any(|surface| {
        descendants_named(enclosure, surface)
            .into_iter()
            .any(|node| {
                [&INTERIOR_ADJACENT_TO, &EXTERIOR_ADJACENT_TO]
                    .iter()
                    .any(|side| child_text(node, side).is_some_and(|text| text.trim() == location))
            })
    })
}

/// The location OS-HPXML gives a water heater with no `<Location>`:
/// defaults.rb:6104-6132 (`get_water_heater_location`, v1.12.0, after
/// ANSI/RESNET/ICC 301-2022C), called from defaults.rb:3401-3406 with the
/// building's first IECC climate zone: the HPXML's, else the one OS-HPXML
/// derives from the weather station (the blueprint's effective zone
/// resolution). The first location of the zone's hierarchy the building
/// has surfaces in wins. Conditioned space, last in every hierarchy, is
/// present in every HPXML building (the schema requires conditioned floor
/// area; HARES always builds the conditioned zone), and older files spell
/// it "living space".
fn default_water_heater_location(
    building: &Building,
    climate_zone_iecc: Option<&str>,
) -> std::result::Result<&'static str, super::HpxmlError> {
    let hierarchy: &[&'static str] = match climate_zone_iecc {
        Some("1A" | "1B" | "1C" | "2A" | "2B" | "2C" | "3A" | "3B" | "3C") => {
            &["garage", "conditioned space"]
        }
        Some("4A" | "4B" | "4C" | "5A" | "5B" | "5C" | "6A" | "6B" | "6C" | "7" | "8") => &[
            "basement - unconditioned",
            "basement - conditioned",
            "conditioned space",
        ],
        None => &[
            "basement - conditioned",
            "basement - unconditioned",
            "conditioned space",
        ],
        Some(other) => {
            return Err(super::HpxmlError::Parse(
                format!(
                    "unexpected IECC climate zone '{other}' for the water heater location default"
                )
                .into(),
            ));
        }
    };
    hierarchy
        .iter()
        .copied()
        .find(|&location| {
            has_surface_adjacent_to(building, location)
                || (location == "conditioned space"
                    && building.conditioned_zone_index().ok().flatten().is_some())
        })
        .ok_or_else(|| {
            super::HpxmlError::Parse(
                "the building has none of the water heater default locations"
                    .to_string()
                    .into(),
            )
        })
}

pub(super) fn resolve_water_heaters(
    building: &Building,
    climate_zone_iecc: Option<&str>,
    defaults: &DefaultsStore,
    specs: &mut Vec<EquipmentSpec>,
    data_patches: Option<&HpxmlDataPatches>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<(), super::HpxmlError> {
    let details = &building.details_xml;
    let (avg_water_draw_l_per_day, n_bedrooms_raw, _n_bedrooms_adj) =
        parse_avg_water_draw_and_bedrooms(details, data_patches)?;
    // The systems that declare a FractionDHWLoadServed, in file order, for
    // the schematron's sum rule after the loop.
    let mut declared_fractions: Vec<(String, f64)> = Vec::new();

    for wh in descendants_named(details, &WATER_HEATING_SYSTEM) {
        let wh_type = child_text(wh, &WATER_HEATER_TYPE).unwrap_or_default();
        let fuel = parse_water_heater_fuel(wh, &wh_type)?;
        let name = canonical_water_heater_name(&wh_type, fuel)?;
        let setpoint_c = child_temperature_c(wh)?;
        let performance_adjustment = child_f64(wh, &PERFORMANCE_ADJUSTMENT)?;
        let location = match child_text(wh, &LOCATION) {
            Some(location) => location,
            None => {
                let location = default_water_heater_location(building, climate_zone_iecc)?;
                warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "{name} ({}) has no Location; defaulted to '{location}' as OS-HPXML does",
                        element_id(wh).unwrap_or_default()
                    ),
                ));
                location.to_string()
            }
        };
        // The raw HPXML-normalized Location text goes into the typed configs'
        // `zone_type` verbatim, so the placements that name space with no
        // modeled zone ("other heated space", "other housing unit", ...) stay
        // distinguishable downstream instead of collapsing into one
        // "adjacent" bucket. The zone-id lookup keeps using the collapsed
        // zone key below.
        let zone_id = zone_id_for_location(building, &location);
        let zone_name = Some(location.clone());

        let energy_factor = child_f64(wh, &ENERGY_FACTOR)?;
        let uniform_energy_factor = child_f64(wh, &UNIFORM_ENERGY_FACTOR)?;
        let tank_volume_rated_gal = child_f64(wh, &TANK_VOLUME)?;
        let first_hour_rating_gal = child_f64(wh, &FIRST_HOUR_RATING)?;
        let heating_capacity = parse_power_reading(wh.child(&HEATING_CAPACITY))?;
        let recovery_efficiency = child_f64(wh, &RECOVERY_EFFICIENCY)?;

        let volume_correction = if fuel == FuelType::Electric {
            0.9
        } else {
            0.95
        };
        let tank_volume_m3 =
            tank_volume_rated_gal.map(|gal| conv::volume_gal_to_m3(gal * volume_correction));
        // Tank height is optional in HPXML; propagate None so the equipment
        // model falls back to its documented stratified-tank geometry defaults
        // rather than having the IO layer silently substitute 4 ft here.
        let tank_height_m = child_f64(wh, &TANK_HEIGHT)?.map(conv::length_ft_to_m);
        let first_hour_rating_m3 = first_hour_rating_gal.map(conv::volume_gal_to_m3);
        let heating_capacity_btu_hr = heating_capacity.map(|reading| reading.btu_per_hour);
        let heating_capacity_w = heating_capacity.map(|reading| reading.watts);

        // HPXML JacketRValue is in hr·ft²·°F/Btu; convert to SI m²·K/W.
        let wh_id = element_id(wh);
        let jacket_r_value_m2_k_w = wh
            .path(&[&WATER_HEATER_INSULATION, &JACKET])
            .map(|j| child_f64_in_system(j, &JACKET_R_VALUE, wh_id.as_deref()))
            .transpose()?
            .flatten()
            .map(conv::r_value_ip_to_si);

        // RelatedHVACSystem cross-reference for combi boiler / indirect tank.
        let related_hvac_idref = wh
            .child(&RELATED_HVAC_SYSTEM)
            .and_then(|n| n.attrs.get("idref").cloned());

        let category = wh_category(&wh_type, fuel);
        let ua_inputs = UaInputs {
            category,
            energy_factor,
            uniform_energy_factor,
            tank_volume_rated_gal,
            recovery_efficiency,
            heating_capacity_btu_hr,
            first_hour_rating_gal,
        };
        // A UA calculation failure is a construction error naming the water
        // heater: the tank's UA is a physical input, and the default the
        // failure used to fall back to would silently re-rate the tank. An
        // indirect tank is exempt: its water-side efficiency is the boiler's
        // (the loop wiring carries it), so no EF→UA derivation applies and
        // the tank model's own UA default stands.
        let ua_result = if name == "Indirect Tank" {
            None
        } else {
            ua_from_energy_factor(&ua_inputs).map_err(|err| {
                super::HpxmlError::Parse(
                    format!(
                        "water heater '{}': UA calculation failed: {err}; the tank's UA \
                         is a physical input and no default may stand in for it",
                        element_id(wh).unwrap_or_else(|| "unknown".to_string())
                    )
                    .into(),
                )
            })?
        };
        let ua_w_per_k = ua_result.map(|r| r.ua_w_per_k);

        let mut spec = match name.as_str() {
            "Gas Water Heater" => {
                let conversion_efficiency = ua_result.map(|r| r.conversion_efficiency);
                let gas_flue_loss_fraction = child_f64(wh, &FLUE_LOSS_FRACTION)?
                    .or_else(|| conversion_efficiency.map(|_| 0.0));
                // Draft-inducer / power-vent blower wattage. The HPXML schema
                // has no standard WaterHeatingSystem element for water-heater
                // fan power, so HARES reads the `extension/FanPowerWatts`
                // convention already used for HVAC systems (see
                // resolve_hvac.rs and OCHRE's HPXML parser,
                // vendors/OCHRE/ochre/utils/hpxml.py:900). Absent → None →
                // 0 W (atmospheric vent), leaving existing simulations
                // unchanged.
                let fan_power_w = wh
                    .path(&[&EXTENSION])
                    .map(|ext| child_power_w(ext, &FAN_POWER_WATTS, wh_id.as_deref()))
                    .transpose()?
                    .flatten();
                let cfg = GasWaterHeaterConfig {
                    equipment_id: None,
                    zone_id,
                    loop_id: None,
                    fuel_type: fuel,
                    tank_volume_m3,
                    tank_height_m,
                    energy_factor,
                    uniform_energy_factor,
                    heating_capacity_w,
                    ua_w_per_k,
                    setpoint_c,
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    avg_water_draw_l_per_day,
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    pilot_power_w: child_pilot_power_w(wh, wh_id.as_deref())?,
                    flue_loss_fraction: gas_flue_loss_fraction,
                    skin_loss_fraction: None,
                    ignition_type: child_text(wh, &IGNITION_TYPE),
                    performance_adjustment,
                    zone_type: zone_name.clone(),
                    first_hour_rating_m3,
                    jacket_r_value_m2_k_w,
                    conversion_efficiency,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    pilot_fraction_to_tank: None,
                    fan_power_w,
                };
                typed_spec(name.clone(), fuel, cfg, defaults)?
            }
            "Electric Resistance Water Heater" => {
                // `heating_capacity_w` is the HPXML capacity channel and
                // the field the dwelling's own capacity API names;
                // `element_power_w` is the per-element override channel,
                // and the init falls back to `heating_capacity_w` when it
                // is absent. Writing the HPXML value into both would give
                // the alias precedence, so an accepted override of
                // `heating_capacity_w` would be silently dropped.
                let cfg = ElectricResistanceWaterHeaterConfig {
                    equipment_id: None,
                    zone_id,
                    loop_id: None,
                    tank_volume_m3,
                    tank_height_m,
                    energy_factor,
                    uniform_energy_factor,
                    heating_capacity_w,
                    ua_w_per_k,
                    setpoint_c,
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    avg_water_draw_l_per_day,
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    performance_adjustment,
                    zone_type: zone_name.clone(),
                    first_hour_rating_m3,
                    element_power_w: None,
                    element_priority_mode: None,
                    max_setpoint_ramp_rate_c_per_min: None,
                    max_combined_power_w: None,
                    jacket_r_value_m2_k_w,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    branch_circuit: None,
                };
                typed_spec(name.clone(), fuel, cfg, defaults)?
            }
            "Tankless Water Heater" | "Gas Tankless Water Heater" => {
                // UEF-only inputs (no EF) use 0.94 default per RESNET 301;
                // EF-sourced inputs use the legacy 0.92 default.
                let default_perf_adj = if energy_factor.is_none() { 0.94 } else { 0.92 };
                let perf_adj = child_f64(wh, &PERFORMANCE_ADJUSTMENT)?.unwrap_or(default_perf_adj);
                // Each efficiency field is written as its own HPXML
                // element declares, and a declared element is never
                // dropped: the two fields are the two test procedures'
                // values, the performance-adjustment default above keys
                // on which procedure declared, and the init reads the EF
                // ahead of the UEF when both stand (the config fields'
                // docs). The override channel keeps the precedence
                // honest: an override of the shadowed UEF is refused at
                // the merge naming the EF, never accepted and ignored.
                let cfg = TanklessWaterHeaterConfig {
                    equipment_id: None,
                    zone_id,
                    loop_id: None,
                    fuel_type: fuel,
                    energy_factor,
                    uniform_energy_factor,
                    heating_capacity_w,
                    setpoint_c,
                    parasitic_power_w: (fuel != FuelType::Electric)
                        .then(|| tankless_parasitic_power_w(n_bedrooms_raw)),
                    performance_adjustment: Some(perf_adj),
                    inlet_temp_c: None,
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    avg_water_draw_l_per_day,
                    zone_type: zone_name.clone(),
                    min_flow_kg_s: None,
                    min_flow_gpm: None,
                    fixture_delivery_temp_c: None,
                };
                typed_spec(name.clone(), fuel, cfg, defaults)?
            }
            "Heat Pump Water Heater" => {
                // UEF→EF conversion coefficients for HPWH.
                // Source: ResStock waterheater.rb; NREL ResStock calibration (Maguire & Roberts 2020).
                const HPWH_UEF_TO_EF_SLOPE: f64 = 0.60522;
                const HPWH_UEF_TO_EF_DENOM: f64 = 1.2101;
                // Scale factor mapping UEF to rated COP for HPWH.
                // Source: OCHRE WaterHeater.py; derived from GE GeoSpring calibration.
                const HPWH_UEF_TO_COP: f64 = 1.174_536_058;
                let uef = uniform_energy_factor.or_else(|| {
                    energy_factor.map(|ef| (HPWH_UEF_TO_EF_SLOPE + ef) / HPWH_UEF_TO_EF_DENOM)
                });
                let low_power = uef.is_some_and(|u| u >= 4.9);
                // HARES divergence from OCHRE: OCHRE's HPXML import layer
                // (ochre/utils/hpxml.py:1174-1181) uses exact-equality
                // UEF == 4.9 as a sentinel for one specific 120V ResStock
                // product ("temporary flag for designating 120V HPWHs in
                // [the] panels branch of ResStock"). HARES generalizes to
                // a physically-motivated continuous UEF threshold: cop is
                // always derived from UEF via HPWH_UEF_TO_COP, and the
                // low-power coefficient set and ambient bounds are handled
                // via blending in HeatPumpWH::init_typed — the parser does
                // not substitute manufacturer-specific preset values.
                let cop = uef.map(|uef_val| HPWH_UEF_TO_COP * uef_val);
                let tempering_valve_setpoint_c = setpoint_c;
                // HPXML v3.x/v4.x `<HeatingCapacity>` on an HPWH is the
                // compressor's thermal output [W_th] and maps directly onto
                // `compressor_power_w`, never scaled by COP. HPXML v5.0 and
                // OpenStudio-HPXML v1.13 switch the element to the compressor's
                // electric input; a future schema gate must convert for those
                // versions instead of reading the value as thermal output.
                // A declared capacity must be strictly positive: zero sizes
                // nothing and a negative is malformed, so both fail closed.
                let compressor_power_w = parse_hpwh_capacity_child_w(
                    wh,
                    &HEATING_CAPACITY,
                    "WaterHeatingSystem/HeatingCapacity",
                    |watts| watts > 0.0,
                    "the compressor's thermal capacity must be strictly positive; \
                     zero sizes nothing and a negative value is malformed",
                )?;
                // `<BackupHeatingCapacity>` is the resistance element's electric
                // capacity [W_e]. Exactly 0.0 is a real backup-less 120 V unit
                // and is preserved; an omitted element stays None so the
                // equipment model's 4500 W default applies; a negative fails
                // closed.
                let backup_element_power_w = parse_hpwh_capacity_child_w(
                    wh,
                    &BACKUP_HEATING_CAPACITY,
                    "WaterHeatingSystem/BackupHeatingCapacity",
                    |watts| watts >= 0.0,
                    "the backup element's capacity cannot be negative; exactly \
                     0.0 is a backup-less unit and is preserved",
                )?;
                let hp_only_mode = parse_hpwh_operating_mode(wh)?;
                let cfg = HeatPumpWaterHeaterConfig {
                    equipment_id: None,
                    zone_id,
                    loop_id: None,
                    tank_volume_m3,
                    tank_height_m,
                    cop,
                    backup_element_power_w,
                    ua_w_per_k,
                    setpoint_c,
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    tempering_valve_setpoint_c,
                    avg_water_draw_l_per_day,
                    draw_flow_rate_kg_s: None,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    compressor_power_w,
                    backup_enable_offset_c: None,
                    min_ambient_temp_c: None,
                    max_ambient_temp_c: None,
                    min_on_time_s: None,
                    min_off_time_s: None,
                    hp_only_mode,
                    element_hp_control_mode: None,
                    fan_power_w: None,
                    parasitic_power_w: None,
                    backup_efficiency: None,
                    shr: None,
                    lost_heat_fraction: None,
                    wall_heat_fraction: Some(hpwh_wall_heat_fraction(&location)),
                    capacity_biquadratic_coeffs: None,
                    cop_biquadratic_coeffs: None,
                    cop_curve_is_normalized: Some(false),
                    performance_adjustment,
                    zone_type: zone_name.clone(),
                    first_hour_rating_m3,
                    jacket_r_value_m2_k_w,
                    fixture_delivery_temp_c: None,
                    // Keep automatic selection below the low-power class threshold:
                    // an explicit false here would suppress the UEF 4.8 to 4.9
                    // cross-fade during equipment initialization.
                    low_power_hpwh: low_power.then_some(true),
                    uniform_energy_factor: uef,
                };
                typed_spec(name.clone(), fuel, cfg, defaults)?
            }
            "Indirect Tank" => {
                let cfg = IndirectTankConfig {
                    equipment_id: None,
                    zone_id,
                    boiler_loop_id: None,
                    tank_volume_m3,
                    tank_height_m,
                    ua_w_per_k,
                    hx_ua_w_per_k: None,
                    setpoint_c,
                    deadband_c: None,
                    max_tank_temp_c: None,
                    initial_tank_temp_c: None,
                    tank_nodes: None,
                    draw_flow_rate_kg_s: None,
                    avg_water_draw_l_per_day,
                    draw_flow_rate_source: None,
                    mains_temp_c_source: None,
                    appliance_draw_flow_rate_source: None,
                    performance_adjustment,
                    zone_type: zone_name.clone(),
                    first_hour_rating_m3,
                    jacket_r_value_m2_k_w,
                    fixture_delivery_temp_c: None,
                    hot_draw_temp_c: None,
                    boiler_loop_flow_rate_kg_s: None,
                };
                typed_spec(name.clone(), fuel, cfg, defaults)?
            }
            // Unreachable: canonical_water_heater_name (called at the top of
            // this loop) generates exactly the six names matched above and
            // rejects all others with Err, so execution never reaches this arm.
            _ => unreachable!(
                "canonical_water_heater_name validated '{}' but match did not cover it",
                name,
            ),
        };

        if name == "Indirect Tank" {
            spec.related_hvac_idref = related_hvac_idref;
        }
        spec.system_id = element_id(wh);

        // FractionDHWLoadServed apportionment (OpenStudio-HPXML
        // hotwater_appliances.rb:383 and :474-487): each water heating
        // system's share of the home's hot-water load scales its fixture
        // draw and wet-appliance volumes. The schematron requires either
        // the element on every system summing to 1 or on none at all; a
        // file without it has a single system serving everything, so the
        // absent value reads as 1.0. A share of zero draws nothing, the
        // same skip `if gpd_frac > 0` runs.
        let fraction_dhw_load_served = match child_f64(wh, &FRACTION_DHW_LOAD_SERVED)? {
            // A negative share is a validation error, not a value the
            // clamp silently turns into a zero-draw system: the schematron
            // bounds the element and a mistyped negative would otherwise
            // hide the mistype behind a max(0.0).
            Some(raw) if raw < 0.0 || !raw.is_finite() => {
                return Err(super::HpxmlError::InvalidField {
                    path: "WaterHeatingSystem/FractionDHWLoadServed",
                    system_kind: "Water Heating System",
                    system_id: element_id(wh).unwrap_or_else(|| "unknown".to_string()),
                    value_received: raw.to_string(),
                    reason: "the share of the home's hot-water load the system serves \
                             cannot be negative"
                        .into(),
                });
            }
            Some(raw) => {
                declared_fractions
                    .push((element_id(wh).unwrap_or_else(|| "unknown".to_string()), raw));
                raw
            }
            None => 1.0,
        };
        spec.parameters.insert(
            "fraction_dhw_load_served".to_string(),
            json!(fraction_dhw_load_served),
        );

        // Set autosize_water_heater flag when capacity or tank volume is
        // absent for storage-type water heaters. Tankless water heaters
        // are sized by flow rate, not FHR/tank volume, and are excluded.
        let is_storage_type = matches!(
            name.as_str(),
            "Electric Resistance Water Heater"
                | "Gas Water Heater"
                | "Heat Pump Water Heater"
                | "Indirect Tank"
        );
        if is_storage_type {
            let needs_capacity = heating_capacity_w.is_none();
            let needs_volume = tank_volume_m3.is_none();
            if needs_capacity || needs_volume {
                spec.parameters
                    .insert("autosize_water_heater".to_string(), json!(true));
                // Parse factor from extension if present.
                if let Some(factor) = wh
                    .path(&[&EXTENSION])
                    .map(|ext| {
                        child_f64_in_system(ext, &WATER_HEATER_AUTOSIZING_FACTOR, wh_id.as_deref())
                    })
                    .transpose()?
                    .flatten()
                {
                    spec.parameters
                        .insert("autosize_water_heater_factor".to_string(), json!(factor));
                }
            }
        }

        spec.zone_key = zone_id.and_then(|id| {
            building
                .zones
                .get(usize::from(id.saturating_sub(1)))
                .map(|zone| zone.key.clone())
        });
        specs.push(spec);
    }
    // Invariant: when multiple WaterHeatingSystem elements are present, each
    // must carry a unique SystemIdentifier/@id so downstream code can
    // cross-reference individual water heaters without ambiguity.
    let wh_count = descendants_named(details, &WATER_HEATING_SYSTEM).len();
    // The schematron's sum rule (EPvalidator.sch:290) on the multi-system
    // path: the declared FractionDHWLoadServed values sum to 1 (within
    // [0.99, 1.01]) when any system declares one, or no system declares
    // one. Shares outside the band apportion the hot-water load wrongly,
    // so the resolve fails naming the systems and the sum.
    if wh_count > 1 && !declared_fractions.is_empty() {
        let sum: f64 = declared_fractions.iter().map(|(_, f)| *f).sum();
        if !(0.99..=1.01).contains(&sum) {
            let systems: Vec<String> = declared_fractions
                .iter()
                .map(|(id, f)| format!("{id}: {f}"))
                .collect();
            return Err(super::HpxmlError::Parse(
                format!(
                    "sum(FractionDHWLoadServed) across {wh_count} WaterHeatingSystem elements \
                     is {sum} (systems: {}): the schematron expects the shares to sum to 1 \
                     (within [0.99, 1.01]) or the element on no system at all",
                    systems.join(", "),
                )
                .into(),
            ));
        }
    }
    if wh_count > 1 {
        let wh_specs_start = specs.len().saturating_sub(wh_count);
        let ids: Vec<_> = specs[wh_specs_start..]
            .iter()
            .filter_map(|s| s.system_id.as_deref())
            .collect();
        if ids.len() != wh_count {
            return Err(super::HpxmlError::Parse(format!(
                "expected {wh_count} unique system identifiers for {wh_count} WaterHeatingSystem \
                 elements but only {found} have an id attribute",
                found = ids.len(),
            ).into()));
        }
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        if sorted.len() != ids.len() {
            return Err(super::HpxmlError::Parse(
                format!(
                    "duplicate SystemIdentifier/@id found among {wh_count} WaterHeatingSystem \
                 elements: {ids:?}"
                )
                .into(),
            ));
        }
    }

    Ok(())
}

/// Locate the `<WaterHeating>` section under `<BuildingDetails>`.
///
/// Standard HPXML nests `<WaterHeating>` under `<Systems>/<WaterHeating>`;
/// direct `<BuildingDetails>/<WaterHeating>` is accepted as a legacy fallback
/// when the standard path is absent.
fn water_heating_section(details: &XmlNode) -> Option<&XmlNode> {
    details
        .path(&[&SYSTEMS, &WATER_HEATING])
        .or_else(|| details.path(&[&WATER_HEATING]))
}

/// Parse the combined average daily hot water draw [L/day] and bedroom count from `<BuildingDetails>`.
///
/// Reads `<BuildingSummary>/<BuildingConstruction>/<NumberofBedrooms>`,
/// `<Systems>/<WaterHeating>/<WaterFixture>/<LowFlow>` (with a direct
/// `<WaterHeating>` fallback), the `<WaterFixturesUsageMultiplier>` extension,
/// and `<HotWaterDistribution>` to compute the OCHRE/ANSI-RESNET 301 draw estimate.
///
/// A missing bedroom count is [`super::HpxmlError::MissingField`] naming the
/// field (via [`resolve_bedroom_count`], the same rule
/// [`extract_bedroom_count`] applies): the draw and the water-heater sizing
/// inputs are required, not defaulted.
/// Returns `(avg_water_draw_l_per_day, raw_bedrooms, adjusted_bedrooms)`.
/// Average draw energy uses the occupancy-adjusted bedroom count, while
/// combustion tankless standby parasitic power uses the raw bedroom count
/// (`ochre/utils/hpxml.py:1031-1032,1189`).
fn parse_avg_water_draw_and_bedrooms(
    details: &XmlNode,
    data_patches: Option<&HpxmlDataPatches>,
) -> Result<(Option<f64>, f64, f64), super::HpxmlError> {
    let n_bedrooms_raw = match details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_BEDROOMS,
        ])
        .map(XmlNode::text_as_f64)
        .transpose()?
    {
        Some(v) => v,
        None => resolve_bedroom_count(None, data_patches)?,
    };

    // Adjust bedroom count by occupancy and house type (OCHRE hpxml.py:789-797),
    // the shared adjustment the appliance energies also apply.
    let n_occupants = details
        .path(&[&BUILDING_SUMMARY, &BUILDING_OCCUPANCY, &NUMBEROF_RESIDENTS])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    let house_type = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &RESIDENTIAL_FACILITY_TYPE,
        ])
        .map(|n| n.text.trim().to_ascii_lowercase());
    let n_bedrooms = super::resolve_loads::adjusted_bedroom_count(
        n_occupants,
        house_type.as_deref(),
        n_bedrooms_raw,
    );

    // Fixture efficiency: low-flow if any WaterFixture has <LowFlow>true</LowFlow>.
    let mut any_low_flow = false;
    if let Some(wh_section) = water_heating_section(details) {
        for fixture in descendants_named(wh_section, &WATER_FIXTURE) {
            any_low_flow |=
                child_bool(fixture, &LOW_FLOW, "WaterFixture/LowFlow", "Water Fixture")?
                    .unwrap_or(false);
        }
    }
    let fixture_efficiency = if any_low_flow {
        FixtureEfficiency::LowFlow
    } else {
        FixtureEfficiency::Standard
    };

    // Usage multiplier from the WaterHeating extension (OCHRE: WaterFixturesUsageMultiplier).
    // Reads the standard <Systems>/<WaterHeating> section with the legacy
    // direct <WaterHeating> fallback. A present value is validated fail-closed;
    // a malformed, non-finite or negative multiplier is an InvalidField rather
    // than a silent 1.0.
    let usage_multiplier = match water_heating_section(details).and_then(|wh| wh.child(&EXTENSION))
    {
        Some(ext) => match ext.child(&WATER_FIXTURES_USAGE_MULTIPLIER) {
            Some(node) => parse_usage_multiplier(
                node,
                "extension/WaterFixturesUsageMultiplier",
                "WaterHeating",
                "WaterHeating",
            )?,
            None => 1.0,
        },
        None => 1.0,
    };

    // Distribution system.
    let distribution = parse_distribution_system(details, n_bedrooms)?;

    let draw_l_per_day = combined_daily_hot_water_l(
        n_bedrooms,
        fixture_efficiency,
        usage_multiplier,
        &distribution,
    );

    Ok((Some(draw_l_per_day), n_bedrooms_raw, n_bedrooms))
}

/// Public entry point: extract the bedroom count from a parsed [`Building`].
///
/// Reads `<BuildingSummary>/<BuildingConstruction>/<NumberofBedrooms>` from
/// the building's details XML. Falls back to data patches when the HPXML
/// field is absent. The field is required input: OCHRE reads it with a
/// direct index and fails on absence (hpxml.py:263,
/// `construction["NumberofBedrooms"]`; the OS-HPXML defaults apply no
/// default either, defaults.rb `apply_water_heaters` reads it directly,
/// :3303), so an unavailable count is an error naming the field, never a
/// substituted count.
pub fn extract_bedroom_count(
    building: &Building,
    data_patches: Option<&HpxmlDataPatches>,
) -> Result<f64, super::HpxmlError> {
    let details = &building.details_xml;
    let raw = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_BEDROOMS,
        ])
        .map(XmlNode::text_as_f64)
        .transpose()?;
    raw.or_else(|| data_patches.and_then(|p| p.number_of_bedrooms))
        .ok_or_else(|| super::HpxmlError::MissingField {
            path: "BuildingSummary/BuildingConstruction/NumberofBedrooms",
            system_kind: "BuildingConstruction",
            system_id: "Building".to_string(),
            reason: "the water heater tank volume and first-hour rating are sized by \
                     the bedroom count; OCHRE reads the field with a direct index \
                     and fails on absence (hpxml.py:263), so no count may be \
                     substituted for it",
        })
}

fn typed_spec<T>(
    name: String,
    fuel_type: FuelType,
    cfg: T,
    defaults: &DefaultsStore,
) -> Result<EquipmentSpec, super::HpxmlError>
where
    T: hares_equipment::EquipmentTypedConfig + Serialize,
{
    let parameters = serde_json::to_value(&cfg)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let typed_config =
        EquipmentConfig::from_typed(name.clone(), T::equipment_type_name().to_string(), cfg)?;
    Ok(EquipmentSpec {
        distribution_system_idref: None,
        name: name.clone(),
        instance_name: None,
        fuel_type,
        parameters,
        zip_params: defaults.zip_params(&name).cloned(),
        typed_overrides: serde_json::Map::new(),
        typed_config: Some(typed_config),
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
    })
}

/// Parse a FuelType string value from HPXML into a [`FuelType`].
///
/// Accepts the HPXML fuel type vocabulary and maps it to the canonical
/// [`FuelType`] enum. Returns `Err` for unrecognised fuel type strings.
fn parse_water_heater_fuel_from_str(raw: &str) -> Result<FuelType, super::HpxmlError> {
    super::xml_helpers::parse_fuel(Some(raw))
}

/// Resolve the fuel type for a `WaterHeatingSystem` element.
///
/// For space-heating boiler types (indirect tanks), `FuelType` is optional in
/// HPXML — the fuel comes from the linked heating system via `RelatedHVACSystem`.
/// When absent and the type is a boiler-linked system, we default to `Gas` since
/// the linked boiler's fuel will be resolved independently.
/// For all other water heater types, `FuelType` is required.
fn parse_water_heater_fuel(
    wh: &XmlNode,
    wh_type: &str,
) -> std::result::Result<FuelType, super::HpxmlError> {
    match child_text(wh, &FUEL_TYPE) {
        Some(raw) => parse_water_heater_fuel_from_str(&raw),
        None => {
            let ty = wh_type.trim();
            if ty == "space-heating boiler with storage tank"
                || ty == "space-heating boiler with tankless coil"
            {
                Ok(FuelType::Gas)
            } else {
                Err(super::HpxmlError::Parse(
                    format!("WaterHeatingSystem type '{ty}' is missing required FuelType").into(),
                ))
            }
        }
    }
}

/// Parse an optional non-negative finite number from a child element.
///
/// Returns `Ok(None)` when the child element is absent so callers can apply
/// their documented default; fails closed with [`super::HpxmlError::InvalidField`]
/// when the element is present with malformed, non-finite, or negative text.
fn optional_non_negative_child_f64(
    parent: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    path: &'static str,
    system_kind: &'static str,
    system_id: &str,
) -> Result<Option<f64>, super::HpxmlError> {
    let Some(child) = parent.child(element) else {
        return Ok(None);
    };
    let raw = child.text.trim();
    parse_trimmed_f64(raw)
        .filter(|value| *value >= 0.0)
        .map(Some)
        .ok_or_else(|| super::HpxmlError::InvalidField {
            path,
            system_kind,
            system_id: system_id.to_string(),
            value_received: raw.to_string(),
            reason: "must be a finite number not below 0".into(),
        })
}

/// Parse `<HotWaterDistribution>` from `<Systems>/<WaterHeating>` or the legacy
/// direct `<WaterHeating>` fallback.
///
/// Falls back to `DistributionSystem::Unknown` when the section is absent or the type
/// is unrecognised.  Default piping length for Standard distribution is derived from
/// conditioned floor area and number of floors following the OCHRE formula. Present
/// numeric leaves (`PipeRValue`, `PipingLength`, `BranchPipingLoopLength`) fail closed
/// on malformed, non-finite, or negative text rather than silently falling back to defaults.
fn parse_distribution_system(
    details: &XmlNode,
    n_bedrooms: f64,
) -> Result<DistributionSystem, super::HpxmlError> {
    let Some(dist_node) =
        water_heating_section(details).and_then(|wh| wh.child(&HOT_WATER_DISTRIBUTION))
    else {
        return Ok(DistributionSystem::Unknown);
    };

    let dist_id = element_id(dist_node).unwrap_or_else(|| "unknown".to_string());

    // HPXML PipeRValue is in hr·ft²·°F/Btu (IP R-value). Convert to SI [m²·K/W] at parse time.
    let pipe_r_value = match dist_node.path(&[&PIPE_INSULATION]) {
        Some(insulation) => optional_non_negative_child_f64(
            insulation,
            &PIPE_R_VALUE,
            "HotWaterDistribution/PipeInsulation/PipeRValue",
            "HotWaterDistribution",
            &dist_id,
        )?
        .map(conv::r_value_ip_to_si)
        .unwrap_or(0.0),
        None => 0.0,
    };

    let system_type = dist_node.child(&SYSTEM_TYPE);

    if let Some(standard) = system_type.and_then(|n| n.child(&STANDARD)) {
        // Default piping length: OCHRE formula using floor area and floors.
        // 2 * sqrt(floor_area_ft2 / floors) + 10 * floors + 5 * has_unfinished_basement
        // We use a bedroom-count proxy when floor area data is not available.
        let default_piping_length_m = derive_default_piping_length_m(details, n_bedrooms)?;
        // HPXML PipingLength is in feet.
        let piping_length_m = optional_non_negative_child_f64(
            standard,
            &PIPING_LENGTH,
            "HotWaterDistribution/SystemType/Standard/PipingLength",
            "HotWaterDistribution",
            &dist_id,
        )?
        .map(conv::length_ft_to_m);
        Ok(DistributionSystem::Standard {
            pipe_r_value,
            piping_length_m,
            default_piping_length_m,
        })
    } else if let Some(recirc) = system_type.and_then(|n| n.child(&RECIRCULATION)) {
        // BranchPipingLoopLength is in feet in HPXML.
        let branch_loop_length_m = optional_non_negative_child_f64(
            recirc,
            &BRANCH_PIPING_LOOP_LENGTH,
            "HotWaterDistribution/SystemType/Recirculation/BranchPipingLoopLength",
            "HotWaterDistribution",
            &dist_id,
        )?
        .map(conv::length_ft_to_m);
        Ok(DistributionSystem::Recirculation {
            pipe_r_value,
            branch_loop_length_m,
        })
    } else {
        Ok(DistributionSystem::Unknown)
    }
}

/// Derive the OCHRE default piping length [m] from building geometry.
///
/// OCHRE formula (converted to SI):
/// `default_length_ft = 2 * sqrt(floor_area_ft2 / floors) + 10 * floors + 5 * has_unfinished_basement`
///
/// Falls back to a bedroom-count proxy (25 + 5 * n_bedrooms ft ≈ 7.6 + 1.5 * n_bedrooms m)
/// when floor area data is unavailable.
fn derive_default_piping_length_m(
    details: &XmlNode,
    n_bedrooms: f64,
) -> Result<f64, super::HpxmlError> {
    let floor_area_m2 = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &CONDITIONED_FLOOR_AREA,
        ])
        .map(|n| -> Result<f64, super::HpxmlError> {
            let val = n.text_as_f64()?;
            // HPXML ConditionedFloorArea may carry a `units` attribute; default is ft2.
            let units = n.attrs.get("units").map(String::as_str).unwrap_or("ft2");
            Ok(if units.eq_ignore_ascii_case("m2") {
                val
            } else {
                conv::area_ft2_to_m2(val)
            })
        })
        .transpose()?;

    let n_floors = details
        .path(&[
            &BUILDING_SUMMARY,
            &BUILDING_CONSTRUCTION,
            &NUMBEROF_CONDITIONED_FLOORS,
        ])
        .or_else(|| {
            details.path(&[
                &BUILDING_SUMMARY,
                &BUILDING_CONSTRUCTION,
                &NUMBEROF_CONDITIONED_FLOORS_ABOVE_GRADE,
            ])
        })
        .map(XmlNode::text_as_f64)
        .transpose()?
        .unwrap_or(1.0)
        .max(1.0);

    let has_unfinished_bsmt = details
        .path(&[&BUILDING_SUMMARY, &BUILDING_CONSTRUCTION, &FOUNDATION_TYPE])
        .map(|n| n.text.trim().eq_ignore_ascii_case("UnfinishedBasement"))
        .unwrap_or(false);

    if let Some(area_m2) = floor_area_m2 {
        let area_ft2 = conv::area_m2_to_ft2(area_m2);
        let ft_per_floor = area_ft2 / n_floors;
        let default_ft = 2.0 * ft_per_floor.sqrt()
            + 10.0 * n_floors
            + if has_unfinished_bsmt { 5.0 } else { 0.0 };
        Ok(conv::length_ft_to_m(default_ft))
    } else {
        // Bedroom-count proxy when floor area is absent.
        Ok(conv::length_ft_to_m(25.0 + 5.0 * n_bedrooms))
    }
}

fn wh_category(wh_type: &str, fuel: FuelType) -> WhCategory {
    match (wh_type.trim(), fuel) {
        ("heat pump water heater", FuelType::Electric) => WhCategory::HeatPump,
        ("instantaneous water heater", _) => WhCategory::Instantaneous,
        (_, FuelType::Electric) => WhCategory::StorageElectric,
        // The remaining classes canonical_water_heater_name maps to a
        // canonical name are storage-tank UA categories, not unrecognized
        // combinations: a non-electric storage tank (the Gas Water Heater
        // class) and the two indirect-tank combi types (the Indirect Tank
        // class). Naming them before the catch-all keeps the catch-all's
        // warning off every file those canonical names resolve; only an
        // input no canonical name matches warns.
        ("storage water heater", _) => WhCategory::StorageGas,
        (
            "space-heating boiler with storage tank" | "space-heating boiler with tankless coil",
            _,
        ) => WhCategory::StorageGas,
        (other_type, other_fuel) => {
            tracing::warn!(
                wh_type = other_type,
                fuel = ?other_fuel,
                "Unrecognized water heater type/fuel combination; \
                 defaulting UA category to StorageGas"
            );
            WhCategory::StorageGas
        }
    }
}

fn canonical_water_heater_name(
    wh_type: &str,
    fuel: FuelType,
) -> std::result::Result<String, super::HpxmlError> {
    let ty = wh_type.trim();
    let name = match (ty, fuel) {
        ("storage water heater", FuelType::Electric) => "Electric Resistance Water Heater",
        ("instantaneous water heater", FuelType::Electric) => "Tankless Water Heater",
        ("heat pump water heater", FuelType::Electric) => "Heat Pump Water Heater",
        (
            "storage water heater",
            FuelType::Gas
            | FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => "Gas Water Heater",
        (
            "instantaneous water heater",
            FuelType::Gas
            | FuelType::Propane
            | FuelType::Oil
            | FuelType::Wood
            | FuelType::Coal
            | FuelType::WoodPellet,
        ) => "Gas Tankless Water Heater",
        ("space-heating boiler with storage tank", _) => "Indirect Tank",
        ("space-heating boiler with tankless coil", _) => "Indirect Tank",
        _ => {
            return Err(super::HpxmlError::Parse(
                format!(
                    "unsupported HPXML water heater type/fuel combination: \
                 WaterHeaterType='{ty}', fuel='{fuel:?}'"
                )
                .into(),
            ));
        }
    };
    Ok(name.to_string())
}

/// Parse an electrical-power child element into SI watts, honouring an
/// optional HPXML `units` attribute (SI-at-the-boundary policy: never read an
/// HPXML numeric without checking its declared units). Elements named
/// `*Watts` carry watts by definition, so `W` is the default when no `units`
/// attribute is present; an explicit `kW` is converted. Unrecognized units
/// are rejected (with a warning) rather than guessed.
fn child_power_w(
    node: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    system_id: Option<&str>,
) -> Result<Option<f64>, super::HpxmlError> {
    let Some(el) = node.child(element) else {
        return Ok(None);
    };
    let value = hares_types::parse_trimmed_f64(&el.text).ok_or_else(|| {
        super::xml_helpers::malformed_child_numeric_in_system(node, el, system_id)
    })?;
    let units = el.attrs.get("units").map(String::as_str).unwrap_or("W");
    match units.to_ascii_lowercase().as_str() {
        "w" | "watts" => Ok(Some(value)),
        "kw" => Ok(Some(
            uom::si::f64::Power::new::<uom::si::power::kilowatt>(value)
                .get::<uom::si::power::watt>(),
        )),
        other => {
            tracing::warn!(
                units = other,
                value,
                field = element.name,
                "unrecognized power unit; accepted: W, kW — ignoring value"
            );
            Ok(None)
        }
    }
}

/// Parse the `PilotPower` child element into SI watts, honouring an optional
/// HPXML `units` attribute or its legacy `unit` alias (SI-at-the-boundary
/// policy: never read an HPXML numeric without checking its declared units).
/// HPXML expresses pilot-light power in Btu/h: the sibling HVAC convention is
/// literally named `PilotLightBtuh` (see vendors/OCHRE/test/OS-HPXML Sample
/// Files/base-hvac-furnace-gas-only-pilot.xml and OCHRE's parser,
/// vendors/OCHRE/ochre/utils/hpxml.py:845), so Btu/h is the default when no
/// unit attribute is present. Delegates unit normalization and conversion to
/// the canonical power parser (`units_attr` + `convert_power_to_w`).
/// Unrecognized units fail closed with `HpxmlError::InvalidField` naming the
/// water heating system and the raw received unit string.
fn child_pilot_power_w(
    node: &XmlNode,
    system_id: Option<&str>,
) -> Result<Option<f64>, super::HpxmlError> {
    let Some(el) = node.child(&PILOT_POWER) else {
        return Ok(None);
    };
    let value = hares_types::parse_trimmed_f64(&el.text)
        .ok_or_else(|| super::xml_helpers::malformed_child_numeric(node, el))?;
    let units = units_attr(el);
    match convert_power_to_w(value, units.as_deref()) {
        Ok(reading) => Ok(Some(reading.watts)),
        Err(super::HpxmlError::UnrecognisedUnit { unit, .. }) => {
            let raw_units = el
                .attrs
                .get("units")
                .or_else(|| el.attrs.get("unit"))
                .map(String::as_str)
                .unwrap_or(&unit);
            Err(super::HpxmlError::InvalidField {
                path: "WaterHeatingSystem/PilotPower",
                system_kind: "Water Heating System",
                system_id: system_id.unwrap_or("unknown").to_string(),
                value_received: raw_units.to_string(),
                reason: "PilotPower units must be a supported power unit \
                         (Btuh, Btu/h, Btu/hr, Btu/hour, kBtuh, kBtu/h, kBtu/hr, \
                         kBtu/hour, W, watt, watts, kW, kilowatt, or kilowatts; \
                         case- and whitespace-insensitive); unrecognized units \
                         fail closed rather than falling back to a default"
                    .into(),
            })
        }
        Err(other) => Err(other),
    }
}

fn param_f64(params: &Map<String, Value>, key: &str) -> Option<f64> {
    params.get(key).and_then(Value::as_f64)
}

/// Parse an optional heat pump water heater capacity element into SI watts,
/// failing closed when the value violates the element's sign contract.
///
/// [`parse_power_reading_node`] honours the declared unit and rejects
/// non-finite text; this boundary adds the element-specific sign:
/// `<HeatingCapacity>` sizes the compressor and must be strictly positive,
/// while `<BackupHeatingCapacity>` may be exactly 0.0 for a backup-less 120 V
/// unit and must not be negative. The diagnostic carries the value exactly as
/// the file declares it.
fn parse_hpwh_capacity_child_w(
    wh: &XmlNode,
    element: &'static super::elements::HpxmlElement,
    path: &'static str,
    valid: impl Fn(f64) -> bool,
    reason: &'static str,
) -> Result<Option<f64>, super::HpxmlError> {
    let Some(child) = wh.child(element) else {
        return Ok(None);
    };
    let reading = parse_power_reading_node(child)?;
    if !valid(reading.watts) {
        return Err(super::HpxmlError::InvalidField {
            path,
            system_kind: "Water Heating System",
            system_id: element_id(wh).unwrap_or_else(|| "unknown".to_string()),
            value_received: child.text.trim().to_string(),
            reason: reason.into(),
        });
    }
    Ok(Some(reading.watts))
}

/// Parse `<HPWHOperatingMode>` into the equipment model's `hp_only_mode` flag.
///
/// Only the two modes the model implements map onto the flag; every other
/// declared HPXML mode fails closed rather than silently selecting a control
/// strategy the input did not ask for.
fn parse_hpwh_operating_mode(wh: &XmlNode) -> Result<Option<bool>, super::HpxmlError> {
    let Some(mode) = child_text(wh, &HPWH_OPERATING_MODE) else {
        return Ok(None);
    };
    match mode.as_str() {
        "hybrid/auto" => Ok(Some(false)),
        "heat pump only" => Ok(Some(true)),
        other => Err(super::HpxmlError::InvalidField {
            path: "WaterHeatingSystem/HPWHOperatingMode",
            system_kind: "Water Heating System",
            system_id: element_id(wh).unwrap_or_else(|| "unknown".to_string()),
            value_received: other.to_string(),
            reason: "the operating mode must be 'hybrid/auto' or 'heat pump only'; \
                     the other HPXML modes ('electric heater only', \
                     'high demand/recovery', 'other') are not implemented and no \
                     mode may be substituted for them"
                .into(),
        }),
    }
}

fn param_u16(params: &Map<String, Value>, key: &str) -> Option<u16> {
    params.get(key).and_then(Value::as_f64).and_then(|v| {
        (v.is_finite() && v.fract() == 0.0 && (0.0..=u16::MAX as f64).contains(&v))
            .then_some(v as u16)
    })
}

fn param_str(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

fn param_biquadratic_coeffs(params: &Map<String, Value>, key: &str) -> Option<[f64; 6]> {
    params
        .get(key)
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

/// Parse a `branch_circuit` payload from the raw parameters.
///
/// The resolver writes the object as JSON; parsing is strict so a malformed
/// payload is an error naming the equipment rather than a silently dropped
/// branch circuit, which would let the post-autosize rebuild fall back to the
/// service default and lose the configured circuit.
fn branch_circuit_from_params(
    params: &Map<String, Value>,
    name: &str,
) -> Result<Option<BranchCircuitConfig>, super::HpxmlError> {
    let Some(value) = params.get("branch_circuit") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| {
            super::HpxmlError::Parse(
                format!("equipment '{name}': its 'branch_circuit' payload is invalid: {err}")
                    .into(),
            )
        })
}

/// Build a `GasWaterHeaterConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_gas_wh_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    let cfg = GasWaterHeaterConfig {
        equipment_id: None,
        zone_id: param_u16(params, "zone_id"),
        loop_id: param_u16(params, "loop_id"),
        fuel_type: param_fuel(name, params)?,
        tank_volume_m3: param_f64(params, "tank_volume_m3"),
        tank_height_m: param_f64(params, "tank_height_m"),
        energy_factor: param_f64(params, "energy_factor"),
        uniform_energy_factor: param_f64(params, "uniform_energy_factor"),
        heating_capacity_w: param_f64(params, "heating_capacity_w"),
        ua_w_per_k: param_f64(params, "ua_w_per_k"),
        setpoint_c: param_f64(params, "setpoint_c"),
        deadband_c: param_f64(params, "deadband_c"),
        max_tank_temp_c: param_f64(params, "max_tank_temp_c"),
        initial_tank_temp_c: param_f64(params, "initial_tank_temp_c"),
        tank_nodes: None,
        avg_water_draw_l_per_day: param_f64(params, "avg_water_draw_l_per_day"),
        draw_flow_rate_kg_s: param_f64(params, "draw_flow_rate_kg_s"),
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        pilot_power_w: param_f64(params, "pilot_power_w"),
        flue_loss_fraction: param_f64(params, "flue_loss_fraction"),
        skin_loss_fraction: param_f64(params, "skin_loss_fraction"),
        ignition_type: param_str(params, "ignition_type"),
        performance_adjustment: param_f64(params, "performance_adjustment"),
        zone_type: param_str(params, "zone_type"),
        first_hour_rating_m3: param_f64(params, "first_hour_rating_m3"),
        jacket_r_value_m2_k_w: param_f64(params, "jacket_r_value_m2_k_w"),
        conversion_efficiency: param_f64(params, "conversion_efficiency"),
        fixture_delivery_temp_c: param_f64(params, "fixture_delivery_temp_c"),
        hot_draw_temp_c: param_f64(params, "hot_draw_temp_c"),
        pilot_fraction_to_tank: param_f64(params, "pilot_fraction_to_tank"),
        fan_power_w: param_f64(params, "fan_power_w"),
    };
    Ok(EquipmentConfig::from_typed(
        name.to_string(),
        "Gas Water Heater".to_string(),
        cfg,
    )?)
}

/// Build an `ElectricResistanceWaterHeaterConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_elec_res_wh_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    let cfg = ElectricResistanceWaterHeaterConfig {
        equipment_id: None,
        zone_id: param_u16(params, "zone_id"),
        loop_id: param_u16(params, "loop_id"),
        tank_volume_m3: param_f64(params, "tank_volume_m3"),
        tank_height_m: param_f64(params, "tank_height_m"),
        energy_factor: param_f64(params, "energy_factor"),
        uniform_energy_factor: param_f64(params, "uniform_energy_factor"),
        heating_capacity_w: param_f64(params, "heating_capacity_w"),
        ua_w_per_k: param_f64(params, "ua_w_per_k"),
        setpoint_c: param_f64(params, "setpoint_c"),
        deadband_c: param_f64(params, "deadband_c"),
        max_tank_temp_c: param_f64(params, "max_tank_temp_c"),
        initial_tank_temp_c: param_f64(params, "initial_tank_temp_c"),
        tank_nodes: None,
        avg_water_draw_l_per_day: param_f64(params, "avg_water_draw_l_per_day"),
        draw_flow_rate_kg_s: param_f64(params, "draw_flow_rate_kg_s"),
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        performance_adjustment: param_f64(params, "performance_adjustment"),
        zone_type: param_str(params, "zone_type"),
        first_hour_rating_m3: param_f64(params, "first_hour_rating_m3"),
        // `element_power_w` is the per-element override channel and the
        // init reads it ahead of `heating_capacity_w`; folding the
        // capacity into it here would give the alias precedence and
        // silently drop an override of the capacity field on every home
        // this rebuild sizes. The init falls back to `heating_capacity_w`,
        // which carries the sized value.
        element_power_w: param_f64(params, "element_power_w"),
        max_setpoint_ramp_rate_c_per_min: param_f64(params, "max_setpoint_ramp_rate_c_per_min"),
        element_priority_mode: param_str(params, "element_priority_mode"),
        jacket_r_value_m2_k_w: param_f64(params, "jacket_r_value_m2_k_w"),
        max_combined_power_w: param_f64(params, "max_combined_power_w"),
        fixture_delivery_temp_c: param_f64(params, "fixture_delivery_temp_c"),
        hot_draw_temp_c: param_f64(params, "hot_draw_temp_c"),
        branch_circuit: branch_circuit_from_params(params, name)?,
    };
    Ok(EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Resistance Water Heater".to_string(),
        cfg,
    )?)
}

/// Build a `HeatPumpWaterHeaterConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_hpwh_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    let cfg = HeatPumpWaterHeaterConfig {
        equipment_id: None,
        zone_id: param_u16(params, "zone_id"),
        loop_id: param_u16(params, "loop_id"),
        tank_volume_m3: param_f64(params, "tank_volume_m3"),
        tank_height_m: param_f64(params, "tank_height_m"),
        cop: param_f64(params, "cop"),
        // The compressor's thermal capacity lives on its own field. The legacy
        // generic `heating_capacity_w` key still routes here (the HPWH config
        // never declared it), and `backup_element_power_w` is read strictly
        // from its own key so the two capacities cannot cross-wire again.
        backup_element_power_w: param_f64(params, "backup_element_power_w"),
        ua_w_per_k: param_f64(params, "ua_w_per_k"),
        setpoint_c: param_f64(params, "setpoint_c"),
        deadband_c: param_f64(params, "deadband_c"),
        max_tank_temp_c: param_f64(params, "max_tank_temp_c"),
        initial_tank_temp_c: param_f64(params, "initial_tank_temp_c"),
        tank_nodes: param_u16(params, "tank_nodes").and_then(|nodes| u8::try_from(nodes).ok()),
        tempering_valve_setpoint_c: param_f64(params, "tempering_valve_setpoint_c"),
        avg_water_draw_l_per_day: param_f64(params, "avg_water_draw_l_per_day"),
        draw_flow_rate_kg_s: param_f64(params, "draw_flow_rate_kg_s"),
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        compressor_power_w: param_f64(params, "compressor_power_w")
            .or_else(|| param_f64(params, "heating_capacity_w")),
        appliance_draw_flow_rate_source: None,
        backup_enable_offset_c: param_f64(params, "backup_enable_offset_c"),
        min_ambient_temp_c: param_f64(params, "min_ambient_temp_c"),
        max_ambient_temp_c: param_f64(params, "max_ambient_temp_c"),
        min_on_time_s: param_f64(params, "min_on_time_s"),
        min_off_time_s: param_f64(params, "min_off_time_s"),
        hp_only_mode: params.get("hp_only_mode").and_then(Value::as_bool),
        element_hp_control_mode: param_str(params, "element_hp_control_mode"),
        fan_power_w: param_f64(params, "fan_power_w"),
        parasitic_power_w: param_f64(params, "parasitic_power_w"),
        backup_efficiency: param_f64(params, "backup_efficiency"),
        shr: param_f64(params, "shr"),
        lost_heat_fraction: param_f64(params, "lost_heat_fraction"),
        wall_heat_fraction: param_f64(params, "wall_heat_fraction"),
        capacity_biquadratic_coeffs: param_biquadratic_coeffs(
            params,
            "capacity_biquadratic_coeffs",
        ),
        cop_biquadratic_coeffs: param_biquadratic_coeffs(params, "cop_biquadratic_coeffs"),
        cop_curve_is_normalized: params
            .get("cop_curve_is_normalized")
            .and_then(Value::as_bool),
        performance_adjustment: param_f64(params, "performance_adjustment"),
        zone_type: param_str(params, "zone_type"),
        first_hour_rating_m3: param_f64(params, "first_hour_rating_m3"),
        jacket_r_value_m2_k_w: param_f64(params, "jacket_r_value_m2_k_w"),
        fixture_delivery_temp_c: param_f64(params, "fixture_delivery_temp_c"),
        low_power_hpwh: params.get("low_power_hpwh").and_then(Value::as_bool),
        uniform_energy_factor: param_f64(params, "uniform_energy_factor"),
    };
    Ok(EquipmentConfig::from_typed(
        name.to_string(),
        "Heat Pump Water Heater".to_string(),
        cfg,
    )?)
}

/// Build a `TanklessWaterHeaterConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_tankless_wh_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    let cfg = TanklessWaterHeaterConfig {
        equipment_id: None,
        zone_id: param_u16(params, "zone_id"),
        loop_id: param_u16(params, "loop_id"),
        fuel_type: param_fuel(name, params)?,
        energy_factor: param_f64(params, "energy_factor"),
        uniform_energy_factor: param_f64(params, "uniform_energy_factor"),
        heating_capacity_w: param_f64(params, "heating_capacity_w"),
        setpoint_c: param_f64(params, "setpoint_c"),
        parasitic_power_w: param_f64(params, "parasitic_power_w"),
        performance_adjustment: param_f64(params, "performance_adjustment"),
        inlet_temp_c: param_f64(params, "inlet_temp_c"),
        draw_flow_rate_kg_s: param_f64(params, "draw_flow_rate_kg_s"),
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        avg_water_draw_l_per_day: param_f64(params, "avg_water_draw_l_per_day"),
        zone_type: param_str(params, "zone_type"),
        min_flow_kg_s: None,
        min_flow_gpm: None,
        fixture_delivery_temp_c: param_f64(params, "fixture_delivery_temp_c"),
    };
    Ok(EquipmentConfig::from_typed(
        name.to_string(),
        "Tankless Water Heater".to_string(),
        cfg,
    )?)
}

/// Build an `IndirectTankConfig` typed config.
///
/// # Errors
///
/// A `from_typed` failure naming the equipment and the config type.
fn try_build_indirect_tank_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    let cfg = IndirectTankConfig {
        equipment_id: None,
        zone_id: param_u16(params, "zone_id"),
        boiler_loop_id: param_u16(params, "boiler_loop_id"),
        tank_volume_m3: param_f64(params, "tank_volume_m3"),
        tank_height_m: param_f64(params, "tank_height_m"),
        ua_w_per_k: param_f64(params, "ua_w_per_k"),
        hx_ua_w_per_k: param_f64(params, "hx_ua_w_per_k"),
        setpoint_c: param_f64(params, "setpoint_c"),
        deadband_c: param_f64(params, "deadband_c"),
        max_tank_temp_c: param_f64(params, "max_tank_temp_c"),
        initial_tank_temp_c: param_f64(params, "initial_tank_temp_c"),
        tank_nodes: None,
        draw_flow_rate_kg_s: param_f64(params, "draw_flow_rate_kg_s"),
        avg_water_draw_l_per_day: param_f64(params, "avg_water_draw_l_per_day"),
        draw_flow_rate_source: None,
        mains_temp_c_source: None,
        appliance_draw_flow_rate_source: None,
        performance_adjustment: param_f64(params, "performance_adjustment"),
        zone_type: param_str(params, "zone_type"),
        first_hour_rating_m3: param_f64(params, "first_hour_rating_m3"),
        jacket_r_value_m2_k_w: param_f64(params, "jacket_r_value_m2_k_w"),
        fixture_delivery_temp_c: param_f64(params, "fixture_delivery_temp_c"),
        hot_draw_temp_c: param_f64(params, "hot_draw_temp_c"),
        boiler_loop_flow_rate_kg_s: param_f64(params, "boiler_loop_flow_rate_kg_s"),
    };
    Ok(EquipmentConfig::from_typed(
        name.to_string(),
        "Indirect Tank".to_string(),
        cfg,
    )?)
}

/// Rebuild a water heater equipment typed config using updated parameters.
///
/// Called after autosizing to replace placeholder capacities and volumes
/// with computed values. Matches on the canonical equipment name to select
/// the correct config builder. A builder failure is an error naming the
/// water heater and the failure: a rebuild that silently left the raw spec
/// (placeholder capacities and volumes) in place would run autosized
/// numbers through un-autosized equipment.
///
/// # Errors
///
/// The matched builder's own error, or the unrecognized-name error.
pub fn rebuild_wh_typed_config(
    name: &str,
    params: &Map<String, Value>,
) -> Result<EquipmentConfig, super::HpxmlError> {
    super::xml_helpers::validate_rebuild_zone_id(name, params)?;
    match name {
        "Gas Water Heater" => try_build_gas_wh_config(name, params),
        "Electric Resistance Water Heater" => try_build_elec_res_wh_config(name, params),
        "Heat Pump Water Heater" => try_build_hpwh_config(name, params),
        "Tankless Water Heater" => try_build_tankless_wh_config(name, params),
        "Indirect Tank" => try_build_indirect_tank_config(name, params),
        other => Err(super::HpxmlError::Parse(
            format!("rebuild_wh_typed_config called with unrecognized water heater name '{other}'")
                .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hpxml::parse_xml_document;
    use serde_json::Value;

    use hares_physics::units as conv;
    use hares_types::FuelType;

    use crate::defaults::DefaultsStore;

    use super::super::building::{Building, Site, SiteType, Zone};

    use super::super::test_support::captured_warnings;

    /// Build a minimal [`Building`] wrapping the details node from a parsed HPXML.
    /// Used by tests that only exercise water-heater parsing and do not provide
    /// a complete building envelope. Zones are empty so `zone_id_for_location`
    /// returns `None`, preserving the pre-fix behaviour for tests that don't set
    /// zone topology.
    fn building_for_test(root: &XmlNode) -> Building {
        let details = root
            .path(&[&BUILDING, &BUILDING_DETAILS])
            .cloned()
            .unwrap_or_else(|| root.clone());
        Building {
            site: Site {
                elevation_m: None,
                site_type: Some(SiteType::Suburban),
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            // Every HPXML building has its conditioned zone.
            zones: vec![Zone {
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
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            }],
            boundaries: vec![],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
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
            details_xml: details,
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: crate::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    #[test]
    fn propane_storage_water_heater_maps_to_gas_class() {
        let name = canonical_water_heater_name("storage water heater", FuelType::Propane)
            .expect("propane storage WH should map to gas class");
        assert_eq!(name, "Gas Water Heater");
    }

    /// The post-autosize typed-config rebuild keeps the loop id each
    /// water-heater class was wired or allocated: every builder reads it
    /// from the raw parameters under the key the wiring pass and the loop
    /// allocator mirror it into (`loop_id` for the water-heater classes,
    /// `boiler_loop_id` for the indirect tank).
    #[test]
    fn rebuild_keeps_the_params_loop_id_for_every_water_heater_class() {
        for (name, key) in [
            ("Gas Water Heater", "loop_id"),
            ("Electric Resistance Water Heater", "loop_id"),
            ("Tankless Water Heater", "loop_id"),
            ("Heat Pump Water Heater", "loop_id"),
            ("Indirect Tank", "boiler_loop_id"),
        ] {
            let mut params = serde_json::Map::new();
            params.insert(
                key.to_string(),
                serde_json::Value::Number(serde_json::Number::from(3_u16)),
            );
            let cfg = rebuild_wh_typed_config(name, &params)
                .unwrap_or_else(|e| panic!("{name} rebuilds from params: {e}"));
            let loop_id = match name {
                "Indirect Tank" => {
                    cfg.typed::<IndirectTankConfig>()
                        .expect("indirect tank config")
                        .boiler_loop_id
                }
                "Gas Water Heater" => {
                    cfg.typed::<GasWaterHeaterConfig>()
                        .expect("gas wh config")
                        .loop_id
                }
                "Electric Resistance Water Heater" => {
                    cfg.typed::<ElectricResistanceWaterHeaterConfig>()
                        .expect("electric resistance wh config")
                        .loop_id
                }
                "Tankless Water Heater" => {
                    cfg.typed::<TanklessWaterHeaterConfig>()
                        .expect("tankless wh config")
                        .loop_id
                }
                "Heat Pump Water Heater" => {
                    cfg.typed::<HeatPumpWaterHeaterConfig>()
                        .expect("heat pump wh config")
                        .loop_id
                }
                other => panic!("unmatched water heater class: {other}"),
            };
            assert_eq!(
                loop_id,
                Some(3),
                "{name} rebuild keeps the params {key} it was wired or allocated"
            );
        }
    }

    /// Without a loop id in the parameters the rebuild leaves the field
    /// unset, exactly as before the id ever travelled there.
    #[test]
    fn rebuild_without_a_params_loop_id_leaves_it_none() {
        for (name, key) in [
            ("Gas Water Heater", "loop_id"),
            ("Electric Resistance Water Heater", "loop_id"),
            ("Tankless Water Heater", "loop_id"),
            ("Heat Pump Water Heater", "loop_id"),
            ("Indirect Tank", "boiler_loop_id"),
        ] {
            let params = serde_json::Map::new();
            let cfg = rebuild_wh_typed_config(name, &params)
                .unwrap_or_else(|e| panic!("{name} rebuilds from params: {e}"));
            let loop_id = match name {
                "Indirect Tank" => {
                    cfg.typed::<IndirectTankConfig>()
                        .expect("indirect tank config")
                        .boiler_loop_id
                }
                "Gas Water Heater" => {
                    cfg.typed::<GasWaterHeaterConfig>()
                        .expect("gas wh config")
                        .loop_id
                }
                "Electric Resistance Water Heater" => {
                    cfg.typed::<ElectricResistanceWaterHeaterConfig>()
                        .expect("electric resistance wh config")
                        .loop_id
                }
                "Tankless Water Heater" => {
                    cfg.typed::<TanklessWaterHeaterConfig>()
                        .expect("tankless wh config")
                        .loop_id
                }
                "Heat Pump Water Heater" => {
                    cfg.typed::<HeatPumpWaterHeaterConfig>()
                        .expect("heat pump wh config")
                        .loop_id
                }
                other => panic!("unmatched water heater class: {other}"),
            };
            assert_eq!(
                loop_id, None,
                "{name} rebuild with no {key} param leaves the loop id unset"
            );
        }
    }

    /// A rebuild error is the builder's own named error or the dispatch's
    /// unrecognized-name error: the dispatch's former `None` (which
    /// silently downgraded the spec to its raw parameters) is gone, and a
    /// rebuild that fails construction names the water heater.
    #[test]
    fn wh_typed_config_rebuild_error_fails_construction() {
        // The unknown-name error names the name (the dispatch's own arm).
        let err = rebuild_wh_typed_config("Not A Water Heater", &Map::new())
            .expect_err("an unrecognized name is an error naming it");
        assert!(
            err.to_string().contains("Not A Water Heater"),
            "the error names the water heater, got: {err}"
        );
    }

    /// The autosize rebuild reads `fuel_type` fail-closed: absent and
    /// JSON-null default to gas, a supported string (including the serde
    /// wood-pellet spellings) resolves, and a non-string or unrecognized
    /// fuel is a `Parse` naming the equipment, key, received value, and
    /// underlying cause.
    #[test]
    fn wh_rebuild_reads_fuel_type_fail_closed() {
        // Absent and JSON-null default to Gas.
        for absent in [None, Some(Value::Null)] {
            let mut params = Map::new();
            if let Some(v) = absent {
                params.insert("fuel_type".to_string(), v);
            }
            let cfg = rebuild_wh_typed_config("Gas Water Heater", &params)
                .expect("an absent fuel_type rebuilds");
            let typed = cfg.typed::<GasWaterHeaterConfig>().expect("gas wh config");
            assert_eq!(typed.fuel_type, FuelType::Gas);
        }

        // Supported strings, including the wood-pellet round-trip spellings.
        for (raw, want) in [
            ("gas", FuelType::Gas),
            ("natural gas", FuelType::Gas),
            ("propane", FuelType::Propane),
            ("electricity", FuelType::Electric),
            ("woodpellet", FuelType::WoodPellet),
            ("wood_pellet", FuelType::WoodPellet),
            ("wood pellet", FuelType::WoodPellet),
        ] {
            let mut params = Map::new();
            params.insert("fuel_type".to_string(), json!(raw));
            let cfg = rebuild_wh_typed_config("Gas Water Heater", &params)
                .unwrap_or_else(|e| panic!("fuel_type {raw} rebuilds: {e}"));
            let typed = cfg.typed::<GasWaterHeaterConfig>().expect("gas wh config");
            assert_eq!(typed.fuel_type, want, "fuel_type {raw}");
        }

        // Malformed values fail with a Parse naming equipment, key, and value.
        for bad in [json!("district heating"), json!(3), json!(true)] {
            let mut params = Map::new();
            params.insert("fuel_type".to_string(), bad.clone());
            let err = rebuild_wh_typed_config("Gas Water Heater", &params)
                .expect_err("a malformed fuel_type must fail the rebuild");
            let message = err.to_string();
            assert!(
                matches!(&err, super::super::HpxmlError::Parse(_))
                    && message.contains("Gas Water Heater")
                    && message.contains("fuel_type")
                    && message.contains(&bad.to_string()),
                "bad fuel_type {bad}: got {message}"
            );
        }
    }

    /// The rebuild validates the original zone parameter before a typed `u16`
    /// conversion can truncate it or a wrong type can read as an absent zone.
    #[test]
    fn wh_rebuild_rejects_malformed_zone_id_params() {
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
            params.insert("zone_id".to_string(), bad.clone());

            let err = rebuild_wh_typed_config("Gas Water Heater", &params)
                .expect_err("a malformed zone id must fail the rebuild");
            let message = err.to_string();
            assert!(
                matches!(&err, super::super::HpxmlError::Parse(_))
                    && message.contains("Gas Water Heater")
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
            params.insert("zone_id".to_string(), zone.clone());

            let rebuilt = rebuild_wh_typed_config("Gas Water Heater", &params)
                .expect("a valid or null zone id rebuilds");
            let cfg = rebuilt
                .typed::<GasWaterHeaterConfig>()
                .expect("gas wh config");
            assert_eq!(cfg.zone_id, expected, "zone_id {zone}");
        }
    }

    /// The post-autosize rebuild leaves the resistance water heater's
    /// `element_power_w` absent when the parameters carry only the
    /// capacity: the per-element channel is the override channel the init
    /// reads ahead of `heating_capacity_w`, so folding the sized capacity
    /// into it would give the alias precedence and silently drop an
    /// override of the capacity field (the init falls back to
    /// `heating_capacity_w`, which carries the same sized value). An
    /// explicit `element_power_w` parameter is the override channel's own
    /// entry and lands as itself.
    #[test]
    fn rebuild_leaves_the_element_channel_absent_for_the_capacity_to_carry() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), serde_json::json!(5_500.0));
        let cfg = rebuild_wh_typed_config("Electric Resistance Water Heater", &params)
            .expect("the resistance water heater rebuilds from params");
        let typed = cfg
            .typed::<ElectricResistanceWaterHeaterConfig>()
            .expect("electric resistance wh config");
        assert_eq!(
            typed.element_power_w, None,
            "the rebuild must not fold the capacity into the override channel"
        );
        assert_eq!(
            typed.heating_capacity_w,
            Some(5_500.0),
            "the sized capacity stays the live channel the init falls back to"
        );

        let mut explicit = Map::new();
        explicit.insert("element_power_w".to_string(), serde_json::json!(4_200.0));
        let cfg = rebuild_wh_typed_config("Electric Resistance Water Heater", &explicit)
            .expect("the resistance water heater rebuilds from params");
        let typed = cfg
            .typed::<ElectricResistanceWaterHeaterConfig>()
            .expect("electric resistance wh config");
        assert_eq!(
            typed.element_power_w,
            Some(4_200.0),
            "an explicit element_power_w parameter is the override channel's own entry"
        );
        assert_eq!(
            typed.heating_capacity_w, None,
            "the explicit element channel does not fabricate a capacity"
        );
    }

    /// Every type/fuel combination `canonical_water_heater_name` accepts
    /// resolves to its UA category without the unrecognized-combination
    /// warning: the named arms cover the known classes, so the catch-all's
    /// warning only fires for genuinely unrecognized input. The indirect
    /// tank (both combi types) is the class that previously warned on
    /// every file that resolved it.
    #[test]
    fn wh_category_warns_only_on_genuinely_unrecognized_combinations() {
        let recognized: &[(&str, FuelType, WhCategory)] = &[
            (
                "heat pump water heater",
                FuelType::Electric,
                WhCategory::HeatPump,
            ),
            (
                "instantaneous water heater",
                FuelType::Electric,
                WhCategory::Instantaneous,
            ),
            (
                "instantaneous water heater",
                FuelType::Propane,
                WhCategory::Instantaneous,
            ),
            (
                "storage water heater",
                FuelType::Electric,
                WhCategory::StorageElectric,
            ),
            (
                "storage water heater",
                FuelType::Gas,
                WhCategory::StorageGas,
            ),
            (
                "space-heating boiler with storage tank",
                FuelType::Gas,
                WhCategory::StorageGas,
            ),
            (
                "space-heating boiler with tankless coil",
                FuelType::Gas,
                WhCategory::StorageGas,
            ),
        ];
        for (wh_type, fuel, expected) in recognized {
            let category = captured_warnings(|| {
                let resolved = wh_category(wh_type, *fuel);
                assert_eq!(
                    resolved, *expected,
                    "{wh_type}/{fuel:?} resolves to its named category"
                );
            });
            assert!(
                !category.contains("Unrecognized water heater type/fuel"),
                "{wh_type}/{fuel:?} is a recognized combination and must not warn, got: {category}"
            );
        }

        let unknown = captured_warnings(|| {
            let category = wh_category("solar thermal", FuelType::Gas);
            assert_eq!(
                category,
                WhCategory::StorageGas,
                "genuinely unrecognized combinations keep the StorageGas default"
            );
        });
        assert!(
            unknown.contains("Unrecognized water heater type/fuel"),
            "a genuinely unrecognized combination still warns, got: {unknown}"
        );
    }

    /// Resolving an indirect-tank file warns nothing about its type/fuel
    /// combination: the class is a recognized combination, and the
    /// catch-all's warning never reaches an indirect-tank file.
    #[test]
    fn indirect_tank_file_emits_no_unrecognized_combination_warning() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <TankVolume>40</TankVolume>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        let log = captured_warnings(|| {
            resolve_water_heaters(
                &building,
                building.climate_zone_iecc.as_deref(),
                &DefaultsStore::empty(),
                &mut specs,
                None,
                &mut Vec::new(),
            )
            .expect("combi boiler with storage tank must resolve successfully");
        });
        assert!(
            !log.contains("Unrecognized water heater type/fuel"),
            "an indirect-tank file must not warn about its type/fuel combination, got: {log}"
        );
        assert!(
            specs.iter().any(|s| s.name == "Indirect Tank"),
            "the file still resolves to the Indirect Tank spec"
        );
    }

    #[test]
    fn typed_spec_serializes_canonical_fields() {
        let cfg = GasWaterHeaterConfig {
            fan_power_w: None,
            equipment_id: None,
            zone_id: Some(2),
            loop_id: Some(3),
            fuel_type: FuelType::Propane,
            tank_volume_m3: Some(0.151),
            tank_height_m: Some(1.2),
            energy_factor: Some(0.78),
            uniform_energy_factor: Some(0.81),
            heating_capacity_w: Some(11_000.0),
            ua_w_per_k: Some(2.5),
            setpoint_c: Some(51.67),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            avg_water_draw_l_per_day: Some(227.0),
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            pilot_power_w: None,
            flue_loss_fraction: None,
            skin_loss_fraction: None,
            ignition_type: None,
            performance_adjustment: Some(0.92),
            zone_type: Some("conditioned".to_string()),
            first_hour_rating_m3: Some(0.2),
            jacket_r_value_m2_k_w: None,
            conversion_efficiency: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            pilot_fraction_to_tank: None,
        };
        let spec = typed_spec(
            "Gas Water Heater".to_string(),
            FuelType::Propane,
            cfg,
            &DefaultsStore::empty(),
        )
        .unwrap();
        assert!(
            spec.typed_config
                .as_ref()
                .expect("typed payload")
                .is_typed()
        );
        assert_eq!(
            spec.parameters.get("fuel_type").and_then(Value::as_str),
            Some("Propane")
        );
        assert_eq!(
            spec.parameters
                .get("avg_water_draw_l_per_day")
                .and_then(Value::as_f64),
            Some(227.0)
        );
    }

    #[test]
    fn typed_spec_preserves_explicit_none_schedule_sources() {
        let cfg = ElectricResistanceWaterHeaterConfig {
            equipment_id: None,
            zone_id: None,
            loop_id: None,
            tank_volume_m3: None,
            tank_height_m: None,
            energy_factor: None,
            uniform_energy_factor: None,
            heating_capacity_w: None,
            ua_w_per_k: None,
            setpoint_c: Some(51.67),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            element_power_w: None,
            max_setpoint_ramp_rate_c_per_min: None,
            element_priority_mode: None,
            jacket_r_value_m2_k_w: None,
            max_combined_power_w: None,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            branch_circuit: None,
        };
        let spec = typed_spec(
            "Electric Resistance Water Heater".to_string(),
            FuelType::Electric,
            cfg,
            &DefaultsStore::empty(),
        )
        .unwrap();
        assert_eq!(
            spec.parameters.get("draw_flow_rate_source"),
            Some(&Value::Null)
        );
        assert_eq!(
            spec.parameters.get("mains_temp_c_source"),
            Some(&Value::Null)
        );
        let typed_cfg: ElectricResistanceWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed resistance config")
            .typed()
            .expect("typed resistance decode");
        assert!(typed_cfg.draw_flow_rate_source.is_none());
        assert!(typed_cfg.mains_temp_c_source.is_none());
    }

    #[test]
    fn resolve_water_heaters_parses_realistic_tankless_xml() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <extension>
                      <WaterFixturesUsageMultiplier>1.05</WaterFixturesUsageMultiplier>
                    </extension>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                      <PerformanceAdjustment>0.93</PerformanceAdjustment>
                      <Location>attic</Location>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let spec = specs
            .iter()
            .find(|s| s.name == "Tankless Water Heater")
            .expect("tankless spec must be emitted");
        let cfg: TanklessWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed tankless config");

        assert_eq!(cfg.setpoint_c, Some(conv::temperature_f_to_c(120.0)));
        assert_eq!(cfg.performance_adjustment, Some(0.93));
        assert!(
            cfg.avg_water_draw_l_per_day
                .expect("avg draw should be derived")
                > 0.0
        );
        assert!(cfg.draw_flow_rate_source.is_none());
        assert!(cfg.mains_temp_c_source.is_none());
    }

    #[test]
    fn gas_tankless_parasitic_power_computed_from_hpxml_bedrooms() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>4</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        let expected_w = 5.0 + 60.0 * 0.0462_f64;
        assert_eq!(
            cfg.parasitic_power_w,
            Some(expected_w),
            "gas tankless parasitic for 4 bedrooms must be {expected_w} W"
        );
    }

    #[test]
    fn gas_tankless_parasitic_power_falls_back_to_data_patches() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let patches = HpxmlDataPatches {
            number_of_bedrooms: Some(5.0),
        };

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            Some(&patches),
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        let expected_w = 5.0 + 60.0 * 0.0529_f64;
        assert_eq!(
            cfg.parasitic_power_w,
            Some(expected_w),
            "gas tankless parasitic for 5 bedrooms from patches must be {expected_w} W"
        );
    }

    #[test]
    fn gas_tankless_parasitic_power_uses_the_stated_bedroom_count() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>2</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        let expected_w = 5.0 + 60.0 * 0.0333_f64;
        assert_eq!(
            cfg.parasitic_power_w,
            Some(expected_w),
            "gas tankless parasitic at the stated 2 bedrooms must be {expected_w} W"
        );
    }

    /// A tankless water heater with no stated bedroom count fails the
    /// resolve naming the field: the RESNET 301 on-time table is indexed
    /// by the bedroom count and the field is required input (OCHRE reads
    /// it with a direct index, hpxml.py:263); no count is substituted for
    /// it.
    #[test]
    fn gas_tankless_without_a_bedroom_count_errors_naming_the_field() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        let err = resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect_err("an absent NumberofBedrooms must fail the water-heater resolve");
        assert!(
            err.to_string().contains("NumberofBedrooms"),
            "the error names the required field: {err}"
        );
    }

    #[test]
    fn electric_tankless_parasitic_power_is_none() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        assert!(
            cfg.parasitic_power_w.is_none(),
            "electric tankless must not have parasitic_power_w"
        );
    }

    /// Resolve the tankless config for an HPXML instantaneous unit of the
    /// given fuel with three bedrooms and an optional `NumberofResidents`.
    fn resolve_tankless_config(fuel: &str, n_residents: Option<u32>) -> TanklessWaterHeaterConfig {
        let occupancy_xml = match n_residents {
            Some(n) => format!(
                "<BuildingOccupancy><NumberofResidents>{n}</NumberofResidents></BuildingOccupancy>"
            ),
            None => String::new(),
        };
        let xml = format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    {occupancy_xml}
                    <BuildingConstruction>
                      <ResidentialFacilityType>single-family detached</ResidentialFacilityType>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>{fuel}</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
        );
        let root = parse_xml_document(&xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config")
    }

    /// Propane and fuel-oil instantaneous units carry the same OCHRE
    /// bedroom-indexed combustion standby parasitic as natural gas: OCHRE
    /// assigns `5 + 60 * on_time_frac` to every non-electric instantaneous
    /// unit (`ochre/utils/hpxml.py:1188-1190`).
    #[test]
    fn combustion_tankless_parasitic_power_covers_propane_and_oil() {
        let expected_w = 5.0 + 60.0 * 0.0397_f64;
        for fuel in ["propane", "fuel oil"] {
            let cfg = resolve_tankless_config(fuel, None);
            assert_eq!(
                cfg.parasitic_power_w,
                Some(expected_w),
                "{fuel} tankless must receive the OCHRE bedroom-indexed parasitic"
            );
        }
    }

    /// OCHRE indexes `5 + 60 * on_time_frac` by the raw `NumberofBedrooms`
    /// (`ochre/utils/hpxml.py:1031-1032,1189`), while average daily hot-water
    /// draw uses the occupancy-adjusted bedroom count. For a three-bedroom
    /// detached home with three residents, the adjusted count is
    /// `-1.47 + 1.69 * 3 = 3.6` (rounds to 4, which would give `7.772 W`),
    /// whereas the raw bedroom count keeps standby parasitic power at `7.382 W`.
    #[test]
    fn resolved_standby_parasitic_uses_the_raw_bedroom_count() {
        let expected_raw_w = 5.0 + 60.0 * 0.0397_f64;
        for fuel in ["natural gas", "propane", "fuel oil"] {
            let no_residents = resolve_tankless_config(fuel, None);
            let three_residents = resolve_tankless_config(fuel, Some(3));

            let p_no_res = no_residents
                .parasitic_power_w
                .expect("combustion tankless resolves parasitic power");
            let p_three_res = three_residents
                .parasitic_power_w
                .expect("resident-bearing combustion tankless resolves parasitic power");

            assert!(
                (p_no_res - expected_raw_w).abs() < 1e-9,
                "{fuel}: three-bedroom sample must resolve OCHRE's 7.382 W, got {p_no_res}"
            );
            assert!(
                (p_three_res - p_no_res).abs() < 1e-9,
                "{fuel}: standby parasitic must follow the raw bedroom count, not the adjusted \
                 count: no-residents {p_no_res} W vs three-residents {p_three_res} W"
            );

            let draw_no_res = no_residents
                .avg_water_draw_l_per_day
                .expect("resident-free draw resolves");
            let draw_three_res = three_residents
                .avg_water_draw_l_per_day
                .expect("resident-bearing draw resolves");
            assert!(
                draw_three_res > draw_no_res,
                "{fuel}: average water draw must still use the occupancy-adjusted bedroom count \
                 (3.6 > 3.0): no-residents {draw_no_res} L/day vs three-residents {draw_three_res} L/day"
            );
        }
    }

    /// The post-autosize typed-config rebuild preserves the fixture delivery
    /// temperature it was configured with.
    #[test]
    fn rebuild_preserves_the_tankless_fixture_delivery_temp_c() {
        let mut params = serde_json::Map::new();
        params.insert(
            "fixture_delivery_temp_c".to_string(),
            serde_json::json!(43.5),
        );
        let cfg = rebuild_wh_typed_config("Tankless Water Heater", &params)
            .expect("tankless rebuilds from params");
        let typed: TanklessWaterHeaterConfig = cfg.typed().expect("tankless config");
        assert_eq!(typed.fixture_delivery_temp_c, Some(43.5));
    }

    /// An HPXML whose construction names no NumberofBedrooms fails the
    /// extract naming the field: the tank volume and the first-hour rating
    /// are sized by it and OCHRE reads it with a direct index (hpxml.py:263).
    #[test]
    fn a_bedroom_count_without_numberofbedrooms_errors_naming_the_field() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let err = extract_bedroom_count(&building, None)
            .expect_err("an absent NumberofBedrooms must fail the extract");
        assert!(
            err.to_string().contains("NumberofBedrooms"),
            "the error names the required field: {err}"
        );

        // A data patch satisfies the requirement when the HPXML field is
        // absent.
        let patches = HpxmlDataPatches {
            number_of_bedrooms: Some(4.0),
        };
        assert_eq!(
            extract_bedroom_count(&building, Some(&patches)).expect("the patch supplies the count"),
            4.0
        );
    }

    /// A malformed `NumberofBedrooms` fails `extract_bedroom_count` with a
    /// `Parse` naming the element and raw text, rather than reading as absent
    /// and falling back to data patches or a missing-field error.
    #[test]
    fn malformed_bedroom_count_fails_closed() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>three</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let err = extract_bedroom_count(&building, None)
            .expect_err("a malformed NumberofBedrooms must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("NumberofBedrooms") && message.contains("three"),
            "the error must name the element and raw text, got: {message}"
        );
    }

    #[test]
    fn hpxml_bedrooms_take_priority_over_data_patches() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>4</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let patches = HpxmlDataPatches {
            number_of_bedrooms: Some(1.0),
        };

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            Some(&patches),
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        let expected_w = 5.0 + 60.0 * 0.0462_f64;
        assert_eq!(
            cfg.parasitic_power_w,
            Some(expected_w),
            "HPXML bedrooms=4 must beat patches bedrooms=1; expected {expected_w} W for 4 beds"
        );
    }

    #[test]
    fn fractional_bedrooms_rounded_to_nearest_integer() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3.7</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.91</EnergyFactor>
                      <HeatingCapacity>45000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let cfg: TanklessWaterHeaterConfig = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("tankless spec must be emitted")
            .typed_config
            .as_ref()
            .expect("typed config")
            .typed()
            .expect("tankless config");

        let expected_w = 5.0 + 60.0 * 0.0462_f64;
        assert_eq!(
            cfg.parasitic_power_w,
            Some(expected_w),
            "fractional 3.7 bedrooms must round to 4; expected {expected_w} W"
        );
    }

    #[test]
    fn invalid_water_heater_fuel_is_rejected() {
        let wh = XmlNode {
            name: "WaterHeatingSystem".to_string(),
            attrs: Default::default(),
            text: String::new(),
            children: vec![
                XmlNode {
                    name: "FuelType".to_string(),
                    attrs: Default::default(),
                    text: "mystery-fuel".to_string(),
                    children: vec![],
                },
                XmlNode {
                    name: "WaterHeaterType".to_string(),
                    attrs: Default::default(),
                    text: "storage water heater".to_string(),
                    children: vec![],
                },
            ],
        };

        let err = parse_water_heater_fuel(&wh, "storage water heater")
            .expect_err("invalid fuel must be rejected");
        assert!(err.to_string().contains("unsupported FuelType"));
    }

    #[test]
    fn parse_water_heater_fuel_none_maps_to_none() {
        let result = parse_water_heater_fuel_from_str("none");
        assert!(
            result.is_ok(),
            "\"none\" is a valid HPXML fuel type and must map to FuelType::None"
        );
        assert_eq!(result.unwrap(), FuelType::None);
    }

    #[test]
    fn jacket_r_value_parsed_and_converted_to_si() {
        let r_ip = 5.0_f64;
        let expected_si = conv::r_value_ip_to_si(r_ip);

        let xml = format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <EnergyFactor>0.92</EnergyFactor>
                      <WaterHeaterInsulation>
                        <Jacket>
                          <JacketRValue>{r_ip}</JacketRValue>
                        </Jacket>
                      </WaterHeaterInsulation>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        );
        let root = parse_xml_document(&xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let spec = specs
            .iter()
            .find(|s| s.name == "Electric Resistance Water Heater")
            .expect("ERWH spec must be emitted");
        let cfg: ElectricResistanceWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed ERWH config");

        let jacket_si = cfg
            .jacket_r_value_m2_k_w
            .expect("jacket_r_value_m2_k_w must be populated");
        assert!(
            (jacket_si - expected_si).abs() < 1e-9,
            "expected {expected_si} m²·K/W, got {jacket_si}"
        );
    }

    #[test]
    fn jacket_r_value_absent_yields_none() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <EnergyFactor>0.92</EnergyFactor>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let spec = specs
            .iter()
            .find(|s| s.name == "Electric Resistance Water Heater")
            .expect("ERWH spec must be emitted");
        let cfg: ElectricResistanceWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed ERWH config");

        assert!(
            cfg.jacket_r_value_m2_k_w.is_none(),
            "jacket_r_value_m2_k_w must be None when HPXML element is absent"
        );
    }

    fn gas_wh_xml_with_capacity(capacity: &str) -> String {
        format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <EnergyFactor>0.59</EnergyFactor>
                      {capacity}
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        )
    }

    fn gas_wh_xml_with_ignition(ignition_type: Option<&str>) -> String {
        let ignition_elem = ignition_type
            .map(|v| format!("                      <IgnitionType>{v}</IgnitionType>\n"))
            .unwrap_or_default();
        format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <EnergyFactor>0.59</EnergyFactor>
                      <HeatingCapacity>36000</HeatingCapacity>
{ignition_elem}
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        )
    }

    fn parse_gas_wh_result(xml: &str) -> Result<GasWaterHeaterConfig, crate::hpxml::HpxmlError> {
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )?;
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Water Heater")
            .expect("Gas Water Heater spec must be emitted");
        Ok(spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed GasWaterHeaterConfig"))
    }

    fn parse_gas_wh_config(xml: &str) -> GasWaterHeaterConfig {
        parse_gas_wh_result(xml).expect("water heaters must resolve")
    }

    #[test]
    fn gas_water_heater_default_and_explicit_btu_h_preserve_ua_bits() {
        let default = parse_gas_wh_config(&gas_wh_xml_with_capacity(
            "<HeatingCapacity>250000</HeatingCapacity>",
        ));
        let explicit = parse_gas_wh_config(&gas_wh_xml_with_capacity(
            "<HeatingCapacity units=\"Btu/h\">250000</HeatingCapacity>",
        ));

        assert_eq!(default.heating_capacity_w, explicit.heating_capacity_w);
        assert_eq!(default.ua_w_per_k, explicit.ua_w_per_k);
        assert_eq!(
            default.conversion_efficiency,
            explicit.conversion_efficiency
        );
    }

    #[test]
    fn gas_water_heater_watt_capacity_feeds_the_same_ua_as_native_btu_h() {
        let watts = parse_gas_wh_config(&gas_wh_xml_with_capacity(
            "<HeatingCapacity units=\"W\">18000</HeatingCapacity>",
        ));
        let kilowatts = parse_gas_wh_config(&gas_wh_xml_with_capacity(
            "<HeatingCapacity units=\"kW\">18</HeatingCapacity>",
        ));
        let native_equivalent = parse_gas_wh_config(&gas_wh_xml_with_capacity(&format!(
            "<HeatingCapacity>{}</HeatingCapacity>",
            conv::power_w_to_btu_h(18_000.0)
        )));

        assert_eq!(watts.heating_capacity_w, Some(18_000.0));
        assert_eq!(kilowatts.heating_capacity_w, watts.heating_capacity_w);
        assert_eq!(kilowatts.ua_w_per_k, watts.ua_w_per_k);
        assert_eq!(watts.ua_w_per_k, native_equivalent.ua_w_per_k);
        assert_eq!(
            watts.conversion_efficiency,
            native_equivalent.conversion_efficiency
        );
    }

    #[test]
    fn hpxml_electronic_ignition_type_is_parsed() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_ignition(Some("electronic ignition")));
        assert_eq!(
            cfg.ignition_type.as_deref(),
            Some("electronic ignition"),
            "IgnitionType 'electronic ignition' must be forwarded to config"
        );
    }

    #[test]
    fn hpxml_standing_pilot_ignition_type_is_parsed() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_ignition(Some("standing pilot")));
        assert_eq!(
            cfg.ignition_type.as_deref(),
            Some("standing pilot"),
            "IgnitionType 'standing pilot' must be forwarded to config"
        );
    }

    #[test]
    fn hpxml_absent_ignition_type_yields_none() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_ignition(None));
        assert!(
            cfg.ignition_type.is_none(),
            "absent IgnitionType must yield None in config"
        );
    }

    fn gas_wh_xml_with_pilot_power(pilot_power_elem: &str) -> String {
        format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <EnergyFactor>0.59</EnergyFactor>
                      <HeatingCapacity>36000</HeatingCapacity>
                      {pilot_power_elem}
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        )
    }

    #[test]
    fn pilot_power_without_units_defaults_to_btu_h_and_converts_to_watts() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_pilot_power("<PilotPower>600</PilotPower>"));
        let expected_w = 600.0 * 0.293_071_07;
        let pw = cfg
            .pilot_power_w
            .expect("pilot_power_w must be set when PilotPower is in HPXML");
        assert!(
            (pw - expected_w).abs() < 0.01,
            "PilotPower=600 BTU/h must convert to ~{expected_w:.2} W, got {pw:.2}"
        );
    }

    #[test]
    fn pilot_power_with_explicit_btuh_units_converts_to_watts() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_pilot_power(
            r#"<PilotPower units="Btuh">500</PilotPower>"#,
        ));
        let expected_w = 500.0 * 0.293_071_07;
        let pw = cfg
            .pilot_power_w
            .expect("pilot_power_w must be set for units=\"Btuh\"");
        assert!(
            (pw - expected_w).abs() < 0.01,
            "PilotPower=500 Btuh must convert to ~{expected_w:.2} W, got {pw:.2}"
        );
    }

    #[test]
    fn pilot_power_with_explicit_watt_units_passes_through_unconverted() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_pilot_power(
            r#"<PilotPower units="W">150</PilotPower>"#,
        ));
        assert_eq!(
            cfg.pilot_power_w,
            Some(150.0),
            "PilotPower with units=\"W\" must be taken as SI watts without conversion"
        );
    }

    #[test]
    fn pilot_power_unit_aliases_resolve_case_insensitively() {
        for (units, value, expected_w) in [
            ("bTuH", 500.0, conv::power_btu_h_to_w(500.0)),
            ("btu/h", 500.0, conv::power_btu_h_to_w(500.0)),
            ("BtU/Hr", 500.0, conv::power_btu_h_to_w(500.0)),
            ("Btu/hour", 500.0, conv::power_btu_h_to_w(500.0)),
            ("kBtu/h", 0.5, conv::power_btu_h_to_w(500.0)),
            ("kBtuh", 0.5, conv::power_btu_h_to_w(500.0)),
            ("kBtu/hr", 0.5, conv::power_btu_h_to_w(500.0)),
            ("kBtu/hour", 0.5, conv::power_btu_h_to_w(500.0)),
            ("w", 500.0, 500.0),
            ("watt", 500.0, 500.0),
            ("WaTtS", 500.0, 500.0),
            ("kW", 0.5, 500.0),
            ("kilowatt", 0.5, 500.0),
            ("kilowatts", 0.5, 500.0),
            ("  W  ", 500.0, 500.0),
            ("  Btu/hr ", 500.0, conv::power_btu_h_to_w(500.0)),
        ] {
            let cfg = parse_gas_wh_config(&gas_wh_xml_with_pilot_power(&format!(
                r#"<PilotPower units="{units}">{value}</PilotPower>"#
            )));
            let actual_w = cfg
                .pilot_power_w
                .unwrap_or_else(|| panic!("units {units:?} must resolve to pilot power"));
            assert!(
                (actual_w - expected_w).abs() <= 1e-12,
                "units {units:?}: expected {expected_w} W, got {actual_w} W"
            );
        }
    }

    /// The legacy `unit` attribute alias is honoured through the canonical
    /// `units_attr` helper rather than silently falling back to Btu/h.
    #[test]
    fn pilot_power_legacy_unit_attribute_alias_is_honoured() {
        for (unit, value, expected_w) in [
            ("W", 500.0, 500.0),
            ("  W  ", 500.0, 500.0),
            ("kW", 0.5, 500.0),
            ("Btu/hr", 500.0, conv::power_btu_h_to_w(500.0)),
            ("kBtu/h", 0.5, conv::power_btu_h_to_w(500.0)),
        ] {
            let cfg = parse_gas_wh_config(&gas_wh_xml_with_pilot_power(&format!(
                r#"<PilotPower unit="{unit}">{value}</PilotPower>"#
            )));
            let actual_w = cfg
                .pilot_power_w
                .unwrap_or_else(|| panic!("unit {unit:?} must resolve to pilot power"));
            assert!(
                (actual_w - expected_w).abs() <= 1e-12,
                "unit {unit:?}: expected {expected_w} W, got {actual_w} W"
            );
        }

        // An unrecognized value in the legacy `unit` attribute also fails
        // closed with the system-identifying InvalidField diagnostic.
        let err = parse_gas_wh_result(&gas_wh_xml_with_pilot_power(
            r#"<PilotPower unit="Therms/hr">600</PilotPower>"#,
        ))
        .expect_err("unknown legacy unit attribute must fail closed");
        match err {
            crate::hpxml::HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                ..
            } => {
                assert_eq!(path, "WaterHeatingSystem/PilotPower");
                assert_eq!(system_kind, "Water Heating System");
                assert_eq!(system_id, "wh1");
                assert_eq!(value_received, "Therms/hr");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// An unrecognized `units` attribute fails closed with `InvalidField`
    /// naming the system, field path, received units, and accepted set:
    /// under the standing-pilot default a silent `None` would substitute a
    /// plausible pilot power for malformed external XML.
    #[test]
    fn pilot_power_with_unknown_units_is_rejected() {
        let err = parse_gas_wh_result(&gas_wh_xml_with_pilot_power(
            r#"<PilotPower units="therms">600</PilotPower>"#,
        ))
        .expect_err("PilotPower with unrecognized units must fail closed");
        match err {
            crate::hpxml::HpxmlError::InvalidField {
                path,
                system_kind,
                system_id,
                value_received,
                reason,
            } => {
                assert_eq!(path, "WaterHeatingSystem/PilotPower");
                assert_eq!(system_kind, "Water Heating System");
                assert_eq!(system_id, "wh1");
                assert_eq!(value_received, "therms");
                let reason = reason.as_ref();
                assert!(
                    reason.contains("Btuh") && reason.contains("W"),
                    "the reason must name the accepted units, got: {reason}"
                );
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// The error reports the `units` attribute exactly as it appeared in the
    /// file, not a normalized form, so the operator can find the offending
    /// markup.
    #[test]
    fn pilot_power_unknown_units_are_reported_as_received() {
        let err = parse_gas_wh_result(&gas_wh_xml_with_pilot_power(
            r#"<PilotPower units="kWh/year">600</PilotPower>"#,
        ))
        .expect_err("PilotPower with unrecognized units must fail closed");
        match err {
            crate::hpxml::HpxmlError::InvalidField { value_received, .. } => {
                assert_eq!(value_received, "kWh/year");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    #[test]
    fn pilot_power_unknown_units_without_system_id_name_the_unknown_system() {
        let xml = gas_wh_xml_with_pilot_power(r#"<PilotPower units="therms">600</PilotPower>"#)
            .replace(r#"<SystemIdentifier id="wh1"/>"#, "");
        let err = parse_gas_wh_result(&xml)
            .expect_err("PilotPower with unrecognized units must fail closed");
        match err {
            crate::hpxml::HpxmlError::InvalidField { system_id, .. } => {
                assert_eq!(system_id, "unknown");
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    #[test]
    fn pilot_power_absent_yields_none() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_ignition(None));
        assert!(
            cfg.pilot_power_w.is_none(),
            "absent PilotPower must yield None in config"
        );
    }

    fn gas_wh_xml_with_extension(extension: &str) -> String {
        format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <EnergyFactor>0.59</EnergyFactor>
                      <HeatingCapacity>36000</HeatingCapacity>
{extension}
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#
        )
    }

    #[test]
    fn gas_wh_fan_power_watts_extension_is_mapped() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_extension(
            "                      <extension><FanPowerWatts>65</FanPowerWatts></extension>",
        ));
        assert_eq!(
            cfg.fan_power_w,
            Some(65.0),
            "extension/FanPowerWatts must map to fan_power_w in watts"
        );
    }

    #[test]
    fn gas_wh_fan_power_units_attribute_is_honoured() {
        // SI-at-the-boundary: an explicit units attribute must be checked and
        // converted, never assumed.
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_extension(
            "                      <extension><FanPowerWatts units=\"kW\">0.065</FanPowerWatts></extension>",
        ));
        assert_eq!(
            cfg.fan_power_w,
            Some(65.0),
            "kW units must convert to watts"
        );
    }

    #[test]
    fn gas_wh_fan_power_unrecognized_units_rejected() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_extension(
            "                      <extension><FanPowerWatts units=\"hp\">0.1</FanPowerWatts></extension>",
        ));
        assert!(
            cfg.fan_power_w.is_none(),
            "unrecognized power units must be rejected, not guessed"
        );
    }

    #[test]
    fn gas_wh_fan_power_absent_yields_none() {
        let cfg = parse_gas_wh_config(&gas_wh_xml_with_ignition(None));
        assert!(
            cfg.fan_power_w.is_none(),
            "absent extension/FanPowerWatts must yield None (0 W, atmospheric vent)"
        );
    }

    #[test]
    fn malformed_pilot_and_fan_power_fail_closed() {
        let resolve = |xml: &str| {
            let root = parse_xml_document(xml).expect("the water-heater XML must parse");
            let building = building_for_test(&root);
            let mut specs = Vec::new();
            resolve_water_heaters(
                &building,
                building.climate_zone_iecc.as_deref(),
                &DefaultsStore::empty(),
                &mut specs,
                None,
                &mut Vec::new(),
            )
        };
        for text in ["", "not-a-number", "NaN", "inf"] {
            let pilot_xml =
                gas_wh_xml_with_pilot_power(&format!("<PilotPower>{text}</PilotPower>"));
            let err = resolve(&pilot_xml).expect_err("a malformed pilot power must fail closed");
            let message = err.to_string();
            assert!(
                matches!(err, super::super::HpxmlError::Parse(_))
                    && message.contains("PilotPower")
                    && message.contains("wh1")
                    && message.contains(&format!("'{text}'")),
                "pilot power {text:?}: got {message}"
            );

            let fan_xml = gas_wh_xml_with_extension(&format!(
                "<extension><FanPowerWatts>{text}</FanPowerWatts></extension>"
            ));
            let err = resolve(&fan_xml).expect_err("a malformed fan power must fail closed");
            let message = err.to_string();
            assert!(
                matches!(err, super::super::HpxmlError::Parse(_))
                    && message.contains("extension")
                    && message.contains("FanPowerWatts")
                    && message.contains("wh1")
                    && message.contains(&format!("'{text}'")),
                "fan power {text:?}: must report enclosing system wh1, got {message}"
            );

            let jacket_xml = gas_wh_xml_with_extension(&format!(
                "<WaterHeaterInsulation><Jacket><JacketRValue>{text}</JacketRValue></Jacket></WaterHeaterInsulation>"
            ));
            let err =
                resolve(&jacket_xml).expect_err("a malformed jacket R-value must fail closed");
            let message = err.to_string();
            assert!(
                matches!(err, super::super::HpxmlError::Parse(_))
                    && message.contains("Jacket")
                    && message.contains("JacketRValue")
                    && message.contains("wh1")
                    && message.contains(&format!("'{text}'")),
                "jacket R-value {text:?}: must report enclosing system wh1, got {message}"
            );
        }
    }

    #[test]
    fn hpwh_heating_capacity_maps_to_compressor_power_from_btu_h() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>heat pump water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <HotWaterTemperature>125</HotWaterTemperature>
                      <UniformEnergyFactor>3.75</UniformEnergyFactor>
                      <HeatingCapacity>4500</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        let spec = specs
            .iter()
            .find(|s| s.name == "Heat Pump Water Heater")
            .expect("HPWH spec must be emitted");
        let cfg: HeatPumpWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed HeatPumpWaterHeaterConfig");

        let expected_w = conv::power_btu_h_to_w(4500.0);
        let actual_w = cfg
            .compressor_power_w
            .expect("compressor_power_w must be populated");
        assert!(
            (actual_w - expected_w).abs() < 1e-6,
            "expected {expected_w} W, got {actual_w} W (HeatingCapacity must be converted from Btu/h)"
        );
        assert_eq!(
            cfg.backup_element_power_w, None,
            "an omitted BackupHeatingCapacity leaves the equipment default in place"
        );
    }

    /// An explicit `units="W"` capacity must reach the resolved compressor as
    /// 18000 W, not be mis-scaled as Btu/h (which would read it as ~5275 W).
    #[test]
    fn hpwh_heating_capacity_with_watt_units_maps_to_compressor_power() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>heat pump water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <HotWaterTemperature>125</HotWaterTemperature>
                      <UniformEnergyFactor>3.75</UniformEnergyFactor>
                      <HeatingCapacity units="W">18000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        let spec = specs
            .iter()
            .find(|s| s.name == "Heat Pump Water Heater")
            .expect("HPWH spec must be emitted");
        let cfg: HeatPumpWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed HeatPumpWaterHeaterConfig");
        assert_eq!(
            cfg.compressor_power_w,
            Some(18_000.0),
            "an explicit units=\"W\" capacity must not be re-scaled as Btu/h"
        );
        assert_eq!(
            cfg.backup_element_power_w, None,
            "the compressor capacity must not leak into the backup element field"
        );
    }

    /// Resolve a heat pump water heater document into its typed config, or the
    /// resolver's error.
    fn parse_hpwh_result(xml: &str) -> Result<HeatPumpWaterHeaterConfig, crate::hpxml::HpxmlError> {
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )?;
        let spec = specs
            .iter()
            .find(|s| s.name == "Heat Pump Water Heater")
            .expect("HPWH spec must be emitted");
        Ok(spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed HeatPumpWaterHeaterConfig"))
    }

    /// A heat pump water heater document whose system carries `extra` child
    /// elements beside the shared header.
    fn hpwh_xml_with(extra: &str) -> String {
        format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>heat pump water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <HotWaterTemperature>125</HotWaterTemperature>
                      <UniformEnergyFactor>3.75</UniformEnergyFactor>
                      {extra}
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
        )
    }

    /// `<BackupHeatingCapacity>` is the resistance element's electric capacity,
    /// converted from the HPXML-native Btu/h like every other power element,
    /// and must not be confused with the compressor capacity.
    #[test]
    fn hpwh_backup_heating_capacity_maps_to_backup_element_power() {
        let cfg = parse_hpwh_result(&hpwh_xml_with(
            "<HeatingCapacity>4500</HeatingCapacity>\
             <BackupHeatingCapacity>15355</BackupHeatingCapacity>",
        ))
        .expect("the heat pump water heater resolves");
        let expected_backup_w = conv::power_btu_h_to_w(15355.0);
        let actual_backup_w = cfg
            .backup_element_power_w
            .expect("backup_element_power_w must be populated");
        assert!(
            (actual_backup_w - expected_backup_w).abs() < 1e-6,
            "expected {expected_backup_w} W backup, got {actual_backup_w} W"
        );
        let expected_compressor_w = conv::power_btu_h_to_w(4500.0);
        let actual_compressor_w = cfg
            .compressor_power_w
            .expect("compressor_power_w must be populated");
        assert!(
            (actual_compressor_w - expected_compressor_w).abs() < 1e-6,
            "the two capacities must not cross-wire: expected {expected_compressor_w} W \
             compressor, got {actual_compressor_w} W"
        );
    }

    /// An explicit `<BackupHeatingCapacity>0</BackupHeatingCapacity>` is a real
    /// backup-less 120 V unit and must be preserved as `Some(0.0)` rather than
    /// collapsing to the 4500 W default.
    #[test]
    fn hpwh_explicit_zero_backup_capacity_is_preserved() {
        let cfg = parse_hpwh_result(&hpwh_xml_with(
            "<HeatingCapacity>4500</HeatingCapacity>\
             <BackupHeatingCapacity>0</BackupHeatingCapacity>",
        ))
        .expect("the heat pump water heater resolves");
        assert_eq!(
            cfg.backup_element_power_w,
            Some(0.0),
            "an explicit zero backup capacity must be preserved, not defaulted"
        );
    }

    #[test]
    fn hpwh_absent_backup_capacity_leaves_none() {
        let cfg = parse_hpwh_result(&hpwh_xml_with("<HeatingCapacity>4500</HeatingCapacity>"))
            .expect("the heat pump water heater resolves");
        assert_eq!(
            cfg.backup_element_power_w, None,
            "an omitted BackupHeatingCapacity must stay None so the 4500 W default applies"
        );
    }

    #[test]
    fn hpwh_operating_mode_hybrid_auto_maps_to_hybrid() {
        let cfg = parse_hpwh_result(&hpwh_xml_with(
            "<HeatingCapacity>4500</HeatingCapacity>\
             <HPWHOperatingMode>hybrid/auto</HPWHOperatingMode>",
        ))
        .expect("the heat pump water heater resolves");
        assert_eq!(
            cfg.hp_only_mode,
            Some(false),
            "hybrid/auto is the hybrid (not heat-pump-only) control strategy"
        );
    }

    #[test]
    fn hpwh_operating_mode_heat_pump_only_maps_to_hp_only() {
        let cfg = parse_hpwh_result(&hpwh_xml_with(
            "<HeatingCapacity>4500</HeatingCapacity>\
             <HPWHOperatingMode>heat pump only</HPWHOperatingMode>",
        ))
        .expect("the heat pump water heater resolves");
        assert_eq!(
            cfg.hp_only_mode,
            Some(true),
            "heat pump only sets the heat-pump-only control strategy"
        );
    }

    #[test]
    fn hpwh_absent_operating_mode_leaves_none() {
        let cfg = parse_hpwh_result(&hpwh_xml_with("<HeatingCapacity>4500</HeatingCapacity>"))
            .expect("the heat pump water heater resolves");
        assert_eq!(
            cfg.hp_only_mode, None,
            "an omitted operating mode must stay None"
        );
    }

    /// Every HPXML operating mode the model does not implement fails closed
    /// with a typed `InvalidField` naming the system and the received value,
    /// rather than silently selecting a control strategy.
    #[test]
    fn hpwh_unsupported_operating_modes_fail_closed() {
        for mode in [
            "electric heater only",
            "high demand/recovery",
            "other",
            "not a real mode",
        ] {
            let xml = hpwh_xml_with(&format!(
                "<HeatingCapacity>4500</HeatingCapacity>\
                 <HPWHOperatingMode>{mode}</HPWHOperatingMode>"
            ));
            let err = parse_hpwh_result(&xml)
                .expect_err("an unsupported operating mode must fail closed");
            match err {
                crate::hpxml::HpxmlError::InvalidField {
                    path,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "WaterHeatingSystem/HPWHOperatingMode");
                    assert_eq!(system_id, "wh1");
                    assert_eq!(value_received, mode);
                }
                other => panic!("expected InvalidField for mode {mode:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn hpwh_non_positive_heating_capacity_fails_closed() {
        for capacity in ["0", "-1", "0.0"] {
            let xml = hpwh_xml_with(&format!("<HeatingCapacity>{capacity}</HeatingCapacity>"));
            let err = parse_hpwh_result(&xml)
                .expect_err("a non-positive compressor capacity must fail closed");
            match err {
                crate::hpxml::HpxmlError::InvalidField {
                    path,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "WaterHeatingSystem/HeatingCapacity");
                    assert_eq!(system_id, "wh1");
                    assert_eq!(
                        value_received, capacity,
                        "the diagnostic must report the value as the file declares it"
                    );
                }
                other => panic!("expected InvalidField for capacity {capacity:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn hpwh_negative_backup_capacity_fails_closed() {
        let xml = hpwh_xml_with(
            "<HeatingCapacity>4500</HeatingCapacity>\
             <BackupHeatingCapacity>-1</BackupHeatingCapacity>",
        );
        let err = parse_hpwh_result(&xml).expect_err("a negative backup capacity must fail closed");
        match err {
            crate::hpxml::HpxmlError::InvalidField {
                path,
                value_received,
                ..
            } => {
                assert_eq!(path, "WaterHeatingSystem/BackupHeatingCapacity");
                assert_eq!(
                    value_received, "-1",
                    "the diagnostic must report the value as the file declares it"
                );
            }
            other => panic!("expected InvalidField, got {other:?}"),
        }
    }

    /// The post-autosize rebuild routes the legacy generic `heating_capacity_w`
    /// key onto the compressor and reads `backup_element_power_w` strictly from
    /// its own key, so the two capacities cannot cross-wire again.
    #[test]
    fn hpwh_rebuild_routes_legacy_capacity_to_compressor() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(6_000.0));
        params.insert("backup_element_power_w".to_string(), json!(4_500.0));
        let cfg = rebuild_wh_typed_config("Heat Pump Water Heater", &params)
            .expect("the heat pump water heater rebuilds from params");
        let typed = cfg
            .typed::<HeatPumpWaterHeaterConfig>()
            .expect("heat pump water heater config");
        assert_eq!(
            typed.compressor_power_w,
            Some(6_000.0),
            "the legacy heating_capacity_w key routes onto the compressor"
        );
        assert_eq!(
            typed.backup_element_power_w,
            Some(4_500.0),
            "the backup element capacity stays isolated on its own key"
        );
    }

    #[test]
    fn hpwh_rebuild_preserves_explicit_zero_backup_capacity() {
        let mut params = Map::new();
        params.insert("compressor_power_w".to_string(), json!(6_000.0));
        params.insert("backup_element_power_w".to_string(), json!(0.0));
        let cfg = rebuild_wh_typed_config("Heat Pump Water Heater", &params)
            .expect("the heat pump water heater rebuilds from params");
        let typed = cfg
            .typed::<HeatPumpWaterHeaterConfig>()
            .expect("heat pump water heater config");
        assert_eq!(
            typed.backup_element_power_w,
            Some(0.0),
            "an explicit zero backup capacity survives the rebuild"
        );
    }

    #[test]
    fn hpwh_rebuild_reads_backup_only_from_its_own_key() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(6_000.0));
        let cfg = rebuild_wh_typed_config("Heat Pump Water Heater", &params)
            .expect("the heat pump water heater rebuilds from params");
        let typed = cfg
            .typed::<HeatPumpWaterHeaterConfig>()
            .expect("heat pump water heater config");
        assert_eq!(typed.compressor_power_w, Some(6_000.0));
        assert_eq!(
            typed.backup_element_power_w, None,
            "the legacy capacity must not cross-wire into the backup element field"
        );
    }

    fn resolve_hpwh_spec_with_uef(uef: f64) -> EquipmentSpec {
        let xml = format!(
            r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>heat pump water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <HotWaterTemperature>125</HotWaterTemperature>
                      <UniformEnergyFactor>{uef}</UniformEnergyFactor>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
            "#
        );
        let root = parse_xml_document(&xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        specs
            .into_iter()
            .find(|s| s.name == "Heat Pump Water Heater")
            .expect("HPWH spec must be emitted")
    }

    /// An HPXML-resolved heat pump water heater defaults to direct OCHRE COP
    /// scaling (`cop_curve_is_normalized: Some(false)`), and the autosize
    /// rebuild propagates both explicit values instead of dropping them.
    #[test]
    fn hpwh_cop_curve_is_normalized_defaults_false_and_survives_rebuild() {
        let spec = resolve_hpwh_spec_with_uef(3.75);
        let cfg: HeatPumpWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed HeatPumpWaterHeaterConfig");
        assert_eq!(
            cfg.cop_curve_is_normalized,
            Some(false),
            "resolved HPWHs must default to direct OCHRE COP scaling"
        );
        assert_eq!(
            spec.parameters.get("cop_curve_is_normalized"),
            Some(&serde_json::Value::Bool(false)),
            "the resolved spec's parameter bag must carry the direct-scaling \
             default the autosize rebuild reads"
        );

        // The autosize rebuild reads the parameter bag, which `typed_spec`
        // populates from the serialized typed config; both explicit values
        // must survive rather than reverting to the default.
        for expected in [false, true] {
            let mut params = serde_json::Map::new();
            params.insert(
                "cop_curve_is_normalized".to_string(),
                serde_json::Value::Bool(expected),
            );
            let rebuilt = rebuild_wh_typed_config("Heat Pump Water Heater", &params)
                .expect("HPWH rebuilds from params")
                .typed::<HeatPumpWaterHeaterConfig>()
                .expect("rebuilt HeatPumpWaterHeaterConfig");
            assert_eq!(
                rebuilt.cop_curve_is_normalized,
                Some(expected),
                "the rebuild must propagate cop_curve_is_normalized = {expected}"
            );
        }
    }

    /// UEFs in the cross-fade band must reach equipment initialization without
    /// an explicit false low-power override, which would suppress blending.
    #[test]
    fn hpxml_crossfade_uef_keeps_curve_selection_automatic() {
        let spec = resolve_hpwh_spec_with_uef(4.85);
        let cfg: HeatPumpWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed HeatPumpWaterHeaterConfig");
        assert_eq!(
            cfg.low_power_hpwh, None,
            "UEF 4.85 must retain automatic curve selection so init can blend at weight 0.25"
        );
        assert_eq!(cfg.uniform_energy_factor, Some(4.85));
    }

    /// A present but malformed capacity is an error, not a silent fallback to
    /// autosizing.
    #[test]
    fn water_heater_malformed_heating_capacity_is_an_error() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>heat pump water heater</WaterHeaterType>
                      <TankVolume>50</TankVolume>
                      <HotWaterTemperature>125</HotWaterTemperature>
                      <UniformEnergyFactor>3.75</UniformEnergyFactor>
                      <HeatingCapacity>abc</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let err = resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut Vec::new(),
            None,
            &mut Vec::new(),
        )
        .expect_err("a malformed capacity must fail, not autosize");
        assert!(
            matches!(err, crate::hpxml::HpxmlError::Parse(_)),
            "got: {err}"
        );
    }

    /// Gas WH resolver must populate conversion_efficiency (eta_c) from the UA derivation
    /// and set flue_loss_fraction=0 when deriving from EF/RE/capacity.
    /// EF=0.59, RE=0.76, 36 kBtu/hr => eta_c ~ 0.782.
    #[test]
    fn gas_wh_resolver_emits_eta_c_as_conversion_efficiency() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <EnergyFactor>0.59</EnergyFactor>
                      <RecoveryEfficiency>0.76</RecoveryEfficiency>
                      <HeatingCapacity>36000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Water Heater")
            .expect("Gas Water Heater spec must be emitted");
        let cfg: GasWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed GasWaterHeaterConfig");

        let eta_c = cfg
            .conversion_efficiency
            .expect("conversion_efficiency must be populated");
        assert!(
            (eta_c - 0.782).abs() < 0.01,
            "expected eta_c ~ 0.782, got {eta_c:.4}"
        );
        assert!(
            eta_c > 0.76,
            "eta_c must be greater than RE (0.76), got {eta_c:.4}"
        );
        assert_eq!(
            cfg.energy_factor,
            Some(0.59),
            "energy_factor must remain the original EF, not eta_c"
        );
        assert_eq!(
            cfg.flue_loss_fraction,
            Some(0.0),
            "flue_loss_fraction must be 0.0 when eta_c is derived from UA calc"
        );
    }

    /// Tankless WH with UEF-only (no EF) should default perf_adj to 0.94.
    #[test]
    fn tankless_uef_only_default_performance_adjustment() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <UniformEnergyFactor>0.87</UniformEnergyFactor>
                      <HeatingCapacity>199000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        let spec = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("Tankless spec must be emitted");
        let cfg: TanklessWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed TanklessWaterHeaterConfig");

        assert_eq!(
            cfg.performance_adjustment,
            Some(0.94),
            "UEF-only tankless must default perf_adj to 0.94, got {:?}",
            cfg.performance_adjustment
        );
    }

    /// Tankless WH with EF (not UEF-only) should default perf_adj to 0.92.
    #[test]
    fn tankless_ef_default_performance_adjustment() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>instantaneous water heater</WaterHeaterType>
                      <EnergyFactor>0.82</EnergyFactor>
                      <HeatingCapacity>199000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");
        let spec = specs
            .iter()
            .find(|s| s.name.contains("Tankless"))
            .expect("Tankless spec must be emitted");
        let cfg: TanklessWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed TanklessWaterHeaterConfig");

        assert_eq!(
            cfg.performance_adjustment,
            Some(0.92),
            "EF-sourced tankless must default perf_adj to 0.92, got {:?}",
            cfg.performance_adjustment
        );
    }

    // Combi boiler types (HPXML v4 §8.5) resolve to the Indirect Tank
    // equipment model for combined boiler + indirect-tank DHW configurations.
    // Full IndirectTank equipment model is implemented in T-0134.

    #[test]
    fn combi_boiler_with_storage_tank_type_resolves_to_indirect_tank() {
        let name =
            canonical_water_heater_name("space-heating boiler with storage tank", FuelType::Gas)
                .expect("combi boiler with storage tank must resolve to Indirect Tank");
        assert_eq!(name, "Indirect Tank");
    }

    #[test]
    fn combi_boiler_with_tankless_coil_type_resolves_to_indirect_tank() {
        let name =
            canonical_water_heater_name("space-heating boiler with tankless coil", FuelType::Gas)
                .expect("combi boiler with tankless coil must resolve to Indirect Tank");
        assert_eq!(name, "Indirect Tank");
    }

    #[test]
    fn combi_boiler_full_xml_round_trip_resolves_to_indirect_tank() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <TankVolume>40</TankVolume>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);

        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("combi boiler with storage tank must resolve successfully");

        let spec = specs
            .iter()
            .find(|s| s.name == "Indirect Tank")
            .expect("Indirect Tank spec must be emitted");
        let cfg: IndirectTankConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed IndirectTankConfig");
        assert_eq!(cfg.setpoint_c, Some(conv::temperature_f_to_c(120.0)));
        let expected_vol_m3 = conv::volume_gal_to_m3(40.0 * 0.95);
        assert!(
            (cfg.tank_volume_m3.expect("tank volume must be set") - expected_vol_m3).abs() < 1e-6
        );
        assert!(
            cfg.avg_water_draw_l_per_day
                .expect("avg draw should be derived")
                > 0.0
        );
    }

    #[test]
    fn zone_id_for_location_maps_each_zone_type() {
        let building = Building {
            site: Site {
                elevation_m: None,
                site_type: Some(SiteType::Suburban),
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![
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
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                },
                Zone {
                    key: hares_types::ZoneKey::from("garage"),
                    kind: hares_types::SpaceKind::Garage,
                    conditioning: hares_types::Conditioning::Unconditioned,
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
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                },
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
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                },
            ],
            boundaries: vec![],
            windows: vec![],
            skylights: vec![],
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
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
                attrs: std::collections::HashMap::new(),
                text: String::new(),
                children: vec![],
            },
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: crate::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        };

        // Conditioned zone is at index 0 → zone_id 1
        assert_eq!(
            zone_id_for_location(&building, "conditioned space"),
            Some(1)
        );
        // Garage zone is at index 1 → zone_id 2
        assert_eq!(zone_id_for_location(&building, "garage"), Some(2));
        // Attic zone is at index 2 → zone_id 3
        assert_eq!(zone_id_for_location(&building, "attic vented"), Some(3));
        // Foundation not in building → None
        assert_eq!(zone_id_for_location(&building, "unfinished basement"), None);
        // Unknown location → None
        assert_eq!(zone_id_for_location(&building, "rooftop"), None);
    }

    #[test]
    fn zone_id_for_location_follows_space_kinds_with_custom_zone_keys() {
        let details = parse_xml_document("<BuildingDetails/>").expect("test details parse");
        let mut building = building_for_test(&details);
        building.zones[0].key = hares_types::ZoneKey::from("living");
        let mut garage = building.zones[0].clone();
        garage.key = hares_types::ZoneKey::from("parking");
        garage.kind = hares_types::SpaceKind::Garage;
        garage.conditioning = hares_types::Conditioning::Unconditioned;
        building.zones.push(garage);
        let mut attic = building.zones[0].clone();
        attic.key = hares_types::ZoneKey::from("roof_cavity");
        attic.kind = hares_types::SpaceKind::Attic;
        attic.conditioning = hares_types::Conditioning::Unconditioned;
        building.zones.push(attic);

        assert_eq!(
            zone_id_for_location(&building, "conditioned space"),
            Some(1)
        );
        assert_eq!(zone_id_for_location(&building, "garage"), Some(2));
        assert_eq!(zone_id_for_location(&building, "attic vented"), Some(3));
    }

    #[test]
    fn conditioned_location_does_not_resolve_to_a_floating_indoor_zone() {
        let details = parse_xml_document("<BuildingDetails/>").expect("test details parse");
        let mut building = building_for_test(&details);
        building.zones[0].conditioning = hares_types::Conditioning::Unconditioned;
        assert_eq!(zone_id_for_location(&building, "conditioned space"), None);
    }

    #[test]
    fn water_heater_in_garage_receives_correct_zone_id() {
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <Site>
                      <SiteType>suburban</SiteType>
                    </Site>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                      <ConditionedFloorArea units="ft2">1800</ConditionedFloorArea>
                      <ConditionedBuildingVolume units="ft3">14400</ConditionedBuildingVolume>
                      <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <Enclosure>
                    <Walls />
                    <Slabs>
                      <Slab>
                        <SystemIdentifier id="garage-slab"/>
                        <InteriorAdjacentTo>garage</InteriorAdjacentTo>
                        <Area units="ft2">400</Area>
                      </Slab>
                    </Slabs>
                    <Garages>
                      <Garage>
                        <SystemIdentifier id="g1"/>
                      </Garage>
                    </Garages>
                  </Enclosure>
                  <WaterHeating>
                    <HotWaterDistribution>
                      <SystemType>
                        <Standard>
                          <PipingLength units="ft">30</PipingLength>
                        </Standard>
                      </SystemType>
                    </HotWaterDistribution>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh1"/>
                      <FuelType>electricity</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <HotWaterTemperature units="F">120</HotWaterTemperature>
                      <EnergyFactor>0.92</EnergyFactor>
                      <TankVolume>50</TankVolume>
                      <PerformanceAdjustment>0.93</PerformanceAdjustment>
                      <Location>garage</Location>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let building = crate::hpxml::building::parse_building(xml).expect("building must parse");
        let mut specs = Vec::new();
        resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect("water heaters must resolve");

        let spec = specs
            .iter()
            .find(|s| s.name == "Electric Resistance Water Heater")
            .expect("WH spec must be emitted");
        let cfg: ElectricResistanceWaterHeaterConfig = spec
            .typed_config
            .as_ref()
            .expect("typed config expected")
            .typed()
            .expect("typed resistance config");

        // Garage is zone 2 (conditioned is zone 1).
        assert_eq!(
            cfg.zone_id,
            Some(2),
            "water heater in garage must have zone_id=2"
        );
        assert_eq!(cfg.zone_type.as_deref(), Some("garage"));
    }

    #[test]
    fn fixture_low_flow_is_an_xs_boolean() {
        crate::hpxml::xml_helpers::assert_reads_xs_boolean("WaterFixture/LowFlow", |v| {
            let details = parse_xml_document(&format!(
                "<BuildingDetails><BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <WaterHeating><WaterFixture><WaterFixtureType>shower head</WaterFixtureType>\
                 <LowFlow>{v}</LowFlow></WaterFixture></WaterHeating></BuildingDetails>"
            ))
            .expect("xml");
            parse_avg_water_draw_and_bedrooms(&details, None).map(|(draw, _, _)| draw)
        });
    }

    /// At the standard Systems/WaterHeating path, a valid multiplier scales
    /// the draw, while malformed, non-finite or negative input fails with an
    /// `InvalidField` rather than silently falling back to 1.0.
    #[test]
    fn water_fixtures_usage_multiplier_rejects_invalid_values() {
        let parse_draw = |value: &str| {
            let details = parse_xml_document(&format!(
                "<BuildingDetails><BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <Systems><WaterHeating><extension>\
                 <WaterFixturesUsageMultiplier>{value}</WaterFixturesUsageMultiplier>\
                 </extension></WaterHeating></Systems></BuildingDetails>"
            ))
            .expect("xml");
            parse_avg_water_draw_and_bedrooms(&details, None)
                .map(|(draw, _, _)| draw.expect("the draw is computed"))
        };
        let baseline = parse_draw("1.0").expect("identity multiplier resolves");
        let scaled = parse_draw("1.5").expect("valid multiplier resolves");
        assert!(
            (scaled - baseline * 1.5).abs() <= 1e-12 * baseline,
            "the Systems/WaterHeating multiplier must scale the draw: \
             baseline={baseline}, scaled={scaled}"
        );

        for value in ["abc", "NaN", "Inf", "-Inf", "-1.0"] {
            let err = parse_draw(value).expect_err("an invalid multiplier must fail");
            match err {
                crate::hpxml::HpxmlError::InvalidField {
                    path,
                    system_kind,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, "extension/WaterFixturesUsageMultiplier");
                    assert_eq!(system_kind, "WaterHeating");
                    assert_eq!(value_received, value);
                }
                other => panic!("expected InvalidField, got {other:?}"),
            }
        }
    }

    /// The resolver also accepts `WaterHeating` directly under
    /// `BuildingDetails`; moving the standard-path lookup must not silently
    /// drop that form's previously honored multiplier.
    #[test]
    fn direct_water_heating_usage_multiplier_still_scales_the_draw() {
        let parse_draw = |value: &str| {
            let details = parse_xml_document(&format!(
                "<BuildingDetails><BuildingSummary><BuildingConstruction>\
                 <NumberofBedrooms>3</NumberofBedrooms></BuildingConstruction></BuildingSummary>\
                 <WaterHeating><extension>\
                 <WaterFixturesUsageMultiplier>{value}</WaterFixturesUsageMultiplier>\
                 </extension></WaterHeating></BuildingDetails>"
            ))
            .expect("xml");
            parse_avg_water_draw_and_bedrooms(&details, None)
                .map(|(draw, _, _)| draw.expect("the draw is computed"))
                .expect("the direct WaterHeating multiplier resolves")
        };

        let baseline = parse_draw("1.0");
        let scaled = parse_draw("1.5");
        assert!(
            (scaled - baseline * 1.5).abs() <= 1e-12 * baseline,
            "the direct WaterHeating multiplier must keep scaling the draw: \
             baseline={baseline}, scaled={scaled}"
        );
    }

    /// Build the `<BuildingDetails>` fragment the water-heating nesting tests
    /// parse: a 3-bedroom, 1800 ft2, single-floor home whose water-heating
    /// content the caller supplies.
    fn water_heating_details(water_heating_xml: &str) -> XmlNode {
        parse_xml_document(&format!(
            "<BuildingDetails><BuildingSummary><BuildingConstruction>\
             <NumberofBedrooms>3</NumberofBedrooms>\
             <ConditionedFloorArea units=\"ft2\">1800</ConditionedFloorArea>\
             <NumberofConditionedFloors>1</NumberofConditionedFloors>\
             </BuildingConstruction></BuildingSummary>{water_heating_xml}</BuildingDetails>"
        ))
        .expect("xml")
    }

    /// The default piping length the resolver derives for the test home,
    /// mirroring `derive_default_piping_length_m`'s ft2 -> m2 -> ft2 round
    /// trip so the expected draw matches the resolved one.
    fn default_piping_length_m(area_ft2: f64, n_floors: f64) -> f64 {
        let area_ft2 = conv::area_m2_to_ft2(conv::area_ft2_to_m2(area_ft2));
        conv::length_ft_to_m(2.0 * (area_ft2 / n_floors).sqrt() + 10.0 * n_floors)
    }

    fn resolved_draw(details: &XmlNode) -> f64 {
        parse_avg_water_draw_and_bedrooms(details, None)
            .expect("the draw resolves")
            .0
            .expect("a draw is computed")
    }

    /// A low-flow fixture under the standard `<Systems>/<WaterHeating>` parent
    /// selects the low-flow efficiency, and a malformed boolean there fails
    /// closed exactly as the direct-child form does.
    #[test]
    fn low_flow_fixture_under_systems_water_heating_reduces_draw() {
        let draw_for = |low_flow: &str| {
            resolved_draw(&water_heating_details(&format!(
                "<Systems><WaterHeating><WaterFixture>\
                 <WaterFixtureType>shower head</WaterFixtureType>\
                 <LowFlow>{low_flow}</LowFlow></WaterFixture></WaterHeating></Systems>"
            )))
        };

        let low_flow = draw_for("true");
        let standard = draw_for("false");
        let expected_low_flow = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::LowFlow,
            1.0,
            &DistributionSystem::Unknown,
        );
        let expected_standard = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Unknown,
        );
        assert!(
            (low_flow - expected_low_flow).abs() <= 1e-12 * expected_low_flow,
            "Systems/WaterHeating LowFlow=true must select the low-flow draw: \
             {low_flow} vs {expected_low_flow}"
        );
        assert!(
            (standard - expected_standard).abs() <= 1e-12 * expected_standard,
            "Systems/WaterHeating LowFlow=false must keep the standard draw: \
             {standard} vs {expected_standard}"
        );

        crate::hpxml::xml_helpers::assert_reads_xs_boolean("WaterFixture/LowFlow", |v| {
            let details = water_heating_details(&format!(
                "<Systems><WaterHeating><WaterFixture>\
                 <WaterFixtureType>shower head</WaterFixtureType>\
                 <LowFlow>{v}</LowFlow></WaterFixture></WaterHeating></Systems>"
            ));
            parse_avg_water_draw_and_bedrooms(&details, None).map(|(draw, _, _)| draw)
        });
    }

    /// `<Systems>/<WaterHeating>/<HotWaterDistribution>` selects the Standard
    /// branch and applies both the declared piping length and the pipe
    /// insulation R-value.
    #[test]
    fn standard_distribution_under_systems_water_heating_applies_pipe_length_and_insulation() {
        let draw_for = |piping_length: &str, pipe_r_value: &str| {
            resolved_draw(&water_heating_details(&format!(
                "<Systems><WaterHeating><HotWaterDistribution>\
                 <SystemType><Standard>\
                 <PipingLength>{piping_length}</PipingLength></Standard></SystemType>\
                 <PipeInsulation><PipeRValue>{pipe_r_value}</PipeRValue></PipeInsulation>\
                 </HotWaterDistribution></WaterHeating></Systems>"
            )))
        };

        let default_m = default_piping_length_m(1800.0, 1.0);
        let uninsulated = draw_for("50.0", "0.0");
        let insulated = draw_for("50.0", "3.0");
        let expected_uninsulated = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Standard {
                pipe_r_value: conv::r_value_ip_to_si(0.0),
                piping_length_m: Some(conv::length_ft_to_m(50.0)),
                default_piping_length_m: default_m,
            },
        );
        let expected_insulated = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Standard {
                pipe_r_value: conv::r_value_ip_to_si(3.0),
                piping_length_m: Some(conv::length_ft_to_m(50.0)),
                default_piping_length_m: default_m,
            },
        );
        assert!(
            (uninsulated - expected_uninsulated).abs() <= 1e-12 * expected_uninsulated,
            "Systems/WaterHeating Standard distribution must apply the declared 50 ft piping \
             length: {uninsulated} vs {expected_uninsulated}"
        );
        assert!(
            (insulated - expected_insulated).abs() <= 1e-12 * expected_insulated,
            "Systems/WaterHeating Standard distribution must apply the declared pipe R-value: \
             {insulated} vs {expected_insulated}"
        );
        assert!(
            insulated < uninsulated,
            "R-3 IP pipe insulation must reduce the distribution loss: {insulated} vs {uninsulated}"
        );
    }

    /// `<Systems>/<WaterHeating>/<HotWaterDistribution>` selects the
    /// Recirculation branch and applies the branch loop length and pipe
    /// R-value, rather than falling back to `Unknown`.
    #[test]
    fn recirculation_distribution_under_systems_water_heating_applies_recirc_factors() {
        let draw_for = |pipe_r_value: &str| {
            resolved_draw(&water_heating_details(&format!(
                "<Systems><WaterHeating><HotWaterDistribution>\
                 <SystemType><Recirculation>\
                 <BranchPipingLoopLength>20.0</BranchPipingLoopLength>\
                 </Recirculation></SystemType>\
                 <PipeInsulation><PipeRValue>{pipe_r_value}</PipeRValue></PipeInsulation>\
                 </HotWaterDistribution></WaterHeating></Systems>"
            )))
        };

        let uninsulated = draw_for("0.0");
        let insulated = draw_for("3.0");
        let expected_uninsulated = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Recirculation {
                pipe_r_value: conv::r_value_ip_to_si(0.0),
                branch_loop_length_m: Some(conv::length_ft_to_m(20.0)),
            },
        );
        let expected_insulated = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Recirculation {
                pipe_r_value: conv::r_value_ip_to_si(3.0),
                branch_loop_length_m: Some(conv::length_ft_to_m(20.0)),
            },
        );
        assert!(
            (uninsulated - expected_uninsulated).abs() <= 1e-12 * expected_uninsulated,
            "Systems/WaterHeating Recirculation distribution must apply the declared branch \
             loop length: {uninsulated} vs {expected_uninsulated}"
        );
        assert!(
            (insulated - expected_insulated).abs() <= 1e-12 * expected_insulated,
            "Systems/WaterHeating Recirculation distribution must apply the declared pipe \
             R-value: {insulated} vs {expected_insulated}"
        );
        let unknown = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Unknown,
        );
        assert!(
            (uninsulated - unknown).abs() > 1e-9,
            "the Recirculation branch must not resolve as Unknown: {uninsulated} vs {unknown}"
        );
    }

    /// When both the standard `<Systems>/<WaterHeating>` and a direct
    /// `<BuildingDetails>/<WaterHeating>` are present, the standard section
    /// supplies the fixtures, usage multiplier, and distribution.
    #[test]
    fn systems_water_heating_takes_precedence_over_direct_child() {
        let details = water_heating_details(
            "<Systems><WaterHeating>\
             <WaterFixture><WaterFixtureType>shower head</WaterFixtureType>\
             <LowFlow>true</LowFlow></WaterFixture>\
             <extension><WaterFixturesUsageMultiplier>1.5</WaterFixturesUsageMultiplier></extension>\
             <HotWaterDistribution><SystemType><Standard>\
             <PipingLength>50.0</PipingLength></Standard></SystemType>\
             </HotWaterDistribution></WaterHeating></Systems>\
             <WaterHeating>\
             <WaterFixture><WaterFixtureType>shower head</WaterFixtureType>\
             <LowFlow>false</LowFlow></WaterFixture>\
             <extension><WaterFixturesUsageMultiplier>0.5</WaterFixturesUsageMultiplier></extension>\
             </WaterHeating>",
        );
        let expected = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::LowFlow,
            1.5,
            &DistributionSystem::Standard {
                pipe_r_value: 0.0,
                piping_length_m: Some(conv::length_ft_to_m(50.0)),
                default_piping_length_m: default_piping_length_m(1800.0, 1.0),
            },
        );
        let draw = resolved_draw(&details);
        assert!(
            (draw - expected).abs() <= 1e-12 * expected,
            "Systems/WaterHeating must win over the direct child: {draw} vs {expected}"
        );
    }

    /// The direct `<BuildingDetails>/<WaterHeating>` shorthand keeps resolving
    /// the low-flow flag and the distribution when `<Systems>` is absent.
    #[test]
    fn direct_water_heating_low_flow_and_distribution_still_resolve() {
        let details = water_heating_details(
            "<WaterHeating>\
             <WaterFixture><WaterFixtureType>shower head</WaterFixtureType>\
             <LowFlow>true</LowFlow></WaterFixture>\
             <HotWaterDistribution><SystemType><Standard>\
             <PipingLength>50.0</PipingLength></Standard></SystemType>\
             </HotWaterDistribution></WaterHeating>",
        );
        let expected = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::LowFlow,
            1.0,
            &DistributionSystem::Standard {
                pipe_r_value: 0.0,
                piping_length_m: Some(conv::length_ft_to_m(50.0)),
                default_piping_length_m: default_piping_length_m(1800.0, 1.0),
            },
        );
        let draw = resolved_draw(&details);
        assert!(
            (draw - expected).abs() <= 1e-12 * expected,
            "the direct WaterHeating fallback must resolve low flow and distribution: \
             {draw} vs {expected}"
        );
    }

    /// Present-but-malformed, non-finite, or negative numeric leaves under
    /// `<Systems>/<WaterHeating>/<HotWaterDistribution>` fail closed with an
    /// `InvalidField` naming the element path and raw value, while genuinely
    /// absent optional leaves keep their defaults.
    #[test]
    fn distribution_numerics_under_systems_water_heating_fail_closed_when_invalid() {
        let assert_invalid = |details: &XmlNode,
                              expected_path: &str,
                              expected_id: &str,
                              raw: &str| {
            let err = parse_avg_water_draw_and_bedrooms(details, None)
                .expect_err("malformed distribution numeric must fail closed");
            match err {
                crate::hpxml::HpxmlError::InvalidField {
                    path,
                    system_kind,
                    system_id,
                    value_received,
                    ..
                } => {
                    assert_eq!(path, expected_path);
                    assert_eq!(system_kind, "HotWaterDistribution");
                    assert_eq!(system_id, expected_id);
                    assert_eq!(value_received, raw.trim());
                }
                other => panic!("expected InvalidField for {expected_path}={raw:?}, got {other:?}"),
            }
        };

        for bad in ["abc", "", "NaN", "Inf", "-Inf", "-10.0"] {
            let piping_details = water_heating_details(&format!(
                "<Systems><WaterHeating><HotWaterDistribution>\
                 <SystemIdentifier id=\"dist_std\"/>\
                 <SystemType><Standard><PipingLength>{bad}</PipingLength></Standard></SystemType>\
                 </HotWaterDistribution></WaterHeating></Systems>"
            ));
            assert_invalid(
                &piping_details,
                "HotWaterDistribution/SystemType/Standard/PipingLength",
                "dist_std",
                bad,
            );

            let r_value_details = water_heating_details(&format!(
                "<Systems><WaterHeating><HotWaterDistribution>\
                 <SystemIdentifier id=\"dist_ins\"/>\
                 <SystemType><Standard><PipingLength>50.0</PipingLength></Standard></SystemType>\
                 <PipeInsulation><PipeRValue>{bad}</PipeRValue></PipeInsulation>\
                 </HotWaterDistribution></WaterHeating></Systems>"
            ));
            assert_invalid(
                &r_value_details,
                "HotWaterDistribution/PipeInsulation/PipeRValue",
                "dist_ins",
                bad,
            );

            let recirc_details = water_heating_details(&format!(
                "<Systems><WaterHeating><HotWaterDistribution>\
                 <SystemIdentifier id=\"dist_recirc\"/>\
                 <SystemType><Recirculation>\
                 <BranchPipingLoopLength>{bad}</BranchPipingLoopLength>\
                 </Recirculation></SystemType>\
                 </HotWaterDistribution></WaterHeating></Systems>"
            ));
            assert_invalid(
                &recirc_details,
                "HotWaterDistribution/SystemType/Recirculation/BranchPipingLoopLength",
                "dist_recirc",
                bad,
            );
        }

        // Genuinely absent optional leaves still resolve to their defaults.
        let std_defaults = water_heating_details(
            "<Systems><WaterHeating><HotWaterDistribution>\
             <SystemType><Standard/></SystemType>\
             <PipeInsulation/>\
             </HotWaterDistribution></WaterHeating></Systems>",
        );
        let expected_std = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Standard {
                pipe_r_value: 0.0,
                piping_length_m: None,
                default_piping_length_m: default_piping_length_m(1800.0, 1.0),
            },
        );
        let got_std = resolved_draw(&std_defaults);
        assert!(
            (got_std - expected_std).abs() <= 1e-12 * expected_std,
            "absent PipingLength and PipeRValue must keep defaults: {got_std} vs {expected_std}"
        );

        let recirc_defaults = water_heating_details(
            "<Systems><WaterHeating><HotWaterDistribution>\
             <SystemType><Recirculation/></SystemType>\
             </HotWaterDistribution></WaterHeating></Systems>",
        );
        let expected_recirc = combined_daily_hot_water_l(
            3.0,
            FixtureEfficiency::Standard,
            1.0,
            &DistributionSystem::Recirculation {
                pipe_r_value: 0.0,
                branch_loop_length_m: None,
            },
        );
        let got_recirc = resolved_draw(&recirc_defaults);
        assert!(
            (got_recirc - expected_recirc).abs() <= 1e-12 * expected_recirc,
            "absent BranchPipingLoopLength and PipeInsulation must keep defaults: \
             {got_recirc} vs {expected_recirc}"
        );
    }

    /// A UA calculation failure fails the water heater's resolution naming
    /// the water heater: a default UA would silently re-rate the tank.
    #[test]
    fn water_heater_ua_failure_is_an_error() {
        // A gas storage WH whose UA derivation needs an efficiency and is
        // given none: the derivation's own error names the cause.
        let xml = r#"
            <HPXML schemaVersion="4.0" xmlns="http://hpxmlonline.com/2019/10">
              <Building>
                <BuildingDetails>
                  <BuildingSummary>
                    <BuildingConstruction>
                      <NumberofBedrooms>3</NumberofBedrooms>
                    </BuildingConstruction>
                  </BuildingSummary>
                  <WaterHeating>
                    <WaterHeatingSystem>
                      <SystemIdentifier id="wh_noua"/>
                      <FuelType>natural gas</FuelType>
                      <WaterHeaterType>storage water heater</WaterHeaterType>
                      <TankVolume>40</TankVolume>
                      <HeatingCapacity>36000</HeatingCapacity>
                    </WaterHeatingSystem>
                  </WaterHeating>
                </BuildingDetails>
              </Building>
            </HPXML>
        "#;
        let root = parse_xml_document(xml).expect("xml must parse");
        let building = building_for_test(&root);
        let mut specs = Vec::new();
        let err = resolve_water_heaters(
            &building,
            building.climate_zone_iecc.as_deref(),
            &DefaultsStore::empty(),
            &mut specs,
            None,
            &mut Vec::new(),
        )
        .expect_err("a UA calculation failure fails the resolution");
        assert!(
            err.to_string().contains("wh_noua"),
            "the error names the water heater, got: {err}"
        );
    }

    /// The post-autosize rebuild carries the branch circuit from the raw
    /// parameters into the typed config: an autosized Python
    /// `ElectricResistanceWH` stores its circuit in `spec.parameters`, and the
    /// rebuild must not drop it back to the service default. A malformed
    /// payload fails naming the equipment rather than silently dropping it.
    #[test]
    fn rebuild_preserves_the_branch_circuit_from_params() {
        let mut params = Map::new();
        params.insert(
            "branch_circuit".to_string(),
            serde_json::json!({
                "voltage_v": 240.0,
                "breaker_a": 25,
                "phase_count": 1,
                "continuous_derate": 0.9,
            }),
        );
        let cfg = rebuild_wh_typed_config("Electric Resistance Water Heater", &params)
            .expect("the resistance water heater rebuilds from params");
        let typed = cfg
            .typed::<ElectricResistanceWaterHeaterConfig>()
            .expect("electric resistance wh config");
        assert_eq!(
            typed.branch_circuit,
            Some(BranchCircuitConfig {
                voltage_v: Some(240.0),
                breaker_a: 25,
                phase_count: Some(1),
                continuous_derate: Some(0.9),
            }),
            "the rebuild keeps the branch circuit the parameters carried"
        );

        let cfg = rebuild_wh_typed_config("Electric Resistance Water Heater", &Map::new())
            .expect("the resistance water heater rebuilds from params");
        assert!(
            cfg.typed::<ElectricResistanceWaterHeaterConfig>()
                .expect("electric resistance wh config")
                .branch_circuit
                .is_none(),
            "an absent branch_circuit stays unset"
        );

        let mut bad = Map::new();
        bad.insert(
            "branch_circuit".to_string(),
            serde_json::json!({"breaker_a": "thirty"}),
        );
        let err = rebuild_wh_typed_config("Electric Resistance Water Heater", &bad)
            .expect_err("a malformed branch_circuit payload fails the rebuild");
        assert!(
            err.to_string().contains("branch_circuit"),
            "the error names the field, got: {err}"
        );
    }
}
