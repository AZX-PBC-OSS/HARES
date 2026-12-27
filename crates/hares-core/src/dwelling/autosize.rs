//! HVAC and water heater capacity autosizing from building envelope model
//! and draw profile data.
//!
//! When HPXML equipment omits HeatingCapacity/CoolingCapacity, this module
//! computes the required capacity at design outdoor conditions using the
//! building's thermal model and ASHRAE 152 (or EPW) design temperatures.
//!
//! Oversizing factors per ACCA Manual S:
//! - Heating (furnace/non-HP): 1.4x (overridden by HPXML `<HeatingAutosizingFactor>`)
//! - Heating (heat pump): 1.25x — ACCA Manual S-2017 §4-5 (overridden by HPXML `<HeatingAutosizingFactor>`)
//! - Cooling: 1.15x (overridden by HPXML `<CoolingAutosizingFactor>`)
//!
//! HPXML `<AutosizingLimits>` elements (Min/Max capacity bounds) are
//! applied as a clamp on the final sized capacity when present.
//!
//! The legacy single-zone path scales the raw zone design load once by the
//! equipment's axis load fraction (`fraction_heating_load_served` for heating
//! and backup, `fraction_cooling_load_served` for cooling, each falling back
//! to `fraction_load_served`, default 1.0) before the oversizing factor and
//! clamps. Multi-zone design-day loads are not scaled: those fractions remain
//! runtime delivery shares. A zero axis fraction skips sizing entirely: the
//! spec keeps the positive capacity floor (1 Btu/h) equipment constructors
//! require, and the runtime holds the unit in `Standby`.
//!
//! ## Water heater autosizing
//!
//! For electric-resistance, gas and indirect storage water heaters with
//! `autosize_water_heater = true`, the module computes tank volume and heating
//! capacity using a First-Hour Rating methodology per DOE 10 CFR Part 430
//! Subpart B Appendix E. Heat pump water heaters instead size the compressor
//! from effective rated COP while sharing the bedroom-derived tank sizing:
//!
//! 1. Required FHR [GPH] is derived from bedroom count; no single standard
//!    tabulates these values — they are engineering convention values derived
//!    from applying the DOE FHR test procedure (10 CFR Part 430 Subpart B
//!    Appendix E) to typical residential hot-water usage patterns.
//! 2. Tank volume [gal] is sized by bedroom count.
//! 3. Heating capacity [W] is computed as the power needed to recover the
//!    FHR deficit (FHR − usable tank volume) at the design temperature rise
//!    (setpoint − mains temperature).
//! 4. A zero-bedroom home (a studio) sizes from the 50 gal default tank; an
//!    unavailable bedroom count, an out-of-range mains temperature or a
//!    non-positive capacity are input defects that fail the autosizing.

use hares_envelope::ThermalSolver;
use hares_envelope::thermal_solver::SiteLocation;
use hares_equipment::{DEFAULT_HPWH_RATED_COP, HPWH_COMPRESSOR_ELECTRICAL_INPUT_W};
use hares_input::{
    Building, DesignConditions, EquipmentSpec,
    hpxml::{
        rebuild_wh_typed_config,
        resolve_hvac::{
            DuctDseParams, deferred_dx_resolved_fields, merge_rebuilt_typed_config,
            rebuild_hvac_typed_config,
        },
    },
};
use hares_physics::ashrae152::design_temperatures_f;
use hares_physics::constants::{
    BTU_PER_HR_PER_W, OCCUPANT_LATENT_GAIN_W, OCCUPANT_SENSIBLE_GAIN_W,
};
use hares_physics::units::{temperature_c_to_f, temperature_f_to_c};
use hares_types::ZoneId;
use serde_json::{Map, Value, json};
use tracing::{error, warn};

use super::conversions::{HVAC_LOAD_FRACTION_KEYS, defers_capacity_to_autosizing};

/// ASHRAE 90.1 default indoor design setpoints [°C].
/// ASHRAE 90.1-2019 §6.4.3.1.1.
const DEFAULT_HEATING_SETPOINT_C: f64 = 21.1; // 70 °F
const DEFAULT_COOLING_SETPOINT_C: f64 = 23.9; // 75 °F

/// Manual S oversizing factors.
/// ACCA Manual S-2017 §4: equipment sizing based on design loads.
const HEATING_OVERSIZE_FACTOR: f64 = 1.4;
const COOLING_OVERSIZE_FACTOR: f64 = 1.15;

/// Manual S heat pump heating oversizing factor.
/// ACCA Manual S-2017 §4-5: heat pump heating mode oversizing is limited
/// to 1.25× because oversized heat pumps cycle excessively during mild
/// weather, degrading COP and increasing auxiliary heat runtime.
const HEATING_OVERSIZE_FACTOR_HEAT_PUMP: f64 = 1.25;

/// Backup heating capacity factor: sized to 100% of design heating load
/// with no oversizing per ACCA Manual S-2017
/// (overridden by HPXML `<BackupHeatingAutosizingFactor>`).
const BACKUP_CAPACITY_FACTOR: f64 = 1.0;

/// The positive capacity floor a zero axis load fraction leaves on the
/// spec: 1.0 Btu/h in watts. Equipment constructors require a strictly
/// positive rated capacity, and the runtime holds a zero-fraction unit in
/// `Standby`, so the floor is never delivered.
const POSITIVE_CAPACITY_FLOOR_W: f64 = 0.293_071_07;

/// Default lighting and plug load density for cooling autosizing [W/m²].
///
/// ASHRAE 62.2-2022 Appendix B: typical residential plug and lighting load
/// density ≈ 5 W/m². Used as a default when HPXML Lighting/PlugLoad elements
/// are absent.
const DEFAULT_LIGHTING_PLUG_DENSITY_W_M2: f64 = 5.0;

/// Default number of occupants for cooling autosizing.
///
/// ASHRAE 62.2-2022 Appendix B: two occupants for a typical single-family
/// residence. Sensible and latent gains per occupant are taken from
///    ASHRAE HoF 2021 Ch.18 Table 1 (OCCUPANT_SENSIBLE_GAIN_W,
///    OCCUPANT_LATENT_GAIN_W).
const DEFAULT_OCCUPANTS: f64 = 2.0;

// ── Water heater autosizing constants ──────────────────────────────────

/// Default water heater sizing factor (conservative — no oversizing).
/// DOE 10 CFR Part 430 Subpart B Appendix E: FHR methodology allows
/// engineering judgment for sizing factors.
const WATER_HEATER_SIZING_FACTOR: f64 = 1.0;

/// Default tank volume [gal] used when bedroom count is unavailable.
/// ASHRAE 90.2-2018: typical single-family storage water heater tank size.
const DEFAULT_TANK_VOLUME_GAL: f64 = 50.0;

/// Default element/burner capacity [W] for storage water heaters.
/// Typical residential electric water heater: 4500 W at 240 V.
/// ASHRAE 90.2-2018 Table 7.5.1.
const DEFAULT_ELEMENT_CAPACITY_W: f64 = 4_500.0;

/// Default hot water setpoint [°C] for sizing when not specified.
/// ASHRAE 90.2-2018 §7.5: storage water heater setpoint 125 °F (51.67 °C).
const DEFAULT_WH_SETPOINT_C: f64 = 51.67;

/// Usable tank fraction: fraction of rated volume that can be drawn before
/// the outlet temperature drops below the setpoint.
/// DOE 10 CFR Part 430 Subpart B Appendix E §2.4.1: draw until outlet
/// temperature drops 14 °C below the initial mean tank temperature.
/// 0.7 is the conventional usable fraction for residential storage tanks.
const USABLE_TANK_FRACTION: f64 = 0.7;

/// Density of water at conventional cold-water temperature (~60 °F / 15.6 °C).
/// ASHRAE HoF 2021 Ch.1: 8.33 lb/US gal is the conventional US engineering
/// value for water density. NOTE: at typical tank storage temperature
/// (50 °C / 125 °F) the density is ~8.23 lb/gal, but the conventional
/// 8.33 value is universally used in water heater sizing worksheets and
/// introduces <2% error in the capacity calculation.
const WATER_DENSITY_LB_PER_GAL: f64 = 8.33;

/// Conversion: 1 °C = 1.8 °F.
const DEG_F_PER_DEG_C: f64 = 1.8;

/// Pre-computed water energy factor for FHR capacity formula:
///   `WATER_DENSITY_LB_PER_GAL * DEG_F_PER_DEG_C / BTU_PER_HR_PER_W`
///   = 8.33 × 1.8 / 3.412141633 ≈ 4.3943
///
/// Used in: capacity_w = max(0, FHR_gph − usable_volume_gal) × factor × ΔT_C
const WATER_ENERGY_FACTOR: f64 = WATER_DENSITY_LB_PER_GAL * DEG_F_PER_DEG_C / BTU_PER_HR_PER_W;

/// Context bundle for autosizing: weather-derived design conditions and
/// duct parameters needed to rebuild typed equipment configs.
///
/// Groups together the EPW/ASHRAE 152 design temperature inputs and
/// ASHRAE 152 duct DSE parameters that `autosize_equipment_capacities`
/// requires, keeping the function signature under clippy's argument limit.
pub struct AutosizeContext {
    /// EPW design conditions from the weather file header, or `None`.
    pub design_conditions: Option<DesignConditions>,
    /// Weather file latitude [°N] for ASHRAE 152 fallback lookup.
    pub weather_lat: f64,
    /// Weather file longitude [°E] for ASHRAE 152 fallback lookup.
    pub weather_lon: f64,
    /// Weather file elevation [m above sea level] for Perez airmass correction.
    pub weather_elevation_m: f64,
    /// Duct DSE parameters for rebuilding typed equipment configs.
    pub duct_params: DuctDseParams,
    /// Sensible internal gains [W] for cooling autosizing.
    ///
    /// ACCA Manual J-2016 §7: cooling design loads must include sensible
    /// internal gains from occupancy, lighting, and appliances.
    /// Default: 2 occupants × 75 W/person (ASHRAE HoF 2021 Ch.18 Table 1) = 150 W
    /// + 5 W/m² lights/plug loads.
    ///
    /// Overridable via HPXML internal gains data.
    pub internal_gains_w: f64,
    /// Latent internal gains [W] for cooling autosizing latent load estimation.
    ///
    /// Default: 2 occupants × 55 W/person (ASHRAE HoF 2021 Ch.18 Table 1) = 110 W.
    /// Overridable via HPXML internal gains data.
    pub internal_gains_latent_w: f64,
}

/// The conditioned indoor zones in canonical zone-id order with their floor
/// areas.
fn conditioned_zones_with_areas(building: &Building) -> hares_types::Result<Vec<(ZoneId, f64)>> {
    let mut zones = Vec::new();
    for (index, zone) in building.zones.iter().enumerate() {
        if zone.kind != hares_types::SpaceKind::Indoor
            || zone.conditioning != hares_types::Conditioning::Conditioned
        {
            continue;
        }
        let id = ZoneId(u16::try_from(index + 1).map_err(|_| {
            hares_types::HaresError::Dwelling(
                "autosizing: zone index exceeds the u16 zone range".to_string(),
            )
        })?);
        let area = zone.floor_area_m2.ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "cooling autosizing: conditioned zone '{}' has no floor_area_m2; multi-zone design gains cannot be apportioned by conditioned floor area",
                zone.key
            ))
        })?;
        if !area.is_finite() || area <= 0.0 {
            return Err(hares_types::HaresError::Dwelling(format!(
                "cooling autosizing: conditioned zone '{}' floor_area_m2 must be finite and positive, got {area}",
                zone.key
            )));
        }
        zones.push((id, area));
    }
    Ok(zones)
}

/// Computes the design-day sensible and latent internal gains for one zone.
///
/// Single-zone dwellings return the untouched whole-building value. In a
/// multi-zone dwelling, per-zone Manual J declarations are used when present
/// and must cover every conditioned zone consistently; otherwise the
/// whole-building design gains are apportioned by conditioned floor area for
/// design-day sizing only.
fn manual_j_design_gains(
    inputs: &hares_input::hpxml::building::ManualJDesignInputs,
    declaration: &str,
) -> hares_types::Result<Option<(f64, f64)>> {
    match (inputs.sensible_w, inputs.latent_w, inputs.occupants) {
        (None, None, None) => Ok(None),
        (Some(sensible_w), Some(latent_w), Some(occupants)) => Ok(Some((
            sensible_w + occupants * OCCUPANT_SENSIBLE_GAIN_W,
            latent_w + occupants * OCCUPANT_LATENT_GAIN_W,
        ))),
        _ => Err(hares_types::HaresError::Dwelling(format!(
            "cooling autosizing: {declaration} Manual J design inputs must declare InternalLoadsSensible, InternalLoadsLatent, and NumberofOccupants consistently"
        ))),
    }
}

fn compute_zone_internal_gains(
    ctx: &AutosizeContext,
    building: &Building,
    zone_id: ZoneId,
) -> hares_types::Result<(f64, f64)> {
    if !building.is_multi_zone() {
        if ctx.internal_gains_w > 0.0 {
            return compute_default_internal_gains(ctx, building);
        }
        let index = usize::from(zone_id.0).saturating_sub(1);
        if let Some(key) = building.zones.get(index).map(|zone| &zone.key)
            && let Some((_, inputs)) = building
                .space_manual_j_inputs
                .iter()
                .find(|(declared_key, _)| declared_key == key)
            && let Some(gains) = manual_j_design_gains(inputs, "per-zone")?
        {
            return Ok(gains);
        }
        if let Some(gains) =
            manual_j_design_gains(&building.building_manual_j_inputs, "whole-building")?
        {
            return Ok(gains);
        }
        return compute_default_internal_gains(ctx, building);
    }
    let conditioned = conditioned_zones_with_areas(building)?;
    if building.space_manual_j_inputs.is_empty() {
        let (whole_sensible_w, whole_latent_w) =
            match manual_j_design_gains(&building.building_manual_j_inputs, "whole-building")? {
                Some(gains) => gains,
                None => compute_default_internal_gains(ctx, building)?,
            };
        let total_area: f64 = conditioned.iter().map(|(_, area)| *area).sum();
        let area = conditioned
            .iter()
            .find(|(candidate, _)| *candidate == zone_id)
            .map(|(_, area)| *area)
            .ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "cooling autosizing: design gains requested for non-conditioned zone {}",
                    zone_id.0
                ))
            })?;
        let share = area / total_area;
        return Ok((whole_sensible_w * share, whole_latent_w * share));
    }
    let mut found = None;
    for &(candidate_id, _) in &conditioned {
        let candidate_key = building
            .zones
            .get(usize::from(candidate_id.0).saturating_sub(1))
            .map(|zone| &zone.key)
            .ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "cooling autosizing: zone {} is not modelled",
                    candidate_id.0
                ))
            })?;
        let inputs = building
            .space_manual_j_inputs
            .iter()
            .find(|(declared_key, _)| declared_key == candidate_key)
            .map(|(_, inputs)| *inputs)
            .ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "cooling autosizing: per-zone Manual J design gains are present for some conditioned zones but absent for zone '{}'; declare Manual J inputs for every conditioned space or none",
                    candidate_key
                ))
            })?;
        let Some(gains) =
            manual_j_design_gains(&inputs, &format!("per-zone (zone '{candidate_key}')"))?
        else {
            return Err(hares_types::HaresError::Dwelling(format!(
                "cooling autosizing: per-zone Manual J design inputs for zone '{}' must declare InternalLoadsSensible, InternalLoadsLatent, and NumberofOccupants consistently",
                candidate_key
            )));
        };
        if candidate_id == zone_id {
            found = Some(gains);
        }
    }
    found.ok_or_else(|| {
        hares_types::HaresError::Dwelling(format!(
            "cooling autosizing: no per-zone Manual J design gains for zone {}",
            zone_id.0
        ))
    })
}

/// Compute default internal gains for cooling autosizing from building geometry.
///
/// Returns `(sensible_w, latent_w)`:
/// - Occupancy: `DEFAULT_OCCUPANTS` × per-capita gains from ASHRAE HoF 2021 Ch.18 Table 1
///   (OCCUPANT_SENSIBLE_GAIN_W, OCCUPANT_LATENT_GAIN_W).
/// - Lighting/plug: `DEFAULT_LIGHTING_PLUG_DENSITY_W_M2` × conditioned floor area.
///
/// Floor area is derived from `building.conditioned_volume_m3 / building.ceiling_height_m`,
/// falling back to the first conditioned zone's `floor_area_m2`.
///
/// If floor area cannot be determined (both sources are absent or zero), an
/// error naming the missing input is returned: sizing on occupancy-only
/// gains undersizes the home.
///
/// Override: when `ctx.internal_gains_w > 0.0`, the context-supplied values
/// take precedence (HPXML override path).
///
/// # Errors
///
/// No conditioned floor area is determinable from the building.
pub fn compute_default_internal_gains(
    ctx: &AutosizeContext,
    building: &Building,
) -> hares_types::Result<(f64, f64)> {
    // Override via AutosizeContext (HPXML-supplied values).
    if ctx.internal_gains_w > 0.0 {
        return Ok((ctx.internal_gains_w, ctx.internal_gains_latent_w));
    }

    // Occupancy: DEFAULT_OCCUPANTS × per-capita gains.
    // ASHRAE HoF 2021 Ch.18 Table 1: seated adult
    // sensible = 75 W, latent = 55 W.
    let occ_sensible = DEFAULT_OCCUPANTS * OCCUPANT_SENSIBLE_GAIN_W;
    let occ_latent = DEFAULT_OCCUPANTS * OCCUPANT_LATENT_GAIN_W;

    // Floor area from building geometry.
    let floor_area_m2 = (building.ceiling_height_m > 0.0)
        .then(|| building.conditioned_volume_m3 / building.ceiling_height_m)
        .or_else(|| {
            building
                .zones
                .iter()
                .find(|z| {
                    z.kind == hares_types::SpaceKind::Indoor
                        && z.conditioning == hares_types::Conditioning::Conditioned
                })
                .and_then(|z| z.floor_area_m2)
        });

    match floor_area_m2 {
        Some(area) if area > 0.0 => {
            let lights_and_plug = area * DEFAULT_LIGHTING_PLUG_DENSITY_W_M2;
            let sensible = occ_sensible + lights_and_plug;
            Ok((sensible, occ_latent))
        }
        _ => {
            // A home with no determinable conditioned floor area is an input
            // defect: sizing the cooling load on occupancy-only gains
            // undersizes every unit the home has.
            Err(hares_types::HaresError::Dwelling(
                "cooling autosizing: no conditioned floor area is determinable \
                 (no ceiling height and volume, and no conditioned zone floor \
                 area); lighting and plug gains cannot be sized"
                    .to_string(),
            ))
        }
    }
}

/// Returns `true` when the equipment spec name indicates a heat pump.
///
/// Matches the heat pump name patterns used by `resolve_hvac`:
/// abbreviated forms (`ASHP`, `GSHP`, `MSHP`, `WSHP`) and long-form
/// names containing "heat pump" (but excluding heat pump water heaters).
fn is_heat_pump_equipment(spec: &EquipmentSpec) -> bool {
    let name_lower = spec.name.to_lowercase();
    name_lower.contains("ashp")
        || name_lower.contains("gshp")
        || name_lower.contains("mshp")
        || name_lower.contains("wshp")
        || (name_lower.contains("heat pump") && !name_lower.contains("water"))
}

/// Returns `true` when the equipment spec name indicates an electric
/// resistance heating class.
///
/// These are the classes whose `eir` is the authoritative efficiency channel:
/// the resolver reads a direct `eir` ahead of any appliance efficiency, and the
/// config has no rating to resolve it against. The DX classes instead resolve
/// `eir` against their rating inside the DX parameter materializer, so their
/// parameter bag already carries it by autosize time and must not have a
/// caller-supplied scalar placeholder re-inserted over it.
fn is_electric_resistance_heating(spec: &EquipmentSpec) -> bool {
    matches!(
        spec.name.as_str(),
        "Electric Furnace" | "Electric Boiler" | "Electric Baseboard"
    )
}

/// Carry one field from a caller-supplied typed config into the parameter
/// bag used for its rebuild. A spec-level override replaces a stale bag
/// entry; otherwise the bag keeps its existing precedence.
fn preserve_typed_config_field(spec: &mut EquipmentSpec, field: &str) {
    if let Some(value) = spec.typed_overrides.get(field).cloned() {
        spec.parameters.insert(field.to_string(), value);
        return;
    }
    let value = spec
        .typed_config
        .as_ref()
        .and_then(|config| match &config.payload {
            hares_equipment::ConfigPayload::Typed {
                data: serde_json::Value::Object(fields),
                ..
            } => fields.get(field).cloned().or_else(|| {
                ["ducts", "duct"].into_iter().find_map(|container| {
                    fields
                        .get(container)
                        .and_then(serde_json::Value::as_object)
                        .and_then(|nested| nested.get(field))
                        .cloned()
                })
            }),
            _ => None,
        });
    if let Some(value) = value {
        spec.parameters.entry(field.to_string()).or_insert(value);
    }
}

/// The fraction of the zone's design load a spec's sizing axis serves, read
/// from the spec's parameter bag: the axis-specific key ahead of the
/// generic `fraction_load_served` a standalone heating or cooling system
/// writes, defaulting to 1.0 when the HPXML declared no fraction.
fn resolve_axis_load_fraction(params: &Map<String, Value>, axis_fraction_key: &str) -> f64 {
    params
        .get(axis_fraction_key)
        .and_then(Value::as_f64)
        .or_else(|| params.get("fraction_load_served").and_then(Value::as_f64))
        .unwrap_or(1.0)
}

/// Materialize the typed config's fraction declarations in the parameter bag
/// the autosize rebuild reads. Spec-level overrides outrank the typed payload;
/// dwelling-level overrides are applied afterwards by the assembly wrapper.
fn inherit_typed_load_fractions(specs: &mut [EquipmentSpec]) {
    for spec in specs {
        if !defers_capacity_to_autosizing(spec) {
            continue;
        }
        for key in HVAC_LOAD_FRACTION_KEYS {
            let value = spec.typed_overrides.get(key).cloned().or_else(|| {
                spec.typed_config
                    .as_ref()
                    .and_then(|config| match &config.payload {
                        hares_equipment::ConfigPayload::Typed {
                            data: Value::Object(fields),
                            ..
                        } => fields.get(key).cloned(),
                        _ => None,
                    })
            });
            if let Some(value) = value {
                spec.parameters.insert(key.to_string(), value);
            }
        }
    }
}

/// The HVAC autosizing flags a spec carries: heating, cooling, and backup
/// (cooler specs inherit the heater's backup flag but never consume it).
fn hvac_autosize_flags(spec: &EquipmentSpec) -> (bool, bool, bool) {
    let needs_heating = spec
        .parameters
        .get("autosize_heating")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let needs_cooling = spec
        .parameters
        .get("autosize_cooling")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Cooler specs share the base params (cloned before heater/cooler split
    // in resolve_hvac.rs), so they also inherit autosize_backup when a backup
    // system is declared. Cooler configs do not consume backup_capacity_w,
    // so computing backup capacity for them is wasted work and surprising.
    let needs_backup = spec
        .parameters
        .get("autosize_backup")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !spec.name.ends_with(" Cooler");
    (needs_heating, needs_cooling, needs_backup)
}

/// Pending autosize axes of a multi-head parameter bag, parsed by the shared
/// input-layer vocabulary rather than a second JSON reader.
fn multi_head_pending_axes(params: &Map<String, Value>) -> hares_types::Result<(bool, bool)> {
    hares_input::hpxml::multi_head::multi_head_pending_axes(params)
        .map_err(|err| hares_types::HaresError::Dwelling(format!("autosizing: {err}")))
}

fn spec_autosize_pending_axes(spec: &EquipmentSpec) -> hares_types::Result<(bool, bool, bool)> {
    if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
        let (heating, cooling) = multi_head_pending_axes(&spec.parameters)?;
        return Ok((heating, cooling, false));
    }
    Ok(hvac_autosize_flags(spec))
}

/// Whether `spec` requests any HVAC design-day autosizing.
pub(crate) fn needs_hvac_autosize(spec: &EquipmentSpec) -> bool {
    if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
        return multi_head_pending_axes(&spec.parameters)
            .map(|(heating, cooling)| heating || cooling)
            .unwrap_or(false);
    }
    let (heating, cooling, backup) = hvac_autosize_flags(spec);
    heating || cooling || backup
}

/// The design-day setpoint a composite head declares for `zone_id`, if any.
fn multi_head_head_design_setpoint_c(
    spec: &EquipmentSpec,
    zone_id: ZoneId,
    building: &Building,
    axis: &str,
) -> Option<f64> {
    let zone = building.zones.get(usize::from(zone_id.0).checked_sub(1)?)?;
    let heads_json = spec
        .typed_config
        .as_ref()
        .and_then(|config| match &config.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.get("heads").cloned(),
            _ => None,
        })
        .or_else(|| spec.parameters.get("heads").cloned())?;
    let head = heads_json
        .as_array()?
        .iter()
        .find(|head| head.get("zone_key").and_then(Value::as_str) == Some(zone.key.as_str()))?;
    let setpoint = head.get("setpoint")?;
    let source_key = format!("{axis}_setpoint_source");
    if let Some(value) = setpoint
        .get(source_key.as_str())
        .and_then(design_setpoint_from_source)
    {
        return Some(value);
    }
    let static_key = format!("{axis}_setpoint_c");
    setpoint.get(static_key.as_str()).and_then(Value::as_f64)
}

fn autosize_multi_head_spec(
    spec: &mut EquipmentSpec,
    building: &Building,
    heating_loads: &[(ZoneId, f64)],
    cooling_loads: &[(ZoneId, f64)],
    ctx: &AutosizeContext,
) -> hares_types::Result<()> {
    use hares_equipment::hvac::multi_head::config::{
        COMBINATION_RATIO_MAX, COMBINATION_RATIO_MIN, DEFAULT_DESIGN_COMBINATION_RATIO,
    };
    let (pending_heating, pending_cooling) = multi_head_pending_axes(&spec.parameters)?;
    if !pending_heating && !pending_cooling {
        return Ok(());
    }
    let display = spec.effective_instance_name().to_string();
    let heating_factor = spec
        .parameters
        .get("autosize_heating_factor")
        .and_then(Value::as_f64)
        .unwrap_or(HEATING_OVERSIZE_FACTOR_HEAT_PUMP);
    let cooling_factor = spec
        .parameters
        .get("autosize_cooling_factor")
        .and_then(Value::as_f64)
        .unwrap_or(COOLING_OVERSIZE_FACTOR);
    let heating_min = spec
        .parameters
        .get("autosize_heating_min_w")
        .and_then(Value::as_f64);
    let heating_max = spec
        .parameters
        .get("autosize_heating_max_w")
        .and_then(Value::as_f64);
    let cooling_min = spec
        .parameters
        .get("autosize_cooling_min_w")
        .and_then(Value::as_f64);
    let cooling_max = spec
        .parameters
        .get("autosize_cooling_max_w")
        .and_then(Value::as_f64);
    for (axis, min_w, max_w) in [
        ("heating", heating_min, heating_max),
        ("cooling", cooling_min, cooling_max),
    ] {
        for (name, value) in [("min", min_w), ("max", max_w)] {
            if let Some(value) = value
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' {axis} autosize {name} limit must be finite and positive, got {value}"
                )));
            }
        }
        if let (Some(min_w), Some(max_w)) = (min_w, max_w)
            && min_w > max_w
        {
            return Err(hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{display}' {axis} autosize limits are inverted: min {min_w} W exceeds max {max_w} W"
            )));
        }
    }
    let mut heating_sum = 0.0;
    let mut cooling_sum = 0.0;
    let mut heating_heads_pending = false;
    let mut cooling_heads_pending = false;
    {
        let heads = spec
            .parameters
            .get_mut("heads")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' carries no Multi Head Mini Split heads"
                ))
            })?;
        for head in heads.iter_mut() {
            let object = head.as_object_mut().ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' head entry is not an object"
                ))
            })?;
            let zone_key_text = object
                .get("zone_key")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    hares_types::HaresError::Dwelling(format!(
                        "autosizing: equipment '{display}' head has no zone_key"
                    ))
                })?
                .to_string();
            let zone_key = hares_types::ZoneKey::from(zone_key_text.as_str());
            let zone_index = building.zone_index_by_key(&zone_key).ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' head references unknown zone '{zone_key}'"
                ))
            })?;
            let zone_id = ZoneId(u16::try_from(zone_index + 1).map_err(|_| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: zone '{zone_key}' exceeds the u16 zone range"
                ))
            })?);
            let heating_missing = object.get("heating_capacity_w").is_none_or(Value::is_null);
            heating_heads_pending |= heating_missing;
            let heating_capacity = if heating_missing {
                let load = heating_loads
                    .iter()
                    .find(|(zone, _)| *zone == zone_id)
                    .map(|(_, capacity)| capacity.abs())
                    .ok_or_else(|| {
                        hares_types::HaresError::Envelope(format!(
                            "heating autosizing failed: no design-day load for zone {}",
                            zone_id.0
                        ))
                    })?;
                let sized = if load == 0.0 {
                    POSITIVE_CAPACITY_FLOOR_W
                } else {
                    load * heating_factor
                };
                object.insert("heating_capacity_w".to_string(), json!(sized));
                sized
            } else {
                object
                    .get("heating_capacity_w")
                    .and_then(Value::as_f64)
                    .filter(|capacity| capacity.is_finite() && *capacity > 0.0)
                    .ok_or_else(|| {
                        hares_types::HaresError::Dwelling(format!(
                            "autosizing: equipment '{display}' head has invalid heating_capacity_w"
                        ))
                    })?
            };
            let cooling_missing = object.get("cooling_capacity_w").is_none_or(Value::is_null);
            cooling_heads_pending |= cooling_missing;
            let cooling_capacity = if cooling_missing {
                let load = cooling_loads
                    .iter()
                    .find(|(zone, _)| *zone == zone_id)
                    .map(|(_, capacity)| capacity.abs())
                    .ok_or_else(|| {
                        hares_types::HaresError::Envelope(format!(
                            "cooling autosizing failed: no design-day load for zone {}",
                            zone_id.0
                        ))
                    })?;
                let sized = if load == 0.0 {
                    POSITIVE_CAPACITY_FLOOR_W
                } else {
                    load * cooling_factor
                };
                object.insert("cooling_capacity_w".to_string(), json!(sized));
                sized
            } else {
                object
                    .get("cooling_capacity_w")
                    .and_then(Value::as_f64)
                    .filter(|capacity| capacity.is_finite() && *capacity > 0.0)
                    .ok_or_else(|| {
                        hares_types::HaresError::Dwelling(format!(
                            "autosizing: equipment '{display}' head has invalid cooling_capacity_w"
                        ))
                    })?
            };
            heating_sum += heating_capacity;
            cooling_sum += cooling_capacity;
        }
    }
    let design_cr = spec
        .parameters
        .get("design_combination_ratio")
        .and_then(Value::as_f64)
        .unwrap_or(DEFAULT_DESIGN_COMBINATION_RATIO);
    if !design_cr.is_finite()
        || !(COMBINATION_RATIO_MIN..=COMBINATION_RATIO_MAX).contains(&design_cr)
    {
        return Err(hares_types::HaresError::Equipment(format!(
            "Multi Head Mini Split: design_combination_ratio must be in [{COMBINATION_RATIO_MIN}, {COMBINATION_RATIO_MAX}], got {design_cr}"
        )));
    }
    for (axis_key, label, head_sum, heads_pending, axis_min, axis_max) in [
        (
            "cooling",
            "cooling",
            cooling_sum,
            cooling_heads_pending,
            cooling_min,
            cooling_max,
        ),
        (
            "heating",
            "heating",
            heating_sum,
            heating_heads_pending,
            heating_min,
            heating_max,
        ),
    ] {
        let axis_value = spec.parameters.get(axis_key).ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{display}' has no {label} outdoor axis"
            ))
        })?;
        let outdoor_pending = hares_input::hpxml::multi_head::multi_head_axis_pending(
            axis_value,
            &format!("Multi Head Mini Split {label}"),
        )
        .map_err(|err| hares_types::HaresError::Dwelling(format!("autosizing: {err}")))?;
        if outdoor_pending {
            let mut target_top = head_sum / design_cr;
            if let Some(min_w) = axis_min {
                target_top = target_top.max(min_w);
            }
            if let Some(max_w) = axis_max {
                target_top = target_top.min(max_w);
            }
            if !target_top.is_finite() || target_top <= 0.0 {
                return Err(hares_types::HaresError::Equipment(format!(
                    "Multi Head Mini Split {label}: autosized outdoor capacity must be finite and positive, got {target_top}"
                )));
            }
            let axis_value = spec.parameters.get_mut(axis_key).ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' has no {label} outdoor axis"
                ))
            })?;
            let axis_object = axis_value.as_object_mut().ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' {label} outdoor axis is not an object"
                ))
            })?;
            let ratios: Vec<f64> = axis_object
                .get("stage_capacity_ratios")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    hares_types::HaresError::Dwelling(format!(
                        "autosizing: equipment '{display}' {label} axis has no stage_capacity_ratios"
                    ))
                })?
                .iter()
                .map(|value| value.as_f64().filter(|v| v.is_finite() && *v > 0.0))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| {
                    hares_types::HaresError::Dwelling(format!(
                        "autosizing: equipment '{display}' {label} axis has malformed stage_capacity_ratios"
                    ))
                })?;
            let top_ratio = *ratios.last().ok_or_else(|| {
                hares_types::HaresError::Dwelling(format!(
                    "autosizing: equipment '{display}' {label} axis has an empty stage ratio ladder"
                ))
            })?;
            let scale = target_top / top_ratio;
            let stages: Vec<f64> = ratios.iter().map(|ratio| ratio * scale).collect();
            axis_object.remove("stage_capacity_ratios");
            axis_object.insert("stage_capacities_w".to_string(), json!(stages));
        } else if heads_pending && (axis_min.is_some() || axis_max.is_some()) {
            return Err(hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{display}' {label}: parent AutosizingLimits apply to the \
                 autosized outdoor unit capacity and cannot be combined with an explicit outdoor \
                 axis and autosized indoor heads"
            )));
        }
        let axis_value = spec.parameters.get(axis_key).ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{display}' has no {label} outdoor axis"
            ))
        })?;
        let outdoor_rated = hares_input::hpxml::multi_head::multi_head_axis_rated_capacity(
            axis_value,
            &format!("Multi Head Mini Split {label}"),
        )
        .map_err(|err| hares_types::HaresError::Dwelling(format!("autosizing: {err}")))?;
        let cr = head_sum / outdoor_rated;
        if !cr.is_finite() || !(COMBINATION_RATIO_MIN..=COMBINATION_RATIO_MAX).contains(&cr) {
            return Err(hares_types::HaresError::Equipment(format!(
                "Multi Head Mini Split {label}: combination ratio {cr} is outside the supported [{COMBINATION_RATIO_MIN}, {COMBINATION_RATIO_MAX}] envelope"
            )));
        }
    }
    for key in [
        "autosize_heating_factor",
        "autosize_cooling_factor",
        "autosize_heating_min_w",
        "autosize_heating_max_w",
        "autosize_cooling_min_w",
        "autosize_cooling_max_w",
    ] {
        spec.parameters.remove(key);
    }
    let mut rebuilt =
        rebuild_hvac_typed_config("Multi Head Mini Split", &spec.parameters, &ctx.duct_params)
            .map_err(|err| hares_types::HaresError::Dwelling(format!("autosize rebuild: {err}")))?;
    rebuilt.name = display;
    spec.typed_config = Some(rebuilt);
    Ok(())
}

/// Resolve one autosized equipment spec's target `ZoneId`.
///
/// Multi-zone buildings require an explicit `zone_key` or numeric `zone_id`
/// binding; single-zone dwellings fall back to the thermal solver's legacy
/// primary indoor zone.
fn resolve_autosize_zone_id(
    spec: &EquipmentSpec,
    building: &Building,
    thermal: &ThermalSolver,
) -> hares_types::Result<ZoneId> {
    if !building.is_multi_zone() {
        return Ok(thermal.config().indoor_zone_id);
    }
    let raw_zone_id = spec
        .parameters
        .get("zone_id")
        .and_then(Value::as_f64)
        .filter(|value| {
            value.is_finite()
                && *value >= 1.0
                && value.fract() == 0.0
                && *value <= f64::from(u16::MAX)
        })
        .map(|value| ZoneId(value as u16));
    let typed_zone_id = spec
        .typed_config
        .as_ref()
        .map(hares_equipment::EquipmentConfig::zone_id)
        .transpose()?
        .flatten();
    if let (Some(raw), Some(typed)) = (raw_zone_id, typed_zone_id)
        && raw != typed
    {
        return Err(hares_types::HaresError::Dwelling(format!(
            "autosizing: equipment '{}' has conflicting zone bindings: raw zone_id is {} but the typed config names {}",
            spec.effective_instance_name(),
            raw.0,
            typed.0
        )));
    }
    let numeric_zone_id = raw_zone_id.or(typed_zone_id);
    if let Some(key) = spec.zone_key.as_ref() {
        let index = building.zone_index_by_key(key).ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' references unknown zone '{}'",
                spec.effective_instance_name(),
                key
            ))
        })?;
        let zone = &building.zones[index];
        if zone.kind != hares_types::SpaceKind::Indoor
            || zone.conditioning != hares_types::Conditioning::Conditioned
        {
            return Err(hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' targets zone '{}' which is not a conditioned indoor zone",
                spec.effective_instance_name(),
                key
            )));
        }
        let id = ZoneId(u16::try_from(index + 1).map_err(|_| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: zone '{}' id exceeds the u16 zone range",
                key
            ))
        })?);
        if let Some(numeric) = numeric_zone_id
            && numeric != id
        {
            return Err(hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' has conflicting zone bindings: zone_key '{}' resolves to zone {}, but zone_id is {}",
                spec.effective_instance_name(),
                key,
                id.0,
                numeric.0
            )));
        }
        return Ok(id);
    }
    if let Some(id) = numeric_zone_id {
        let index = usize::from(id.0).saturating_sub(1);
        let zone = building.zones.get(index).ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' targets zone {} which is not modelled",
                spec.effective_instance_name(),
                id.0
            ))
        })?;
        if zone.kind != hares_types::SpaceKind::Indoor
            || zone.conditioning != hares_types::Conditioning::Conditioned
        {
            return Err(hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' targets zone {} which is not a conditioned indoor zone",
                spec.effective_instance_name(),
                id.0
            )));
        }
        return Ok(id);
    }
    Err(hares_types::HaresError::Dwelling(format!(
        "autosizing: equipment '{}' has no resolved zone binding in a multi-zone building",
        spec.effective_instance_name()
    )))
}

/// The conditioned indoor zone ids in building order.
fn conditioned_zone_ids(building: &Building) -> hares_types::Result<Vec<ZoneId>> {
    let mut ids = Vec::new();
    for (index, zone) in building.zones.iter().enumerate() {
        if zone.kind == hares_types::SpaceKind::Indoor
            && zone.conditioning == hares_types::Conditioning::Conditioned
        {
            let id = u16::try_from(index + 1).map_err(|_| {
                hares_types::HaresError::Dwelling(
                    "autosizing: zone index exceeds the u16 zone range".to_string(),
                )
            })?;
            ids.push(ZoneId(id));
        }
    }
    Ok(ids)
}

/// Read a constant design setpoint or the midnight value of a daily design
/// profile from its serialized source.
fn design_setpoint_from_source(value: &Value) -> Option<f64> {
    let source = serde_json::from_value::<hares_types::ScheduleSourceConfig>(value.clone()).ok()?;
    match source {
        hares_types::ScheduleSourceConfig::Constant(setpoint) => Some(setpoint),
        hares_types::ScheduleSourceConfig::DailyProfile { weekday, .. } => Some(weekday[0]),
        _ => None,
    }
}

/// Read an equipment's constant design setpoint or the midnight value of
/// its daily design profile.
fn spec_design_setpoint_c(spec: &EquipmentSpec, axis: &str) -> Option<f64> {
    let static_key = format!("{axis}_setpoint_c");
    if let Some(setpoint) = spec
        .parameters
        .get(static_key.as_str())
        .and_then(Value::as_f64)
    {
        return Some(setpoint);
    }
    let source_key = format!("{axis}_setpoint_source");
    if let Some(setpoint) = spec
        .parameters
        .get(source_key.as_str())
        .and_then(design_setpoint_from_source)
    {
        return Some(setpoint);
    }
    let hares_equipment::ConfigPayload::Typed { data, .. } = &spec.typed_config.as_ref()?.payload
    else {
        return None;
    };
    let setpoints = data.get("setpoint")?;
    if let Some(setpoint) = setpoints
        .get(format!("{axis}_setpoint_source"))
        .and_then(design_setpoint_from_source)
    {
        return Some(setpoint);
    }
    setpoints
        .get(format!("{axis}_setpoint_c"))
        .and_then(Value::as_f64)
}

/// Resolve one zone's heating design setpoint from an explicitly bound
/// equipment spec, the zone declaration, the building profile, or the
/// ASHRAE 90.1 default, in that order.
fn resolve_zone_heating_setpoint_c(
    building: &Building,
    zone_id: ZoneId,
    specs: &[EquipmentSpec],
    spec_zone_ids: &[Option<ZoneId>],
) -> f64 {
    for (spec, spec_zone) in specs.iter().zip(spec_zone_ids) {
        if *spec_zone == Some(zone_id)
            && let Some(setpoint) = spec_design_setpoint_c(spec, "heating")
        {
            return setpoint;
        }
    }
    for spec in specs {
        if hares_input::hpxml::is_multi_head_mini_split(&spec.name)
            && let Some(setpoint) =
                multi_head_head_design_setpoint_c(spec, zone_id, building, "heating")
        {
            return setpoint;
        }
    }
    let index = usize::from(zone_id.0).saturating_sub(1);
    if let Some(setpoint) = building
        .zones
        .get(index)
        .and_then(|zone| zone.heating_setpoint_c)
    {
        return setpoint;
    }
    if let Some(profile) = building.heating_weekday_setpoints_c.as_ref()
        && !profile.is_empty()
    {
        return profile[0];
    }
    DEFAULT_HEATING_SETPOINT_C
}

/// Resolve one zone's cooling design setpoint from an explicitly bound
/// equipment spec, the zone declaration, the building profile, or the
/// ASHRAE 90.1 default, in that order.
fn resolve_zone_cooling_setpoint_c(
    building: &Building,
    zone_id: ZoneId,
    specs: &[EquipmentSpec],
    spec_zone_ids: &[Option<ZoneId>],
) -> f64 {
    for (spec, spec_zone) in specs.iter().zip(spec_zone_ids) {
        if *spec_zone == Some(zone_id)
            && let Some(setpoint) = spec_design_setpoint_c(spec, "cooling")
        {
            return setpoint;
        }
    }
    for spec in specs {
        if hares_input::hpxml::is_multi_head_mini_split(&spec.name)
            && let Some(setpoint) =
                multi_head_head_design_setpoint_c(spec, zone_id, building, "cooling")
        {
            return setpoint;
        }
    }
    let index = usize::from(zone_id.0).saturating_sub(1);
    if let Some(setpoint) = building
        .zones
        .get(index)
        .and_then(|zone| zone.cooling_setpoint_c)
    {
        return setpoint;
    }
    if let Some(profile) = building.cooling_weekday_setpoints_c.as_ref()
        && !profile.is_empty()
    {
        return profile[0];
    }
    DEFAULT_COOLING_SETPOINT_C
}

/// The zone-binding lookup used by multi-zone design setpoint resolution.
/// One entry per spec, naming the explicitly bound zone of every HVAC
/// setpoint-bearing spec regardless of whether that spec is autosizing.
fn design_zone_ids_for(
    specs: &[EquipmentSpec],
    building: &Building,
    thermal: &ThermalSolver,
) -> hares_types::Result<Vec<Option<ZoneId>>> {
    specs
        .iter()
        .map(|spec| {
            if hares_input::hpxml::is_hvac_setpoint_equipment(&spec.name) {
                resolve_autosize_zone_id(spec, building, thermal).map(Some)
            } else {
                Ok(None)
            }
        })
        .collect()
}

/// Autosize HVAC equipment capacities for all specs that are missing
/// explicit capacity values from HPXML.
///
/// Runs after the thermal solver has been built, using the building's RC
/// model to compute the heating and cooling loads at ASHRAE design conditions.
///
/// For each equipment spec with `autosize_heating`, `autosize_cooling`, or
/// `autosize_backup` flags in its params:
///
/// 1. Determine design outdoor temperature from EPW "Extremes" header or
///    ASHRAE 152 climate station lookup (fallback).
/// 2. Call [`ThermalSolver::autosize_design_day_heating`] /
///    [`ThermalSolver::autosize_design_day_cooling`] to compute the
///    required HVAC capacity via iterative design-day simulation (<xref>EnergyPlus
///    SizingManager.cc ZoneSizingCalc methodology</xref>).
/// 3. On the legacy scalar path, scale the raw design load by the axis load
///    fraction (`fraction_heating_load_served` /
///    `fraction_cooling_load_served`, falling back to `fraction_load_served`,
///    default 1.0) before oversizing and clamping. Multi-zone loads stay
///    unscaled because the fraction is a runtime delivery share. A zero
///    fraction skips the design-day simulation: the spec keeps the positive
///    capacity floor and the runtime holds the unit in `Standby`.
/// 4. Apply oversizing factor from HPXML `<HeatingAutosizingFactor>` /
///    `<CoolingAutosizingFactor>` when present; fall back to Manual S
///    defaults (1.4x heating, 1.15x cooling) when absent.
///    Backup heating uses 100% of design load (no Manual S oversizing).
/// 5. Apply capacity limits from HPXML `<AutosizingLimits>` when present
///    (clamp to Min/Max after oversizing).
/// 6. Update the equipment spec's parameters and rebuild its typed config.
///
/// # Arguments
///
/// * `specs` - Equipment specs from HPXML resolution (mutated in place).
/// * `thermal` - The assembled building thermal solver.
/// * `ctx` - Autosizing context (design conditions, weather location, duct params).
/// * `building` - HPXML building data (for setpoint defaults and site lat/lon).
/// * `overrides` - The dwelling's effective override layers, applied after the
///   typed config's own declarations and before any design-day work.
pub(crate) fn autosize_equipment_capacities(
    specs: &mut [EquipmentSpec],
    thermal: &ThermalSolver,
    ctx: &AutosizeContext,
    building: &Building,
    overrides: &Value,
) -> hares_types::Result<()> {
    inherit_typed_load_fractions(specs);
    super::conversions::apply_hvac_load_fraction_overrides_for_autosize(specs, overrides)?;

    // Resolve outdoor design temperatures.
    // Prefer EPW design conditions; fall back to ASHRAE 152 station lookup.
    let (heating_design_c, cooling_design_c) = resolve_design_temperatures(
        ctx.design_conditions,
        ctx.weather_lat,
        ctx.weather_lon,
        building.site.latitude_deg,
        building.site.longitude_deg,
    );

    let multi_zone = building.is_multi_zone();
    let mut spec_zone_ids: Vec<Option<ZoneId>> = Vec::with_capacity(specs.len());
    for spec in specs.iter() {
        let (needs_heating, needs_cooling, needs_backup) = spec_autosize_pending_axes(spec)?;
        let zone_id = if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
            None
        } else if needs_heating || needs_cooling || needs_backup {
            Some(resolve_autosize_zone_id(spec, building, thermal)?)
        } else {
            None
        };
        spec_zone_ids.push(zone_id);
    }
    let design_zone_ids = design_zone_ids_for(specs, building, thermal)?;
    let spec_heating_setpoints: Vec<f64> = specs
        .iter()
        .zip(&spec_zone_ids)
        .map(|(spec, zone_id)| match zone_id {
            Some(zone_id) if multi_zone => {
                resolve_zone_heating_setpoint_c(building, *zone_id, specs, &design_zone_ids)
            }
            _ => resolve_heating_setpoint_c(spec, building),
        })
        .collect();
    let spec_cooling_setpoints: Vec<f64> = specs
        .iter()
        .zip(&spec_zone_ids)
        .map(|(spec, zone_id)| match zone_id {
            Some(zone_id) if multi_zone => {
                resolve_zone_cooling_setpoint_c(building, *zone_id, specs, &design_zone_ids)
            }
            _ => resolve_cooling_setpoint_c(spec, building),
        })
        .collect();

    // Compute internal gains for cooling autosizing on the single-zone path.
    // ACCA Manual J-2016 section 7: cooling design loads must include sensible
    // internal gains from occupancy, lighting, and appliances.
    let (internal_gains_w, internal_gains_latent_w) = if multi_zone {
        (0.0, 0.0)
    } else {
        compute_zone_internal_gains(ctx, building, thermal.config().indoor_zone_id)?
    };

    let mut heating_loads: Vec<(ZoneId, f64)> = Vec::new();
    let mut cooling_loads: Vec<(ZoneId, f64)> = Vec::new();
    if multi_zone {
        let conditioned_zones = conditioned_zone_ids(building)?;
        let heating_requested = specs.iter().zip(&spec_zone_ids).any(|(spec, _)| {
            let (needs_heating, _, needs_backup) =
                spec_autosize_pending_axes(spec).unwrap_or((false, false, false));
            (needs_heating || needs_backup)
                && resolve_axis_load_fraction(&spec.parameters, "fraction_heating_load_served")
                    > 0.0
        });
        let cooling_requested = specs.iter().zip(&spec_zone_ids).any(|(spec, _)| {
            let (_, needs_cooling, _) =
                spec_autosize_pending_axes(spec).unwrap_or((false, false, false));
            needs_cooling
                && resolve_axis_load_fraction(&spec.parameters, "fraction_cooling_load_served")
                    > 0.0
        });
        if heating_requested {
            let targets: Vec<(ZoneId, f64)> = conditioned_zones
                .iter()
                .map(|&zone_id| {
                    (
                        zone_id,
                        resolve_zone_heating_setpoint_c(building, zone_id, specs, &design_zone_ids),
                    )
                })
                .collect();
            heating_loads = thermal
                .autosize_design_day_heating_multizone(&targets, heating_design_c)
                .map_err(|err| {
                    hares_types::HaresError::Envelope(format!("heating autosizing failed: {err}"))
                })?;
        }
        if cooling_requested {
            let targets: Vec<(ZoneId, f64)> = conditioned_zones
                .iter()
                .map(|&zone_id| {
                    (
                        zone_id,
                        resolve_zone_cooling_setpoint_c(building, zone_id, specs, &design_zone_ids),
                    )
                })
                .collect();
            let gains: Vec<(ZoneId, f64)> = targets
                .iter()
                .map(|(zone_id, _)| {
                    compute_zone_internal_gains(ctx, building, *zone_id)
                        .map(|(sensible_w, _)| (*zone_id, sensible_w))
                })
                .collect::<hares_types::Result<Vec<_>>>()?;
            cooling_loads = thermal
                .autosize_design_day_cooling_multizone(
                    &targets,
                    cooling_design_c,
                    SiteLocation {
                        latitude_deg: ctx.weather_lat,
                        longitude_deg: ctx.weather_lon,
                        elevation_m: ctx.weather_elevation_m,
                    },
                    &gains,
                )
                .map_err(|err| {
                    hares_types::HaresError::Envelope(format!("cooling autosizing failed: {err}"))
                })?;
        }
    }

    for (spec_index, spec) in specs.iter_mut().enumerate() {
        if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
            autosize_multi_head_spec(spec, building, &heating_loads, &cooling_loads, ctx)?;
            continue;
        }
        let (needs_heating, needs_cooling, needs_backup) = hvac_autosize_flags(spec);
        if !needs_heating && !needs_cooling && !needs_backup {
            continue;
        }
        let zone_id = spec_zone_ids[spec_index].ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "autosizing: equipment '{}' has no resolved zone binding",
                spec.effective_instance_name()
            ))
        })?;

        // The rebuild contract at the end of the loop: a spec whose typed
        // config existed (placeholders to replace) or which carried autosize
        // flags (a pending typed config) leaves the loop with a typed config.
        let had_typed_config = spec.typed_config.is_some();
        let had_autosize_flags = spec.parameters.contains_key("autosize_heating")
            || spec.parameters.contains_key("autosize_cooling")
            || spec.parameters.contains_key("autosize_backup");

        // Determine indoor design setpoints.
        // Prefer the equipment's own setpoint; fall back to building setpoints;
        // fall back to ASHRAE 90.1 defaults.
        let heating_setpoint_c = spec_heating_setpoints[spec_index];
        let cooling_setpoint_c = spec_cooling_setpoints[spec_index];
        let (zone_internal_gains_w, zone_internal_gains_latent_w) = if needs_cooling && multi_zone {
            compute_zone_internal_gains(ctx, building, zone_id)?
        } else {
            (internal_gains_w, internal_gains_latent_w)
        };

        if needs_heating {
            let axis_fraction =
                resolve_axis_load_fraction(&spec.parameters, "fraction_heating_load_served");
            // The legacy scalar path sizes to the axis fraction's share.
            // Multi-zone equipment instead receives the zone's full raw load;
            // its fraction remains a runtime delivery share.
            let (raw_capacity, factor, sized_capacity) = if axis_fraction > 0.0 {
                let raw_capacity = if multi_zone {
                    heating_loads
                        .iter()
                        .find(|(zone, _)| *zone == zone_id)
                        .map(|(_, capacity)| capacity.abs())
                        .ok_or_else(|| {
                            hares_types::HaresError::Envelope(format!(
                                "heating autosizing failed: no design-day load for zone {}",
                                zone_id.0
                            ))
                        })?
                } else {
                    thermal
                        .autosize_design_day_heating(zone_id, heating_setpoint_c, heating_design_c)
                        .map_err(|err| {
                            hares_types::HaresError::Envelope(format!(
                                "heating autosizing failed: {err}"
                            ))
                        })?
                        .abs()
                };

                // Oversizing factor: prefer HPXML <HeatingAutosizingFactor>;
                // fall back to ACCA Manual S default 1.4x.
                let has_factor_override = spec.parameters.get("autosize_heating_factor").is_some();
                let mut factor = spec
                    .parameters
                    .get("autosize_heating_factor")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(HEATING_OVERSIZE_FACTOR);

                // Heat pumps in heating mode are limited to 1.25× oversizing
                // per ACCA Manual S-2017 §4-5: oversized heat pumps cycle
                // excessively during mild weather, degrading COP and
                // increasing auxiliary heat runtime. The HPXML
                // <HeatingAutosizingFactor> override takes precedence when
                // present.
                if is_heat_pump_equipment(spec) {
                    if !has_factor_override {
                        // Default factor path: cap at 1.25×.
                        if factor > HEATING_OVERSIZE_FACTOR_HEAT_PUMP + f64::EPSILON {
                            tracing::debug!(
                                equipment = %spec.name,
                                requested = factor,
                                clamped = HEATING_OVERSIZE_FACTOR_HEAT_PUMP,
                                "heat pump heating factor clamped to Manual S §4-5 limit (1.25×)"
                            );
                            factor = HEATING_OVERSIZE_FACTOR_HEAT_PUMP;
                        }
                    } else if factor > HEATING_OVERSIZE_FACTOR_HEAT_PUMP + f64::EPSILON {
                        // the HPXML override exceeds the Manual S heat pump limit;
                        // warn but respect override (user explicitly chose a
                        // non-standard factor).
                        warn!(
                            equipment = %spec.name,
                            factor,
                            manual_s_limit = HEATING_OVERSIZE_FACTOR_HEAT_PUMP,
                            "HPXML <HeatingAutosizingFactor> exceeds ACCA Manual S-2017 §4-5 \
                             heat pump heating limit of 1.25×; override is respected but may \
                             cause excessive cycling"
                        );
                    }
                }

                let sizing_load = if multi_zone {
                    raw_capacity
                } else {
                    raw_capacity * axis_fraction
                };
                let mut sized_capacity = if multi_zone && sizing_load == 0.0 {
                    POSITIVE_CAPACITY_FLOOR_W
                } else {
                    sizing_load * factor
                };

                // Apply capacity limits from HPXML <AutosizingLimits> if
                // present. The clamps apply to the sizing load; a zero
                // fraction skips them entirely so a minimum clamp cannot
                // lift a unit that serves no load out of the floor.
                if let Some(min_w) = spec
                    .parameters
                    .get("autosize_heating_min_w")
                    .and_then(|v| v.as_f64())
                {
                    sized_capacity = sized_capacity.max(min_w);
                }
                if let Some(max_w) = spec
                    .parameters
                    .get("autosize_heating_max_w")
                    .and_then(|v| v.as_f64())
                {
                    let unclamped = sized_capacity;
                    sized_capacity = sized_capacity.min(max_w);
                    if unclamped > max_w + f64::EPSILON {
                        tracing::debug!(
                            equipment = %spec.name,
                            max_w,
                            clamped_capacity = sized_capacity,
                            "heating capacity clamped to <AutosizingLimits> maximum"
                        );
                    }
                }
                (raw_capacity, factor, sized_capacity)
            } else {
                // A zero axis fraction serves none of the zone's design load
                // and the runtime holds the unit in `Standby`, so skip the
                // design-day simulation and leave the strictly positive floor
                // the equipment constructor requires.
                tracing::info!(
                    equipment = %spec.name,
                    "heating axis load fraction is zero; sized to the positive \
                     capacity floor and held in Standby at runtime"
                );
                (0.0, 1.0, POSITIVE_CAPACITY_FLOOR_W)
            };

            // Remove factor and limit params consumed by autosizing.
            spec.parameters.remove("autosize_heating_factor");
            spec.parameters.remove("autosize_heating_min_w");
            spec.parameters.remove("autosize_heating_max_w");

            if sized_capacity > 0.0 {
                // Remove the non-canonical "capacity_w" key (inserted by
                // the Python typed-equipment bindings) now that the
                // canonical "heating_capacity_w" is set.
                spec.parameters.remove("capacity_w");
                spec.parameters
                    .insert("heating_capacity_w".to_string(), json!(sized_capacity));
                spec.parameters.remove("autosize_heating");
                tracing::info!(
                    equipment = %spec.name,
                    raw_capacity_w = raw_capacity,
                    sized_capacity_w = sized_capacity,
                    factor,
                    design_outdoor_c = heating_design_c,
                    indoor_setpoint_c = heating_setpoint_c,
                    "autosized heating capacity"
                );
            } else {
                error!(
                    equipment = %spec.name,
                    raw_capacity_w = raw_capacity,
                    factor,
                    design_outdoor_c = heating_design_c,
                    "autosize heating capacity: solve returned zero — \
                     check model configuration"
                );
            }
        }

        if needs_cooling {
            // Cooling autosizing: run a design-day simulation on July 21
            // using ASHRAE 1% DB profile with clear-sky solar gains.
            // This replaces the single-condition solar noon approach with
            // a full 24-hour diurnal cycle, capturing the interaction
            // between thermal mass lag, outdoor temperature peak (3 to 4 PM),
            // and solar gain coincidence. Reference: EnergyPlus
            // SizingManager.cc:285-390 (ZoneSizingCalc design-day methodology).
            let axis_fraction =
                resolve_axis_load_fraction(&spec.parameters, "fraction_cooling_load_served");
            // As on the heating axis, the legacy scalar path scales by the
            // delivery share while the multi-zone path retains the raw load.
            // A zero fraction skips the design-day simulation entirely.
            let (raw_capacity, factor, sized_capacity) = if axis_fraction > 0.0 {
                let raw_capacity = if multi_zone {
                    cooling_loads
                        .iter()
                        .find(|(zone, _)| *zone == zone_id)
                        .map(|(_, capacity)| capacity.abs())
                        .ok_or_else(|| {
                            hares_types::HaresError::Envelope(format!(
                                "cooling autosizing failed: no design-day load for zone {}",
                                zone_id.0
                            ))
                        })?
                } else {
                    thermal
                        .autosize_design_day_cooling(
                            zone_id,
                            cooling_setpoint_c,
                            cooling_design_c,
                            SiteLocation {
                                latitude_deg: ctx.weather_lat,
                                longitude_deg: ctx.weather_lon,
                                elevation_m: ctx.weather_elevation_m,
                            },
                            internal_gains_w,
                        )
                        .map_err(|err| {
                            hares_types::HaresError::Envelope(format!(
                                "cooling autosizing failed: {err}"
                            ))
                        })?
                        .abs()
                };

                // Oversizing factor: prefer HPXML <CoolingAutosizingFactor>;
                // fall back to ACCA Manual S default 1.15x.
                let factor = spec
                    .parameters
                    .get("autosize_cooling_factor")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(COOLING_OVERSIZE_FACTOR);

                let sizing_load = if multi_zone {
                    raw_capacity
                } else {
                    raw_capacity * axis_fraction
                };
                let mut sized_capacity = if multi_zone && sizing_load == 0.0 {
                    POSITIVE_CAPACITY_FLOOR_W
                } else {
                    sizing_load * factor
                };

                // Apply capacity limits from HPXML <AutosizingLimits> if
                // present. As on the heating axis, the clamps apply to the
                // sizing load and a zero fraction skips them entirely.
                if let Some(min_w) = spec
                    .parameters
                    .get("autosize_cooling_min_w")
                    .and_then(|v| v.as_f64())
                {
                    sized_capacity = sized_capacity.max(min_w);
                }
                if let Some(max_w) = spec
                    .parameters
                    .get("autosize_cooling_max_w")
                    .and_then(|v| v.as_f64())
                {
                    let unclamped = sized_capacity;
                    sized_capacity = sized_capacity.min(max_w);
                    if unclamped > max_w + f64::EPSILON {
                        tracing::debug!(
                            equipment = %spec.name,
                            max_w,
                            clamped_capacity = sized_capacity,
                            "cooling capacity clamped to <AutosizingLimits> maximum"
                        );
                    }
                }
                (raw_capacity, factor, sized_capacity)
            } else {
                tracing::info!(
                    equipment = %spec.name,
                    "cooling axis load fraction is zero; sized to the positive \
                     capacity floor and held in Standby at runtime"
                );
                (0.0, 1.0, POSITIVE_CAPACITY_FLOOR_W)
            };

            // Remove factor and limit params consumed by autosizing.
            spec.parameters.remove("autosize_cooling_factor");
            spec.parameters.remove("autosize_cooling_min_w");
            spec.parameters.remove("autosize_cooling_max_w");

            if sized_capacity > 0.0 {
                // Remove the non-canonical "capacity_w" key (inserted by
                // the Python typed-equipment bindings) now that the
                // canonical "cooling_capacity_w" is set.
                spec.parameters.remove("capacity_w");
                spec.parameters
                    .insert("cooling_capacity_w".to_string(), json!(sized_capacity));
                spec.parameters.remove("autosize_cooling");
                tracing::info!(
                    equipment = %spec.name,
                    raw_capacity_w = raw_capacity,
                    sized_capacity_w = sized_capacity,
                    factor,
                    design_outdoor_c = cooling_design_c,
                    indoor_setpoint_c = cooling_setpoint_c,
                    internal_gains_w = zone_internal_gains_w,
                    internal_gains_latent_w = zone_internal_gains_latent_w,
                    "autosized cooling capacity"
                );
            } else {
                error!(
                    equipment = %spec.name,
                    raw_capacity_w = raw_capacity,
                    factor,
                    design_outdoor_c = cooling_design_c,
                    "autosize cooling capacity: solve returned zero — \
                     check model configuration"
                );
            }
        }

        if needs_backup {
            // Legacy single-zone backup sizing uses the heating axis's share;
            // multi-zone backup retains the full zone design heating load.
            // When heating capacity was already computed above, the same raw
            // capacity applies. Otherwise recompute it.
            let axis_fraction =
                resolve_axis_load_fraction(&spec.parameters, "fraction_heating_load_served");
            let (raw_capacity, factor, backup_capacity) = if axis_fraction > 0.0 {
                let raw_capacity = if multi_zone {
                    heating_loads
                        .iter()
                        .find(|(zone, _)| *zone == zone_id)
                        .map(|(_, capacity)| capacity.abs())
                        .ok_or_else(|| {
                            hares_types::HaresError::Envelope(format!(
                                "heating autosizing failed: no design-day load for zone {}",
                                zone_id.0
                            ))
                        })?
                } else {
                    thermal
                        .autosize_design_day_heating(zone_id, heating_setpoint_c, heating_design_c)
                        .map_err(|err| {
                            hares_types::HaresError::Envelope(format!(
                                "heating autosizing failed: {err}"
                            ))
                        })?
                        .abs()
                };

                // Backup factor: prefer HPXML <BackupHeatingAutosizingFactor>;
                // fall back to the design load (BACKUP_CAPACITY_FACTOR
                // = 1.0).
                let factor = spec
                    .parameters
                    .get("autosize_backup_factor")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(BACKUP_CAPACITY_FACTOR);

                let sizing_load = if multi_zone {
                    raw_capacity
                } else {
                    raw_capacity * axis_fraction
                };
                let backup_capacity = if multi_zone && sizing_load == 0.0 {
                    POSITIVE_CAPACITY_FLOOR_W
                } else {
                    sizing_load * factor
                };
                (raw_capacity, factor, backup_capacity)
            } else {
                tracing::info!(
                    equipment = %spec.name,
                    "heating axis load fraction is zero; backup sized to the \
                     positive capacity floor and held in Standby at runtime"
                );
                (0.0, 1.0, POSITIVE_CAPACITY_FLOOR_W)
            };

            // Remove factor param consumed by autosizing.
            spec.parameters.remove("autosize_backup_factor");

            if backup_capacity > 0.0 {
                spec.parameters
                    .insert("backup_capacity_w".to_string(), json!(backup_capacity));
                spec.parameters.remove("autosize_backup");
                tracing::info!(
                    equipment = %spec.name,
                    backup_capacity_w = backup_capacity,
                    factor,
                    raw_capacity_w = raw_capacity,
                    design_outdoor_c = heating_design_c,
                    indoor_setpoint_c = heating_setpoint_c,
                    "autosized backup heating capacity"
                );
            } else {
                error!(
                    equipment = %spec.name,
                    raw_capacity_w = raw_capacity,
                    factor,
                    design_outdoor_c = heating_design_c,
                    "autosize backup capacity: solve returned zero — \
                     check model configuration"
                );
            }
        }

        // Rebuild typed config with updated capacities. The rebuild owns
        // two cases: a spec that carried a typed config (the autosized
        // placeholders are replaced), and a spec pending autosize (the
        // resolver left its typed config unset when the capacity was
        // absent; the config builds here from the autosized parameters).
        // A raw spec without autosize flags keeps the raw channel. A
        // rebuild that fails is an error: silently leaving the raw
        // spec in place would run autosized parameters through
        // placeholder-capacity equipment.
        if had_typed_config || had_autosize_flags {
            // Carry only the bag inputs the parameter-bag rebuild needs to
            // compute autosized capacity, ratings, and airflow. Caller
            // typed fields are merged onto the previous payload below
            // instead of being round-tripped through the bag and a
            // hand-maintained preserve list.
            if is_electric_resistance_heating(spec) {
                preserve_typed_config_field(spec, "eir");
            }
            // A rated CFM declaration is normalized again after autosizing;
            // retaining the old specific airflow would freeze the placeholder
            // capacity into the rebuilt config. A direct typed override wins.
            let has_rated_cfm = ["heating_airflow_cfm", "cooling_airflow_cfm"]
                .into_iter()
                .any(|key| spec.parameters.contains_key(key));
            let has_airflow_override = ["airflow_m3_s_per_w", "duct_airflow_m3_s_per_w"]
                .into_iter()
                .any(|key| spec.typed_overrides.contains_key(key));
            if !has_rated_cfm || has_airflow_override {
                preserve_typed_config_field(spec, "airflow_m3_s_per_w");
                preserve_typed_config_field(spec, "duct_airflow_m3_s_per_w");
            }
            preserve_typed_config_field(spec, "number_of_speeds");
            // A combustion furnace or boiler carries its fuel through the
            // capacity rebuild. Other typed configs also have fuel fields
            // with different rebuild semantics, so scope the carry to the
            // classes whose builders consume it.
            if matches!(spec.name.as_str(), "Gas Furnace" | "Gas Boiler") {
                preserve_typed_config_field(spec, "fuel_type");
            }
            let previous_config = spec.typed_config.clone();
            let mut rebuilt =
                rebuild_hvac_typed_config(&spec.name, &spec.parameters, &ctx.duct_params).map_err(
                    |e| hares_types::HaresError::Dwelling(format!("autosize rebuild: {e}")),
                )?;
            // Preserve the spec's canonical instance name: the rebuild is
            // keyed on the class name (`spec.name`), so without this a
            // multi-instance spec would lose its "#N" identity here.
            rebuilt.name = spec.effective_instance_name().to_string();
            spec.typed_config = Some(if let Some(previous) = previous_config.as_ref() {
                let mut resolved_keys: Vec<&str> = Vec::new();
                if needs_heating || needs_cooling {
                    resolved_keys.push("capacity_w");
                }
                if needs_heating {
                    resolved_keys.push("heating_capacity_w");
                }
                if needs_cooling {
                    resolved_keys.push("cooling_capacity_w");
                }
                if needs_backup {
                    resolved_keys.push("backup_capacity_w");
                }
                resolved_keys.extend_from_slice(&[
                    "fraction_load_served",
                    "fraction_heating_load_served",
                    "fraction_cooling_load_served",
                ]);
                if let Some(dx_fields) =
                    deferred_dx_resolved_fields(&spec.name, needs_heating, needs_cooling)
                {
                    resolved_keys.extend(dx_fields);
                }
                if spec.name == "Gas Furnace"
                    && spec
                        .parameters
                        .contains_key("heating_capacity_ratio_stage_0")
                    && !spec
                        .typed_overrides
                        .contains_key("stage_heating_capacities_w")
                {
                    resolved_keys.push("stage_heating_capacities_w");
                }
                // Ground- and water-source classes do not use the
                // programmatic DX resolver, but their HPXML ratio ladders
                // still scale from the autosized scalar capacity.
                let ratio_stage = match spec.name.as_str() {
                    "GSHP Heater" | "WSHP Heater" if needs_heating => Some((
                        "heating_capacity_ratio_stage_0",
                        "stage_heating_capacities_w",
                    )),
                    "GSHP Cooler" | "WSHP Cooler" if needs_cooling => Some((
                        "cooling_capacity_ratio_stage_0",
                        "stage_cooling_capacities_w",
                    )),
                    _ => None,
                };
                if let Some((ratio_key, stage_key)) = ratio_stage
                    && spec.parameters.contains_key(ratio_key)
                {
                    resolved_keys.push(stage_key);
                }
                if has_rated_cfm && !has_airflow_override {
                    resolved_keys.push("airflow_m3_s_per_w");
                }
                let mut duct_keys: Vec<&str> = Vec::new();
                if has_rated_cfm && !has_airflow_override {
                    duct_keys.push("duct_airflow_m3_s_per_w");
                }
                if ctx.duct_params.has_duct_zone_type() {
                    duct_keys.extend_from_slice(&[
                        "duct_zone_id",
                        "duct_supply_leakage_frac",
                        "duct_return_leakage_frac",
                        "duct_supply_ua_w_k",
                        "duct_return_ua_w_k",
                        "duct_supply_area_m2",
                        "duct_return_area_m2",
                        "duct_supply_r_m2_k_w",
                        "duct_return_r_m2_k_w",
                        "duct_house_volume_m3",
                        "duct_zone_type",
                        "duct_latitude_deg",
                        "duct_longitude_deg",
                    ]);
                }
                merge_rebuilt_typed_config(previous, &rebuilt, &resolved_keys, &duct_keys).map_err(
                    |e| hares_types::HaresError::Dwelling(format!("autosize rebuild: {e}")),
                )?
            } else {
                rebuilt
            });
        }
    }

    Ok(())
}

// ── Water heater autosizing ────────────────────────────────────────────

/// Autosize water heater tank volume and heating capacity for storage
/// water heater specs flagged with `autosize_water_heater = true`. Heat pump
/// water heaters use effective-COP compressor sizing rather than this FHR
/// capacity calculation.
///
/// ## Sizing methodology
///
/// 1. Required FHR [GPH] is derived from bedroom count; no single standard
///    tabulates these values — they are engineering convention values derived
///    from applying the DOE FHR test procedure (10 CFR Part 430 Subpart B
///    Appendix E §2.4) to typical residential hot-water usage patterns.
/// 2. Tank volume [gal] is sized by bedroom count (e.g. 40 gal for 1–2 BR,
///    50 gal for 3–4 BR, 60 gal for 5+ BR).
/// 3. Heating capacity [W] is computed as the power needed to recover the
///    FHR deficit at the design temperature rise:
///    `capacity_w = max(0, FHR_gph − usable_vol_gal) × W.E.F × ΔT_°C`
///    where `W.E.F = 8.33 × 1.8 / 3.412141633 ≈ 4.3943`.
/// 4. A zero-bedroom home (a studio) sizes from the 50 gal default tank; an
///    unavailable bedroom count, a negative or non-finite mains temperature
///    or a non-positive capacity fail the autosizing naming the input.
///
/// DOE 10 CFR Part 430 Subpart B Appendix E §2.4: FHR = V_draw + recovery;
/// V_draw ≈ usable_fraction × tank_volume.
///
/// # Arguments
///
/// * `specs` - Equipment specs (mutated in place; only storage WH specs
///   with `autosize_water_heater = true` are processed).
/// * `n_bedrooms` - Number of bedrooms for sizing (from HPXML or data patches).
///   `None` is an error: the count is required input.
/// * `mains_temp_c` - Mains cold-water supply temperature [°C] for temperature
///   rise computation; outside [0, 50) °C is an error. Exactly 0 °C is the
///   Burch-Christensen clamp floor (32 °F, the EnergyPlus rule), the
///   weather's own value; the previous conversion's rounding never produced
///   the exact floor, the faithful `(t - 32.0) * 5.0 / 9.0` does.
pub fn autosize_water_heater_capacities(
    specs: &mut [EquipmentSpec],
    n_bedrooms: Option<f64>,
    mains_temp_c: f64,
) -> hares_types::Result<()> {
    // The mains temperature is the weather's (EnergyPlus derives it from the
    // EPW; OS-HPXML reads EnergyPlus's "Site Mains Water Temperature", the
    // mains_temp_sensor of measure.rb:484). No static default exists to
    // substitute, so a value outside the model's own output range is an
    // input defect: sizing the temperature rise from a stand-in would size
    // every water heater the home has wrong. The range's floor is the
    // Burch-Christensen clamp (32 °F converts to exactly 0 °C), so 0 °C is
    // the weather's value, not a stand-in; negatives are below the clamp
    // and cannot come from the weather model.
    if !mains_temp_c.is_finite() || mains_temp_c < 0.0 || mains_temp_c >= 50.0 {
        return Err(hares_types::HaresError::Dwelling(format!(
            "water heater autosizing: the mains temperature {mains_temp_c} °C is \
             outside cold water's range [0, 50) °C; the value comes from the \
             weather and no temperature may be substituted for it"
        )));
    }

    for spec in specs.iter_mut() {
        let needs_autosize = spec
            .parameters
            .get("autosize_water_heater")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if !needs_autosize {
            continue;
        }

        // Resolve bedroom count. NumberofBedrooms is required input (the
        // HPXML schema requires it; OS-HPXML applies no default,
        // defaults.rb apply_water_heaters reads it directly, :3303), so an
        // unavailable count is an input defect: sizing the tank and the FHR
        // from a stand-in count would size the water heater wrong.
        let n_bedrooms = n_bedrooms.ok_or_else(|| {
            hares_types::HaresError::Dwelling(format!(
                "water heater autosizing for '{}': no bedroom count is available \
                 (no HPXML NumberofBedrooms and no data patch); the tank volume \
                 and the first-hour rating are sized by it and none may be \
                 substituted",
                spec.name
            ))
        })?;

        // A negative bedroom count is invalid input (a studio's zero is
        // valid and sizes from defaults; the unavailable case already warns
        // above).
        if n_bedrooms < 0.0 {
            return Err(hares_types::HaresError::Dwelling(format!(
                "water heater autosizing for '{}': n_bedrooms must be >= 0, got {n_bedrooms}",
                spec.name
            )));
        }

        // Size tank volume from bedrooms (or default).
        let tank_volume_gal = if n_bedrooms > 0.0 {
            tank_volume_from_bedrooms_gal(n_bedrooms)
        } else {
            DEFAULT_TANK_VOLUME_GAL
        };

        // A heat pump water heater sizes its compressor from the effective
        // rated COP, not from the electric-resistance first-hour rating; its
        // backup element capacity and declared tank volume are preserved.
        if spec.name == "Heat Pump Water Heater" {
            autosize_hpwh_compressor(spec, tank_volume_gal)?;
            continue;
        }

        // Determine setpoint: prefer spec parameter, fall back to default.
        let setpoint_c = spec
            .parameters
            .get("setpoint_c")
            .and_then(|v| v.as_f64())
            .unwrap_or(DEFAULT_WH_SETPOINT_C);

        // Temperature rise: setpoint − mains.
        let delta_t_c = (setpoint_c - mains_temp_c).max(1.0);

        // Size required FHR from bedrooms (or default).
        let fhr_gph = if n_bedrooms > 0.0 {
            required_fhr_gph(n_bedrooms)
        } else {
            // No bedroom data: assume 50 GPH (conservative for 3-4 BR home).
            50.0
        };

        // Compute required heating capacity from FHR.
        let usable_volume_gal = USABLE_TANK_FRACTION * tank_volume_gal;
        let capacity_w = if fhr_gph > usable_volume_gal {
            (fhr_gph - usable_volume_gal) * WATER_ENERGY_FACTOR * delta_t_c
        } else {
            // Tank volume alone meets peak hour demand; size minimally.
            // Provide enough power to heat the full tank from cold in ~4 hours.
            DEFAULT_ELEMENT_CAPACITY_W
        };

        // Apply sizing factor (HPXML override or default 1.0).
        let factor = spec
            .parameters
            .get("autosize_water_heater_factor")
            .and_then(|v| v.as_f64())
            .unwrap_or(WATER_HEATER_SIZING_FACTOR);

        let mut sized_capacity_w = capacity_w * factor;

        // Apply capacity limits if present.
        if let Some(min_w) = spec
            .parameters
            .get("autosize_water_heater_min_w")
            .and_then(|v| v.as_f64())
        {
            sized_capacity_w = sized_capacity_w.max(min_w);
        }
        if let Some(max_w) = spec
            .parameters
            .get("autosize_water_heater_max_w")
            .and_then(|v| v.as_f64())
        {
            sized_capacity_w = sized_capacity_w.min(max_w);
        }

        // Remove consumed params.
        spec.parameters.remove("autosize_water_heater_factor");
        spec.parameters.remove("autosize_water_heater_min_w");
        spec.parameters.remove("autosize_water_heater_max_w");

        // Convert tank volume to SI for the config.
        let tank_volume_m3 = hares_physics::units::volume_gal_to_m3(tank_volume_gal);

        if sized_capacity_w > 0.0 {
            // Update the spec parameters with computed values.
            spec.parameters
                .insert("heating_capacity_w".to_string(), json!(sized_capacity_w));

            // Only set tank volume if HPXML didn't provide one.
            if !spec.parameters.contains_key("tank_volume_m3") {
                spec.parameters
                    .insert("tank_volume_m3".to_string(), json!(tank_volume_m3));
            }

            spec.parameters.remove("autosize_water_heater");

            // Emit observability metrics behind observe feature gate.
            #[cfg(feature = "observe")]
            {
                tracing::info!(
                    equipment = %spec.name,
                    sizing.water_heater.fhr_gph = fhr_gph,
                    sizing.water_heater.tank_volume_gal = tank_volume_gal,
                    sizing.water_heater.capacity_w = sized_capacity_w,
                    sizing.water_heater.mains_temp_c = mains_temp_c,
                    sizing.water_heater.num_bedrooms = n_bedrooms,
                    "autosized water heater capacity and tank volume"
                );
            }
            #[cfg(not(feature = "observe"))]
            {
                tracing::info!(
                    equipment = %spec.name,
                    fhr_gph,
                    tank_volume_gal,
                    capacity_w = sized_capacity_w,
                    mains_temp_c,
                    n_bedrooms,
                    factor,
                    "autosized water heater capacity and tank volume"
                );
            }

            // Invariant: computed values must be positive and finite. The
            // autosized values are construction inputs to the water-heater
            // model; a non-finite or non-positive value is a typed error.
            if !fhr_gph.is_finite() || fhr_gph <= 0.0 {
                return Err(hares_types::HaresError::Dwelling(format!(
                    "water heater autosizing invariant: FHR must be positive and finite, \
                     got {fhr_gph} for {}",
                    spec.name
                )));
            }
            if !tank_volume_gal.is_finite() || tank_volume_gal <= 0.0 {
                return Err(hares_types::HaresError::Dwelling(format!(
                    "water heater autosizing invariant: tank volume must be positive \
                     and finite, got {tank_volume_gal} for {}",
                    spec.name
                )));
            }
            if !sized_capacity_w.is_finite() || sized_capacity_w <= 0.0 {
                return Err(hares_types::HaresError::Dwelling(format!(
                    "water heater autosizing invariant: capacity must be positive and \
                     finite, got {sized_capacity_w} for {}",
                    spec.name
                )));
            }
        } else {
            // A non-positive computed capacity is an input defect: the
            // capacity is the sizing factor's product (the FHR's, the tank
            // volume's and the rise's are positive by construction), so a
            // non-positive factor drove it. No standard substitutes a
            // stand-in capacity for one the input sized to nothing.
            return Err(hares_types::HaresError::Dwelling(format!(
                "water heater autosizing for '{}': the computed capacity \
                 {sized_capacity_w} W is not positive (FHR {fhr_gph} GPH, tank \
                 {tank_volume_gal} gal, rise {delta_t_c:.2} °C, sizing factor \
                 {factor}); a non-positive sizing factor sizes nothing and no \
                 capacity may be substituted for it",
                spec.name
            )));
        }

        // Rebuild typed config from the (now updated) parameters so
        // downstream consumers see the autosized capacity and volume. A
        // caller-supplied typed config may carry instance settings on its
        // payload; retain them, with spec-level overrides ahead of stale bag
        // entries.
        rebuild_autosized_wh_typed_config(spec)?;
    }
    Ok(())
}

/// Rebuild a water-heater spec's typed config from its (updated) parameter
/// bag after autosizing, retaining the caller-supplied typed instance settings
/// the bag does not carry.
///
/// A rebuild that fails is an error naming the water heater: silently leaving
/// the raw spec in place would run autosized parameters through
/// placeholder-capacity equipment.
fn rebuild_autosized_wh_typed_config(spec: &mut EquipmentSpec) -> hares_types::Result<()> {
    preserve_typed_config_field(spec, "branch_circuit");
    preserve_typed_config_field(spec, "fixture_delivery_temp_c");
    preserve_typed_config_field(spec, "cop_curve_is_normalized");
    preserve_typed_config_field(spec, "low_power_hpwh");
    preserve_typed_config_field(spec, "tank_nodes");
    preserve_typed_config_field(spec, "capacity_biquadratic_coeffs");
    preserve_typed_config_field(spec, "cop_biquadratic_coeffs");
    preserve_typed_config_field(spec, "backup_element_power_w");
    preserve_typed_config_field(spec, "hp_only_mode");
    let mut rebuilt = rebuild_wh_typed_config(&spec.name, &spec.parameters)
        .map_err(|e| hares_types::HaresError::Dwelling(format!("autosize rebuild: {e}")))?;
    let previous = spec.typed_config.take();
    // Preserve the spec's canonical instance name: the rebuild is keyed on
    // the class name (`spec.name`), so without this a multi-instance spec
    // would lose its "#N" identity here.
    rebuilt.name = spec.effective_instance_name().to_string();
    // Replace only the payload: every sidecar (ZIP, bus, controller metadata,
    // sequence ranks, reconciliation records, dwelling context) stays owned by
    // the existing config across the rebuild.
    spec.typed_config = Some(if let Some(mut existing) = previous {
        existing.name.clone_from(&rebuilt.name);
        existing.ochre_class.clone_from(&rebuilt.ochre_class);
        existing.payload = rebuilt.payload;
        existing
    } else {
        rebuilt
    });
    Ok(())
}

/// Size a heat pump water heater's compressor capacity, preserving its backup
/// element capacity and declared tank volume.
///
/// The compressor's thermal output is `500 W * cop_eff * factor`, where
/// `cop_eff = cop * performance_adjustment` is the effective rated COP (OCHRE's
/// `hp_capacity_nominal = hp_power_nominal * cop_nominal`,
/// `vendors/OCHRE/ochre/Equipment/WaterHeater.py:455-457`, matching
/// OpenStudio-HPXML v1.12's compressor sizing) and `factor` is the HPXML
/// autosizing factor (default 1.0). An explicit compressor capacity is the
/// caller's and is preserved; only a missing tank volume is then sized. The
/// backup element capacity is never touched: `None` stays `None` so the
/// model's 4500 W default applies, and an explicit value including 0.0 is
/// preserved.
fn autosize_hpwh_compressor(
    spec: &mut EquipmentSpec,
    tank_volume_gal: f64,
) -> hares_types::Result<()> {
    // Blueprint entry lands spec-level declarations on the typed payload.
    // Carry every compressor-sizing input back into the parameter bag before
    // deciding what is absent, with the explicit override ahead of stale bag
    // entries, so the calculation and rebuild read the same configuration.
    preserve_typed_config_field(spec, "tank_volume_m3");
    preserve_typed_config_field(spec, "compressor_power_w");
    preserve_typed_config_field(spec, "cop");
    preserve_typed_config_field(spec, "performance_adjustment");
    // The raw legacy alias declares the compressor too. Normalize it before
    // deciding whether capacity is absent, with the same fallback as the
    // rebuild. Only a spec-level null suppresses the alias by unsetting the
    // typed field; a raw null follows the rebuild's ordinary alias fallback.
    if spec
        .parameters
        .get("compressor_power_w")
        .and_then(|value| value.as_f64())
        .is_none()
        && !spec.typed_overrides.contains_key("compressor_power_w")
        && let Some(capacity) = spec.parameters.get("heating_capacity_w").cloned()
    {
        spec.parameters
            .insert("compressor_power_w".to_string(), capacity);
    }

    // The tank volume is sized from the bedroom count only when the input
    // declares none; a declared volume is preserved.
    if !tank_volume_gal.is_finite() || tank_volume_gal <= 0.0 {
        return Err(hares_types::HaresError::Dwelling(format!(
            "water heater autosizing invariant: tank volume must be positive \
             and finite, got {tank_volume_gal} for {}",
            spec.name
        )));
    }
    let tank_volume_m3 = hares_physics::units::volume_gal_to_m3(tank_volume_gal);
    if spec
        .parameters
        .get("tank_volume_m3")
        .and_then(|value| value.as_f64())
        .is_none()
    {
        spec.parameters
            .insert("tank_volume_m3".to_string(), json!(tank_volume_m3));
    }

    // The sizing factor and limits belong to this autosizing pass and are
    // consumed whichever branch sizes the compressor.
    let factor = spec
        .parameters
        .get("autosize_water_heater_factor")
        .and_then(|v| v.as_f64())
        .unwrap_or(WATER_HEATER_SIZING_FACTOR);
    spec.parameters.remove("autosize_water_heater_factor");
    let min_w = spec
        .parameters
        .remove("autosize_water_heater_min_w")
        .and_then(|v| v.as_f64());
    let max_w = spec
        .parameters
        .remove("autosize_water_heater_max_w")
        .and_then(|v| v.as_f64());

    match spec
        .parameters
        .get("compressor_power_w")
        .and_then(|v| v.as_f64())
    {
        Some(explicit) => {
            tracing::info!(
                equipment = %spec.name,
                compressor_power_w = explicit,
                "preserved explicit heat pump water heater compressor capacity"
            );
        }
        None => {
            let cop = spec
                .parameters
                .get("cop")
                .and_then(|v| v.as_f64())
                .unwrap_or(DEFAULT_HPWH_RATED_COP);
            let performance_adjustment = spec
                .parameters
                .get("performance_adjustment")
                .and_then(|v| v.as_f64())
                .unwrap_or(1.0);
            let cop_eff = cop * performance_adjustment;
            let mut sized_compressor_w = HPWH_COMPRESSOR_ELECTRICAL_INPUT_W * cop_eff * factor;
            if let Some(min_w) = min_w {
                sized_compressor_w = sized_compressor_w.max(min_w);
            }
            if let Some(max_w) = max_w {
                sized_compressor_w = sized_compressor_w.min(max_w);
            }
            if !sized_compressor_w.is_finite() || sized_compressor_w <= 0.0 {
                return Err(hares_types::HaresError::Dwelling(format!(
                    "water heater autosizing for '{}': the sized compressor \
                     capacity {sized_compressor_w} W is not positive and finite \
                     (COP {cop}, performance adjustment {performance_adjustment}, \
                     sizing factor {factor}); no capacity may be substituted \
                     for it",
                    spec.name
                )));
            }
            spec.parameters
                .insert("compressor_power_w".to_string(), json!(sized_compressor_w));

            #[cfg(feature = "observe")]
            {
                tracing::info!(
                    equipment = %spec.name,
                    sizing.water_heater.hpwh_compressor_w = sized_compressor_w,
                    sizing.water_heater.cop = cop,
                    sizing.water_heater.performance_adjustment = performance_adjustment,
                    sizing.water_heater.sizing_factor = factor,
                    "autosized heat pump water heater compressor capacity"
                );
            }
            #[cfg(not(feature = "observe"))]
            {
                tracing::info!(
                    equipment = %spec.name,
                    compressor_power_w = sized_compressor_w,
                    cop,
                    performance_adjustment,
                    factor,
                    "autosized heat pump water heater compressor capacity"
                );
            }
        }
    }

    spec.parameters.remove("autosize_water_heater");
    rebuild_autosized_wh_typed_config(spec)
}

/// Required First-Hour Rating [GPH] from bedroom count.
///
/// Peak hour hot water demand for a typical single-family dwelling. No
/// single published standard tabulates these per-bedroom FHR sizing values
/// in a single table. They are engineering convention values derived from
/// applying the DOE First-Hour Rating test procedure (10 CFR Part 430
/// Subpart B Appendix E) to typical residential hot-water usage patterns.
/// These bedroom-to-FHR sizing guidelines appear across residential energy
/// codes, manufacturer sizing guides, and DOE water heater replacement
/// sizing practice.
///
/// | Bedrooms | FHR [GPH] |
/// |----------|-----------|
/// | 1        | 36        |
/// | 2        | 42        |
/// | 3        | 48        |
/// | 4        | 54        |
/// | 5+       | 62        |
fn required_fhr_gph(n_bedrooms: f64) -> f64 {
    let n = n_bedrooms.round() as u32;
    match n {
        0 => 50.0, // conservative default
        1 => 36.0,
        2 => 42.0,
        3 => 48.0,
        4 => 54.0,
        _ => 62.0,
    }
}

/// Tank volume [gal] from bedroom count.
///
/// Water heater tank sizing by bedroom count is a residential energy code
/// prescriptive convention (see ASHRAE 90.2-2018 §7 water heating equipment
/// sizing). No single authoritative standard document tabulates these exact
/// per-bedroom volume values; they are standard industry sizing conventions
/// derived from common residential code practice and DOE water heater
/// replacement sizing guidelines.
///
/// | Bedrooms | Tank Volume [gal] |
/// |----------|-------------------|
/// | 1–2      | 40                |
/// | 3–4      | 50                |
/// | 5+       | 60                |
fn tank_volume_from_bedrooms_gal(n_bedrooms: f64) -> f64 {
    let n = n_bedrooms.round() as u32;
    match n {
        0 => DEFAULT_TANK_VOLUME_GAL,
        1 | 2 => 40.0,
        3 | 4 => 50.0,
        _ => 60.0,
    }
}

/// Resolve outdoor design dry-bulb temperatures [°C].
///
/// Prefers EPW design conditions parsed from the ASHRAE `Heating`/`Cooling`
/// sections of the EPW header (TMY3 files), falling back to the `Extremes`
/// section for non-TMY3 EPW formats. Falls back to the nearest ASHRAE 152
/// climate station when EPW design conditions are unavailable (e.g., PSM3,
/// TMY3 standalone, ResStock CSV).
fn resolve_design_temperatures(
    design_conditions: Option<DesignConditions>,
    weather_lat: f64,
    weather_lon: f64,
    site_lat: Option<f64>,
    site_lon: Option<f64>,
) -> (f64, f64) {
    // Try EPW design conditions first.
    if let Some(dc) = design_conditions
        && dc.heating_design_db_c.is_finite()
        && dc.cooling_design_db_c.is_finite()
    {
        return (dc.heating_design_db_c, dc.cooling_design_db_c);
    }

    // Fall back to ASHRAE 152 climate station lookup.
    let lat = site_lat.unwrap_or(weather_lat);
    let lon = site_lon.unwrap_or(weather_lon);
    let (htg_f, clg_f) = design_temperatures_f(lat, lon).unwrap_or_else(|| {
        warn!(
            lat,
            lon,
            "no ASHRAE 152 station found — using conservative defaults: \
             heating -10 °C, cooling 35 °C"
        );
        (temperature_c_to_f(-10.0), temperature_c_to_f(35.0))
    });

    // ASHRAE 152 returns °F; convert to °C.
    let htg_c = temperature_f_to_c(htg_f);
    let clg_c = temperature_f_to_c(clg_f);
    (htg_c, clg_c)
}

/// Extract the heating setpoint from an equipment spec, falling back to
/// building setpoints and ASHRAE 90.1 defaults.
fn resolve_heating_setpoint_c(spec: &EquipmentSpec, building: &Building) -> f64 {
    // Try the equipment's explicit heating setpoint.
    if let Some(sp) = spec
        .parameters
        .get("heating_setpoint_c")
        .and_then(|v| v.as_f64())
    {
        return sp;
    }

    // Try the building's heating setpoint profile (use midnight value).
    if let Some(ref profile) = building.heating_weekday_setpoints_c
        && !profile.is_empty()
    {
        return profile[0];
    }

    // ASHRAE 90.1 default.
    DEFAULT_HEATING_SETPOINT_C
}

/// Extract the cooling setpoint from an equipment spec, falling back to
/// building setpoints and ASHRAE 90.1 defaults.
fn resolve_cooling_setpoint_c(spec: &EquipmentSpec, building: &Building) -> f64 {
    // Try the equipment's explicit cooling setpoint.
    if let Some(sp) = spec
        .parameters
        .get("cooling_setpoint_c")
        .and_then(|v| v.as_f64())
    {
        return sp;
    }

    // Try the building's cooling setpoint profile (use midnight value).
    if let Some(ref profile) = building.cooling_weekday_setpoints_c
        && !profile.is_empty()
    {
        return profile[0];
    }

    // ASHRAE 90.1 default.
    DEFAULT_COOLING_SETPOINT_C
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hares_envelope::thermal_solver::SiteLocation;
    use hares_envelope::{OutputMapping, StateSpaceModel, StateSpaceWiring, ThermalSolverConfig};
    use hares_physics::solar::OverhangGeometry;
    use hares_types::{EnvironmentState, FuelType, GridState, WeatherState, ZoneId, ZoneState};
    use nalgebra::DMatrix;
    use serde_json::{Map, Value};
    use std::collections::HashMap;

    /// Autosize without dwelling-level overrides: the test specs carry
    /// their fractions and limits in the parameter bag directly.
    fn autosize_equipment_capacities(
        specs: &mut [EquipmentSpec],
        thermal: &ThermalSolver,
        ctx: &AutosizeContext,
        building: &Building,
    ) -> hares_types::Result<()> {
        super::autosize_equipment_capacities(
            specs,
            thermal,
            ctx,
            building,
            &Value::Object(Map::new()),
        )
    }

    /// Denver site with zero elevation; the common solar autosize test input.
    fn denver_site() -> SiteLocation {
        SiteLocation {
            latitude_deg: 39.74,
            longitude_deg: -104.87,
            elevation_m: 0.0,
        }
    }

    const ZONE: ZoneId = ZoneId(1);
    const UA: f64 = 20.0; // W/K
    const C: f64 = 200_000.0; // J/K
    const DT_S: f64 = 60.0; // s

    fn one_zone_env(zone_temp_c: f64, outdoor_temp_c: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZONE,
                temperature_c: zone_temp_c,
                humidity_ratio: 0.008,
                volume_m3: 250.0,
            }],
            weather: WeatherState {
                outdoor_temp_c,
                outdoor_humidity_ratio: 0.004,
                outdoor_wet_bulb_c: outdoor_temp_c - 5.0,
                outdoor_enthalpy_j_kg: 22_800.0,
                wind_speed_m_s: 0.0,
                wind_dir_deg: 0.0,
                ground_temp_c: outdoor_temp_c,
                sky_temp_c: outdoor_temp_c - 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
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
            equipment_telemetry: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 20, 12, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: chrono::Duration::seconds(DT_S as i64),
            price_signal: Default::default(),
            electrical: Default::default(),
            equipment_core: Default::default(),
        }
    }

    fn build_1r1c_solver(env: &EnvironmentState, indoor_temp_c: f64) -> ThermalSolver {
        let a_c = DMatrix::from_row_slice(1, 1, &[-UA / C]);
        let b_c = DMatrix::from_row_slice(1, 2, &[UA / C, 1.0 / C]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
            .expect("1R1C state-space model must be stable");
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig::new(ZONE);
        ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
            .expect("1R1C ThermalSolver construction must succeed")
    }

    fn minimal_building() -> Building {
        Building {
            site: hares_input::hpxml::Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: Some(39.74),
                longitude_deg: Some(-104.87),
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![],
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
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            details_xml: hares_input::hpxml::building::XmlNode {
                name: "root".into(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            unavailable_periods: Vec::new(),
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    #[test]
    fn default_setpoints_match_ashrae_90_1() {
        assert!((DEFAULT_HEATING_SETPOINT_C - 21.1).abs() < f64::EPSILON);
        assert!((DEFAULT_COOLING_SETPOINT_C - 23.9).abs() < f64::EPSILON);
    }

    #[test]
    fn oversize_factors_match_manual_s() {
        assert!((HEATING_OVERSIZE_FACTOR - 1.4).abs() < f64::EPSILON);
        assert!((COOLING_OVERSIZE_FACTOR - 1.15).abs() < f64::EPSILON);
        assert!((HEATING_OVERSIZE_FACTOR_HEAT_PUMP - 1.25).abs() < f64::EPSILON);
    }

    #[test]
    fn resolve_design_temps_uses_epw_when_available() {
        let dc = DesignConditions {
            heating_design_db_c: -15.0,
            cooling_design_db_c: 38.0,
        };
        let (htg, clg) = resolve_design_temperatures(Some(dc), 0.0, 0.0, None, None);
        assert!((htg - (-15.0)).abs() < f64::EPSILON, "got {htg}");
        assert!((clg - 38.0).abs() < f64::EPSILON, "got {clg}");
    }

    #[test]
    fn resolve_design_temps_falls_back_to_ashrae_152() {
        let (htg, clg) =
            resolve_design_temperatures(None, 39.74, -104.87, Some(39.74), Some(-104.87));
        assert!(
            htg < -5.0,
            "Denver heating design {htg}°C should be below -5°C"
        );
        assert!(
            clg > 30.0,
            "Denver cooling design {clg}°C should be above 30°C"
        );
    }

    #[test]
    fn autosize_uses_manual_s_default_when_factor_absent() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        // The typed config builds after autosizing, so the spec states
        // every field a furnace's config needs.
        params.insert("efficiency_afue".to_string(), json!(0.80));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let expected = raw_capacity * HEATING_OVERSIZE_FACTOR;
        assert!(
            (capacity_w - expected).abs() < 1e-6,
            "with no factor override, capacity {capacity_w} should equal raw {raw_capacity} × Manual S factor {HEATING_OVERSIZE_FACTOR} = {expected}"
        );
    }

    #[test]
    fn autosize_heat_pump_heating_uses_1_25_factor() {
        // ACCA Manual S-2017 §4-5: heat pump heating mode oversizing is
        // limited to 1.25× because oversized heat pumps cycle excessively
        // during mild weather. Verify that the default factor for heat
        // pumps is 1.25, not the general 1.4.
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "ASHP Heater".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let expected_heat_pump = raw_capacity * HEATING_OVERSIZE_FACTOR_HEAT_PUMP;
        let would_be_furnace = raw_capacity * HEATING_OVERSIZE_FACTOR;

        assert!(
            (capacity_w - expected_heat_pump).abs() < 1e-6,
            "heat pump heating capacity {capacity_w} should equal raw {raw_capacity} \
             × Manual S §4-5 factor {HEATING_OVERSIZE_FACTOR_HEAT_PUMP} = {expected_heat_pump}"
        );
        assert!(
            (capacity_w - would_be_furnace).abs() > 1e-6,
            "heat pump capacity {capacity_w} must NOT equal furnace factor 1.4x result {would_be_furnace}"
        );
    }

    #[test]
    fn autosize_furnace_heating_retains_1_4_factor() {
        // Regression guard: gas furnaces and other non-heat-pump heating
        // equipment retain the existing 1.4× Manual S default.
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        // The typed config builds after autosizing, so the spec states
        // every field a furnace's config needs.
        params.insert("efficiency_afue".to_string(), json!(0.80));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let expected = raw_capacity * HEATING_OVERSIZE_FACTOR;

        assert!(
            (capacity_w - expected).abs() < 1e-6,
            "gas furnace heating capacity {capacity_w} should equal raw {raw_capacity} \
             × Manual S factor {HEATING_OVERSIZE_FACTOR} = {expected}"
        );
    }

    #[test]
    fn heat_pump_override_respects_user_factor() {
        // When HPXML provides <HeatingAutosizingFactor> = 1.5 on a heat pump,
        // the override is respected (takes precedence over the Manual S cap).
        // The system warns but does not clamp user-supplied overrides.
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("autosize_heating_factor".to_string(), json!(1.5));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "ASHP Heater".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let with_override = raw_capacity * 1.5;
        let with_cap = raw_capacity * HEATING_OVERSIZE_FACTOR_HEAT_PUMP;

        assert!(
            (capacity_w - with_override).abs() < 1e-6,
            "with factor 1.5 override on heat pump, capacity {capacity_w} should equal \
             raw {raw_capacity} × 1.5 = {with_override} (override takes precedence)"
        );
        assert!(
            (capacity_w - with_cap).abs() > 1e-6,
            "with factor 1.5 override on heat pump, capacity {capacity_w} must NOT \
             equal the default cap 1.25x result {with_cap}"
        );
    }

    #[test]
    fn autosize_applies_hpxml_heating_factor_override() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("autosize_heating_factor".to_string(), json!(1.2));
        // The typed config builds after autosizing, so the spec states
        // every field a furnace's config needs.
        params.insert("efficiency_afue".to_string(), json!(0.80));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let with_override = raw_capacity * 1.2;
        let with_default = raw_capacity * HEATING_OVERSIZE_FACTOR;
        assert!(
            (capacity_w - with_override).abs() < with_override * 0.01,
            "with factor 1.2 override, capacity {capacity_w} should equal raw {raw_capacity} × 1.2 = {with_override}, not {with_default}"
        );
        assert!(
            (capacity_w - with_default).abs() > with_default * 0.01,
            "with factor 1.2 override, capacity {capacity_w} must differ from Manual S default result {with_default}"
        );
    }

    #[test]
    fn autosize_applies_hpxml_cooling_factor_override() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        params.insert("autosize_cooling_factor".to_string(), json!(1.0));
        // The typed config builds after autosizing, so the spec states
        // every field a furnace's config needs; the heating capacity is
        // stated (only the cooling is autosized here).
        params.insert("efficiency_afue".to_string(), json!(0.80));
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("cooling_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("cooling_capacity_w must be set after autosizing");

        // minimal_building() has no floor area → occupancy-only gains: 2 × 75 = 150 W.
        let (internal_gains_w, _internal_gains_latent_w) =
            compute_default_internal_gains(&ctx, &building).unwrap();
        let raw_capacity = thermal
            .autosize_design_day_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                SiteLocation::default(),
                internal_gains_w,
            )
            .unwrap()
            .abs();
        // internal_gains_w = 132.0 (occupancy-only, no floor area in
        // minimal_building).  This matches what autosize_equipment_capacities
        // computes via compute_default_internal_gains.
        let with_override = raw_capacity * 1.0;
        let with_default = raw_capacity * COOLING_OVERSIZE_FACTOR;
        assert!(
            (capacity_w - with_override).abs() < with_override * 0.01,
            "with factor 1.0 override, capacity {capacity_w} should equal raw {raw_capacity} × 1.0 = {with_override}, not {with_default}"
        );
        assert!(
            (capacity_w - with_default).abs() > with_default * 0.01,
            "with factor 1.0 override, capacity {capacity_w} must differ from Manual S default result {with_default}"
        );
    }

    /// A custom-curve DX spec resolved up front and its autosized twin must
    /// agree bit for bit on every capacity-independent field: the curves and
    /// their bounds, the stage ratios, EIRs, SHRs, the control mode and the
    /// cycling coefficient. Only the absolute capacities may differ, because
    /// autosizing is what fills them.
    #[test]
    fn autosize_rebuild_preserves_custom_curves_and_stage_data_bitwise() {
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");

        // The shared, capacity-independent declarations: a two-speed custom
        // curve set with declared temperature bounds and a SEER rating.
        let custom_curves = json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }],
            "bounds": {
                "x1_min_c": 10.0, "x1_max_c": 30.0,
                "x2_min_c": 20.0, "x2_max_c": 50.0
            }
        });
        let shared = |params: &mut Map<String, Value>| {
            params.insert("efficiency_seer".to_string(), json!(16.0));
            params.insert("number_of_speeds".to_string(), json!(2));
            params.insert("speed_control_mode".to_string(), json!("two_speed"));
            params.insert("plf_cd".to_string(), json!(0.2));
            params.insert("curves".to_string(), custom_curves.clone());
            params.insert("biquadratic_x1_min".to_string(), json!(11.0));
            params.insert("biquadratic_x1_max".to_string(), json!(29.0));
        };
        let spec = |params: Map<String, Value>| EquipmentSpec {
            distribution_system_idref: None,
            name: "Air Conditioner".to_string(),
            instance_name: Some("Air Conditioner #2".to_string()),
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };

        // The declared twin: an up-front resolve with a stated capacity.
        let mut declared_params = Map::new();
        declared_params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        shared(&mut declared_params);
        let mut declared_spec = spec(declared_params);
        hares_input::resolve_dx_spec_with_defaults(&mut declared_spec, &defaults, &mut Vec::new())
            .expect("the declared twin resolves");
        let declared_cfg: hares_equipment::CentralAirConditionerConfig = declared_spec
            .typed_config
            .as_ref()
            .expect("the declared twin carries a typed config")
            .typed()
            .expect("the typed config deserializes");

        // The autosized twin: the same declarations with the capacity
        // deferred.
        let mut auto_params = Map::new();
        auto_params.insert("autosize_cooling".to_string(), json!(true));
        shared(&mut auto_params);
        let mut auto_spec = spec(auto_params);
        hares_input::resolve_dx_spec_with_defaults(&mut auto_spec, &defaults, &mut Vec::new())
            .expect("the autosized twin resolves its rating-independent fields");
        assert!(
            auto_spec.typed_config.is_none(),
            "an autosized spec leaves its typed config for the post-autosize rebuild"
        );

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let mut specs = vec![auto_spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the autosized twin sizes");
        let auto_spec = &specs[0];
        assert!(
            auto_spec.parameters.get("autosize_cooling").is_none(),
            "autosizing consumes the deferral flag"
        );
        let auto_cfg: hares_equipment::CentralAirConditionerConfig = auto_spec
            .typed_config
            .as_ref()
            .expect("the autosize rebuild produces a typed config")
            .typed()
            .expect("the typed config deserializes");
        assert_eq!(
            auto_spec
                .typed_config
                .as_ref()
                .expect("the autosize rebuild produces a typed config")
                .name,
            "Air Conditioner #2",
            "the autosize rebuild must preserve the spec's instance name"
        );

        // The stage ratios live in the parameter bag, not the typed config:
        // compare them bit for bit, then the typed fields with the absolute
        // capacities removed.
        for stage in 0..2 {
            let key = format!("cooling_capacity_ratio_stage_{stage}");
            let declared = declared_spec
                .parameters
                .get(&key)
                .and_then(Value::as_f64)
                .unwrap_or_else(|| panic!("the declared twin carries {key}"));
            let autosized = auto_spec
                .parameters
                .get(&key)
                .and_then(Value::as_f64)
                .unwrap_or_else(|| panic!("the autosized twin carries {key}"));
            assert_eq!(
                declared.to_bits(),
                autosized.to_bits(),
                "stage {stage} capacity ratio must be bit-identical"
            );
        }
        assert_eq!(declared_cfg.plf_cd, Some(0.2));
        assert_eq!(auto_cfg.plf_cd, Some(0.2));
        let comparable = |cfg: &hares_equipment::CentralAirConditionerConfig| {
            let mut value = serde_json::to_value(cfg).expect("the config serializes");
            let object = value
                .as_object_mut()
                .expect("the config serializes to an object");
            object.remove("capacity_w");
            object.remove("stage_capacities_w");
            value
        };
        assert_eq!(
            serde_json::to_string(&comparable(&declared_cfg)).expect("serializes"),
            serde_json::to_string(&comparable(&auto_cfg)).expect("serializes"),
            "every capacity-independent typed field (curves, bounds, stage EIRs, \
             SHRs, speed control mode, plf_cd) must be bit-identical across the \
             autosize rebuild"
        );
    }

    fn typed_autosize_spec(name: &str, autosize_key: &str, data: Value) -> EquipmentSpec {
        let mut params = Map::new();
        params.insert(autosize_key.to_string(), json!(true));
        if name == "Gas Furnace" {
            params.insert("efficiency_afue".to_string(), json!(0.8));
        } else if name != "Air Conditioner" {
            params.insert("heating_efficiency".to_string(), json!(1.0));
        }
        EquipmentSpec {
            distribution_system_idref: None,
            name: name.to_string(),
            instance_name: Some(name.to_string()),
            fuel_type: if name == "Gas Furnace" {
                FuelType::Gas
            } else {
                FuelType::Electric
            },
            parameters: params,
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                name.to_string(),
                name.to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: name.to_string(),
                    version: 1,
                    data,
                },
            )),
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

    /// A secondary-PF override carried only by a typed, autosized spec reaches
    /// the post-autosize config on both the DX and resistance-heating paths.
    #[test]
    fn autosize_rebuild_preserves_typed_secondary_pf() {
        let spec = typed_autosize_spec;
        let mut specs = vec![
            spec(
                "Air Conditioner",
                "autosize_cooling",
                json!({
                    "capacity_w": 24_000.0,
                    "eir": 0.22,
                    "zone_id": 1,
                    "secondary_pf": {"fan": 0.5}
                }),
            ),
            spec(
                "Electric Furnace",
                "autosize_heating",
                json!({
                    "capacity_w": 10_000.0,
                    "eir": 1.0,
                    "zone_id": 1,
                    "setpoint": {},
                    "secondary_pf": {"fan": 0.5}
                }),
            ),
            spec(
                "Electric Boiler",
                "autosize_heating",
                json!({
                    "capacity_w": 10_000.0,
                    "eir": 1.0,
                    "zone_id": 1,
                    "loop_id": 1,
                    "setpoint": {},
                    "secondary_pf": {"pump": 0.5}
                }),
            ),
        ];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the typed autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        for spec in specs {
            let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            else {
                panic!("the autosized config stays typed")
            };
            let expected = if spec.name == "Electric Boiler" {
                json!({"pump": 0.5})
            } else {
                json!({"fan": 0.5})
            };
            assert_eq!(
                data.get("secondary_pf"),
                Some(&expected),
                "{} retains its typed secondary-PF override",
                spec.name
            );
        }
    }

    #[test]
    fn autosize_rebuild_preserves_blower_and_crankcase_configuration() {
        let spec = typed_autosize_spec;
        let mut specs = vec![
            spec(
                "ASHP Heater",
                "autosize_heating",
                json!({
                    "heating_capacity_w": 10_000.0,
                    "heating_eir": 0.33,
                    "backup_capacity_w": 5_000.0,
                    "zone_id": 1,
                    "speed_control_mode": "VariableSpeedIdeal",
                    "is_mini_split": true,
                    "compressor_pair_id": "pair-1",
                    "design_airflow_m3_s": 2.0,
                    "airflow_m3_s_per_w": 0.00004,
                    "crankcase_heater_w": 75.0,
                    "crankcase_heater_threshold_c": 4.5,
                    "crankcase_capacity_curve_coeffs": [1.0, 0.1, -0.01],
                    "charge_defect_ratio": -0.1,
                    "fan_power_w": 200.0
                }),
            ),
            spec(
                "Air Conditioner",
                "autosize_cooling",
                json!({
                    "capacity_w": 24_000.0,
                    "eir": 0.22,
                    "zone_id": 1,
                    "design_airflow_m3_s": 2.0,
                    "airflow_m3_s_per_w": 0.00005,
                    "crankcase_heater_w": 75.0,
                    "crankcase_heater_threshold_c": 4.5,
                    "crankcase_capacity_curve_coeffs": [1.0, 0.1, -0.01],
                    "charge_defect_ratio": -0.1,
                    "fan_power_w": 300.0
                }),
            ),
            spec(
                "ASHP Cooler",
                "autosize_cooling",
                json!({
                    "cooling_capacity_w": 10_000.0,
                    "cooling_eir": 0.33,
                    "zone_id": 1,
                    "speed_control_mode": "VariableSpeedIdeal",
                    "is_mini_split": true,
                    "compressor_pair_id": "pair-1",
                    "min_oat_cooling_c": 0.0,
                    "design_airflow_m3_s": 2.0,
                    "airflow_m3_s_per_w": 0.00004,
                    "crankcase_heater_w": 75.0,
                    "crankcase_heater_threshold_c": 4.5,
                    "crankcase_capacity_curve_coeffs": [1.0, 0.1, -0.01],
                    "charge_defect_ratio": -0.1,
                    "fan_power_w": 400.0
                }),
            ),
            spec(
                "Electric Furnace",
                "autosize_heating",
                json!({
                    "capacity_w": 10_000.0,
                    "eir": 1.0,
                    "zone_id": 1,
                    "setpoint": {},
                    "design_airflow_m3_s": 2.0,
                    "ducts": {"duct_airflow_m3_s_per_w": 0.00004},
                    "fan_power_w": 400.0
                }),
            ),
            spec(
                "Gas Furnace",
                "autosize_heating",
                json!({
                    "capacity_w": 8_000.0,
                    "afue": 0.8,
                    "zone_id": 1,
                    "setpoint": {},
                    "number_of_speeds": 2,
                    "stage_heating_capacities_w": [4_000.0, 10_000.0],
                    "stage_heating_eirs": [1.25, 1.25],
                    "design_airflow_m3_s": 2.0,
                    "ducts": {"duct_airflow_m3_s_per_w": 0.00004},
                    "fan_power_w": 400.0
                }),
            ),
        ];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the typed autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        for spec in specs {
            let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            else {
                panic!("the autosized config stays typed")
            };
            assert_eq!(
                data.get("design_airflow_m3_s"),
                Some(&json!(2.0)),
                "{} retains its explicit blower design airflow",
                spec.name
            );
            if matches!(spec.name.as_str(), "ASHP Heater" | "ASHP Cooler") {
                assert_eq!(data.get("is_mini_split"), Some(&json!(true)));
                assert_eq!(data.get("compressor_pair_id"), Some(&json!("pair-1")));
            }
            if spec.name == "ASHP Cooler" {
                assert_eq!(data.get("min_oat_cooling_c"), Some(&json!(0.0)));
            }
            if matches!(
                spec.name.as_str(),
                "ASHP Heater" | "ASHP Cooler" | "Air Conditioner"
            ) {
                assert_eq!(data.get("crankcase_heater_w"), Some(&json!(75.0)));
                assert_eq!(data.get("crankcase_heater_threshold_c"), Some(&json!(4.5)));
                assert_eq!(
                    data.get("crankcase_capacity_curve_coeffs"),
                    Some(&json!([1.0, 0.1, -0.01]))
                );
            }
            let expected_airflow = if spec.name == "Air Conditioner" {
                0.00005
            } else {
                0.00004
            };
            if matches!(spec.name.as_str(), "Electric Furnace" | "Gas Furnace") {
                assert_eq!(
                    data["ducts"].get("duct_airflow_m3_s_per_w"),
                    Some(&json!(expected_airflow))
                );
            } else {
                assert_eq!(
                    data.get("airflow_m3_s_per_w"),
                    Some(&json!(expected_airflow))
                );
                assert_eq!(data.get("charge_defect_ratio"), Some(&json!(-0.1)));
            }
            let expected_fan_w = match spec.name.as_str() {
                "ASHP Heater" => 200.0,
                "Air Conditioner" => 300.0,
                _ => 400.0,
            };
            assert_eq!(data.get("fan_power_w"), Some(&json!(expected_fan_w)));
            if spec.name == "Gas Furnace" {
                assert_eq!(data.get("number_of_speeds"), Some(&json!(2)));
                assert_eq!(
                    data.get("stage_heating_capacities_w"),
                    Some(&json!([4_000.0, 10_000.0]))
                );
                assert_eq!(data.get("stage_heating_eirs"), Some(&json!([1.25, 1.25])));
            }
        }
    }

    #[test]
    fn autosize_rebuild_recomputes_rated_cfm_and_capacity_ratios() {
        let mut params = Map::new();
        for (key, value) in [
            ("autosize_heating", json!(true)),
            ("heating_capacity_w", json!(8_000.0)),
            ("efficiency_afue", json!(0.8)),
            ("zone_id", json!(1)),
            ("number_of_speeds", json!(2)),
            ("heating_capacity_ratio_stage_0", json!(0.5)),
            ("heating_capacity_ratio_stage_1", json!(1.25)),
            ("heating_eir_stage_0", json!(1.25)),
            ("heating_eir_stage_1", json!(1.25)),
            ("heating_airflow_cfm", json!(1_000.0)),
        ] {
            params.insert(key.to_string(), value);
        }
        let mut spec = hvac_spec("Gas Furnace", FuelType::Gas, params);
        spec.typed_config = Some(
            rebuild_hvac_typed_config(&spec.name, &spec.parameters, &DuctDseParams::default())
                .expect("the rated fixture builds a typed config"),
        );
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .expect("the ratio-based furnace autosizes");

        let hares_equipment::ConfigPayload::Typed { data, .. } = &specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config")
            .payload
        else {
            panic!("the autosized config stays typed")
        };
        let capacity_w = data["capacity_w"].as_f64().expect("autosized capacity");
        assert_ne!(capacity_w, 8_000.0, "the fixture must change capacity");
        let stages = data["stage_heating_capacities_w"]
            .as_array()
            .expect("the stage ladder survives");
        assert_eq!(stages.len(), 2, "both declared stages must survive");
        for (stage, ratio) in stages.iter().zip([0.5, 1.25]) {
            let expected = capacity_w * ratio;
            assert!(
                (stage.as_f64().unwrap() - expected).abs() < 1e-9,
                "the ratio ladder must scale to the autosized capacity {capacity_w}"
            );
        }
        let expected_airflow = 1_000.0 * hares_physics::constants::CFM_TO_M3_S / capacity_w;
        let airflow = data["ducts"]["duct_airflow_m3_s_per_w"]
            .as_f64()
            .expect("the specific airflow survives");
        assert!(
            (airflow - expected_airflow).abs() < 1e-15,
            "rated CFM must be normalized against the autosized capacity: \
             expected {expected_airflow}, got {airflow}"
        );
    }

    #[test]
    fn autosize_rebuild_preserves_unlisted_scalar_and_nested_typed_fields() {
        let mut specs = vec![
            typed_autosize_spec(
                "Air Conditioner",
                "autosize_cooling",
                json!({
                    "capacity_w": 12_000.0,
                    "eir": 0.25,
                    "zone_id": 1,
                    "startup_cd": 0.12,
                    "min_oat_compressor_cooling_c": 4.0,
                    "duct": {
                        "dse_cool": 0.82,
                        "duct_zone_id": 2
                    },
                    "economizer": {
                        "changeover_setpoint_c": 13.5,
                        "damper": {
                            "minimum_oa_flow_m3_s": 0.04,
                            "design_oa_flow_m3_s": 0.35,
                            "max_oa_dew_point_c": 28.0,
                            "min_oa_temp_c": -15.0
                        }
                    }
                }),
            ),
            typed_autosize_spec(
                "Room AC",
                "autosize_cooling",
                json!({
                    "capacity_w": 3_500.0,
                    "eir": 0.30,
                    "zone_id": 1,
                    "startup_cd": 0.18,
                    "min_oat_compressor_cooling_c": 2.5,
                    "fan_power_w_per_m3_s": 500.0
                }),
            ),
            typed_autosize_spec(
                "ASHP Heater",
                "autosize_heating",
                json!({
                    "heating_capacity_w": 10_000.0,
                    "heating_eir": 0.33,
                    "backup_capacity_w": 5_000.0,
                    "zone_id": 1,
                    "defrost_control": "Timed",
                    "defrost_strategy": "Resistive",
                    "defrost_power_w": 350.0,
                    "duct": {
                        "dse_heat": 0.85,
                        "duct_zone_id": 2
                    }
                }),
            ),
        ];
        specs[1].parameters.insert("eir".to_string(), json!(0.30));
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the typed autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        fn payload_of(spec: &EquipmentSpec) -> &serde_json::Value {
            match &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            {
                hares_equipment::ConfigPayload::Typed { data, .. } => data,
                _ => panic!("the autosized config must stay typed"),
            }
        }

        let ac = payload_of(&specs[0]);
        assert_eq!(
            ac.get("startup_cd"),
            Some(&json!(0.12)),
            "Air Conditioner must retain startup_cd across autosize rebuild"
        );
        assert_eq!(
            ac.get("min_oat_compressor_cooling_c"),
            Some(&json!(4.0)),
            "Air Conditioner must retain min_oat_compressor_cooling_c across autosize rebuild"
        );
        assert_eq!(
            ac["economizer"].get("changeover_setpoint_c"),
            Some(&json!(13.5)),
            "Air Conditioner must retain nested economizer config across autosize rebuild"
        );
        assert_eq!(
            ac["duct"].get("dse_cool"),
            Some(&json!(0.82)),
            "Air Conditioner must retain nested duct.dse_cool across autosize rebuild"
        );
        assert_eq!(
            ac["duct"].get("duct_zone_id"),
            Some(&json!(2)),
            "Air Conditioner must retain nested duct.duct_zone_id across autosize rebuild"
        );

        let rac = payload_of(&specs[1]);
        assert_eq!(
            rac.get("startup_cd"),
            Some(&json!(0.18)),
            "Room AC must retain startup_cd across autosize rebuild"
        );
        assert_eq!(
            rac.get("min_oat_compressor_cooling_c"),
            Some(&json!(2.5)),
            "Room AC must retain min_oat_compressor_cooling_c across autosize rebuild"
        );
        assert_eq!(
            rac.get("fan_power_w_per_m3_s"),
            Some(&json!(500.0)),
            "Room AC must retain its explicit specific fan power across autosize rebuild"
        );

        let hp = payload_of(&specs[2]);
        assert_eq!(
            hp.get("defrost_control"),
            Some(&json!("Timed")),
            "ASHP Heater must retain defrost_control across autosize rebuild"
        );
        assert_eq!(
            hp.get("defrost_strategy"),
            Some(&json!("Resistive")),
            "ASHP Heater must retain defrost_strategy across autosize rebuild"
        );
        assert_eq!(
            hp.get("defrost_power_w"),
            Some(&json!(350.0)),
            "ASHP Heater must retain defrost_power_w across autosize rebuild"
        );
        assert_eq!(
            hp["duct"].get("dse_heat"),
            Some(&json!(0.85)),
            "ASHP Heater must retain nested duct.dse_heat across autosize rebuild"
        );
        assert_eq!(
            hp["duct"].get("duct_zone_id"),
            Some(&json!(2)),
            "ASHP Heater must retain nested duct.duct_zone_id across autosize rebuild"
        );
    }

    #[test]
    fn autosize_rebuild_preserves_axis_outside_each_heat_pump_rebuild() {
        let mut specs = vec![
            typed_autosize_spec(
                "ASHP Heater",
                "autosize_heating",
                json!({
                    "heating_capacity_w": 10_000.0,
                    "heating_eir": 0.33,
                    "cooling_capacity_w": 9_000.0,
                    "cooling_eir": 0.25,
                    "stage_cooling_capacities_w": [4_500.0, 10_800.0],
                    "stage_cooling_eirs": [0.30, 0.20],
                    "zone_id": 1
                }),
            ),
            typed_autosize_spec(
                "ASHP Cooler",
                "autosize_cooling",
                json!({
                    "cooling_capacity_w": 10_000.0,
                    "cooling_eir": 0.25,
                    "heating_capacity_w": 9_000.0,
                    "heating_eir": 0.40,
                    "stage_heating_capacities_w": [4_500.0, 10_800.0],
                    "stage_heating_eirs": [0.50, 0.30],
                    "zone_id": 1
                }),
            ),
        ];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            let other_axis_flag = if spec.name == "ASHP Heater" {
                "autosize_cooling"
            } else {
                "autosize_heating"
            };
            spec.parameters
                .insert(other_axis_flag.to_string(), json!(true));
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the typed autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        for spec in &specs {
            let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            else {
                panic!("the autosized config stays typed")
            };
            if spec.name == "ASHP Heater" {
                assert_eq!(
                    data.get("cooling_capacity_w"),
                    spec.parameters.get("cooling_capacity_w"),
                    "the autosized cooling scalar must update"
                );
                assert_eq!(data.get("cooling_eir"), Some(&json!(0.25)));
                assert_eq!(
                    data.get("stage_cooling_capacities_w"),
                    Some(&json!([4_500.0, 10_800.0]))
                );
                assert_eq!(data.get("stage_cooling_eirs"), Some(&json!([0.30, 0.20])));
            } else {
                assert_eq!(
                    data.get("heating_capacity_w"),
                    spec.parameters.get("heating_capacity_w"),
                    "the autosized heating scalar must update"
                );
                assert_eq!(data.get("heating_eir"), Some(&json!(0.40)));
                assert_eq!(
                    data.get("stage_heating_capacities_w"),
                    Some(&json!([4_500.0, 10_800.0]))
                );
                assert_eq!(data.get("stage_heating_eirs"), Some(&json!([0.50, 0.30])));
            }
        }
    }

    #[test]
    fn autosize_rebuild_rescales_ground_and_water_source_ratio_ladders() {
        let mut specs = vec![
            typed_autosize_spec(
                "GSHP Heater",
                "autosize_heating",
                json!({
                    "heating_capacity_w": 8_000.0,
                    "heating_eir": 0.33,
                    "number_of_speeds": 2,
                    "stage_heating_capacities_w": [4_000.0, 10_000.0],
                    "stage_heating_eirs": [0.40, 0.25],
                    "zone_id": 1
                }),
            ),
            typed_autosize_spec(
                "WSHP Cooler",
                "autosize_cooling",
                json!({
                    "cooling_capacity_w": 8_000.0,
                    "cooling_eir": 0.25,
                    "number_of_speeds": 2,
                    "stage_cooling_capacities_w": [4_000.0, 10_000.0],
                    "stage_cooling_eirs": [0.30, 0.20],
                    "zone_id": 1
                }),
            ),
        ];
        for spec in &mut specs {
            let (capacity_key, ratio_prefix) = if spec.name == "GSHP Heater" {
                ("heating_capacity_w", "heating_capacity_ratio_stage")
            } else {
                ("cooling_capacity_w", "cooling_capacity_ratio_stage")
            };
            spec.parameters
                .insert(capacity_key.to_string(), json!(8_000.0));
            spec.parameters
                .insert(format!("{ratio_prefix}_0"), json!(0.5));
            spec.parameters
                .insert(format!("{ratio_prefix}_1"), json!(1.25));
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        for spec in &specs {
            let heating = spec.name == "GSHP Heater";
            let capacity_key = if heating {
                "heating_capacity_w"
            } else {
                "cooling_capacity_w"
            };
            let stage_key = if heating {
                "stage_heating_capacities_w"
            } else {
                "stage_cooling_capacities_w"
            };
            let capacity_w = spec.parameters[capacity_key]
                .as_f64()
                .expect("autosized capacity");
            assert_ne!(capacity_w, 8_000.0, "the fixture must change capacity");
            let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            else {
                panic!("the autosized config stays typed")
            };
            assert_eq!(
                data.get(stage_key),
                Some(&json!([capacity_w * 0.5, capacity_w * 1.25])),
                "{} must rescale its ratio ladder to the autosized capacity",
                spec.name
            );
        }
    }

    #[test]
    fn autosize_rebuild_merges_duct_updates_onto_previous_config_and_metadata() {
        use hares_input::hpxml::Zone;
        use hares_input::hpxml::building::{DuctLocation, DuctSystem, DuctType};
        use hares_input::hpxml::resolve_hvac::compute_duct_dse_params;

        let mut spec = typed_autosize_spec(
            "Air Conditioner",
            "autosize_cooling",
            json!({
                "capacity_w": 12_000.0,
                "eir": 0.25,
                "zone_id": 1,
                "duct": {
                    "dse_cool": 0.82,
                    "duct_zone_id": 99,
                    "duct_supply_leakage_frac": 0.9,
                    "duct_return_leakage_frac": 0.8,
                    "duct_supply_ua_w_k": 999.0,
                    "duct_return_ua_w_k": 999.0,
                    "duct_supply_area_m2": 123.0,
                    "duct_return_area_m2": 456.0,
                    "duct_supply_r_m2_k_w": 9.0,
                    "duct_return_r_m2_k_w": 9.0,
                    "duct_house_volume_m3": 100.0,
                    "duct_zone_type": "garage"
                }
            }),
        );
        let reconciliation = hares_equipment::SetpointReconciliation {
            day: "weekday".to_string(),
            original_heating_c: [21.0; 24],
            original_cooling_c: [24.0; 24],
            adjusted_heating_c: [20.5; 24],
            adjusted_cooling_c: [24.5; 24],
        };
        let zip = hares_physics::zip::ZipLoad {
            pf: 0.91,
            ..hares_physics::zip::ZipLoad::constant_power()
        };
        let controller = hares_types::HvacControllerMetadata::new(
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            hares_types::HvacControllerWiring::Unspecified,
        );
        {
            let config = spec.typed_config.as_mut().expect("typed config");
            config.setpoints_reconciled = Some(vec![reconciliation.clone()]);
            config.zip = Some(zip);
            config.electrical_bus_id = hares_types::BusId(7);
            config.hvac_controller = controller;
        }
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        hares_input::resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect("the typed autosized spec resolves");

        let mut building = minimal_building();
        building.zones.push(Zone {
            key: hares_types::ZoneKey::from("attic"),
            kind: hares_types::SpaceKind::Attic,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            height_m: Some(2.5),
            hpxml_location: Some("attic - vented".to_string()),
            attached_wall_ids: Vec::new(),
            duct_systems: vec![
                DuctSystem {
                    id: "supply".to_string(),
                    leakage_fraction: Some(0.1),
                    leakage_cfm25: None,
                    insulation_r_value_m2_k_w: Some(1.0),
                    effective_r_value_m2_k_w: Some(2.0),
                    surface_area_m2: Some(20.0),
                    location: DuctLocation::OutsideConditionedSpace,
                    duct_type: DuctType::Supply,
                },
                DuctSystem {
                    id: "return".to_string(),
                    leakage_fraction: Some(0.05),
                    leakage_cfm25: None,
                    insulation_r_value_m2_k_w: Some(1.0),
                    effective_r_value_m2_k_w: Some(2.0),
                    surface_area_m2: Some(10.0),
                    location: DuctLocation::OutsideConditionedSpace,
                    duct_type: DuctType::Return,
                },
            ],
            vented: true,
            ventilation_ach: None,
            ventilation_sla: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        });
        let duct_params =
            compute_duct_dse_params(&building, None).expect("the attic duct measurements resolve");
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params,
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let mut raw_spec = typed_autosize_spec(
            "Air Conditioner",
            "autosize_cooling",
            json!({"capacity_w": 12_000.0, "eir": 0.25, "zone_id": 1}),
        );
        raw_spec.instance_name = Some("Raw autosized AC".to_string());
        raw_spec.parameters.insert("eir".to_string(), json!(0.25));
        raw_spec.parameters.insert("zone_id".to_string(), json!(1));
        {
            let config = raw_spec.typed_config.as_mut().expect("raw config");
            config.payload = hares_equipment::ConfigPayload::default();
            config.setpoints_reconciled = Some(vec![reconciliation.clone()]);
            config.zip = Some(zip);
            config.electrical_bus_id = hares_types::BusId(9);
            config.hvac_controller = controller;
        }
        let mut specs = vec![spec, raw_spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building)
            .expect("the typed equipment autosizes");

        let expected =
            rebuild_hvac_typed_config(&specs[0].name, &specs[0].parameters, &ctx.duct_params)
                .expect("the rebuilt config supplies the autosized duct result");
        let hares_equipment::ConfigPayload::Typed {
            data: expected_data,
            ..
        } = expected.payload
        else {
            panic!("the rebuilt config stays typed")
        };
        let config = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config");
        let hares_equipment::ConfigPayload::Typed { data, .. } = &config.payload else {
            panic!("the autosized config stays typed")
        };
        for key in [
            "duct_supply_leakage_frac",
            "duct_return_leakage_frac",
            "duct_supply_ua_w_k",
            "duct_return_ua_w_k",
            "duct_supply_area_m2",
            "duct_return_area_m2",
            "duct_supply_r_m2_k_w",
            "duct_return_r_m2_k_w",
            "duct_house_volume_m3",
            "duct_zone_type",
            "duct_latitude_deg",
            "duct_longitude_deg",
        ] {
            assert_eq!(
                data["duct"].get(key),
                expected_data["duct"].get(key),
                "the autosized rebuild must overlay recomputed duct key '{key}'"
            );
        }
        assert_eq!(
            data["duct"].get("duct_latitude_deg"),
            Some(&json!(39.74)),
            "the recomputed duct site latitude must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_longitude_deg"),
            Some(&json!(-104.87)),
            "the recomputed duct site longitude must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_zone_id"),
            Some(&json!(1)),
            "the rebuilt duct zone must replace the placeholder zone"
        );
        assert_eq!(
            data["duct"].get("duct_supply_leakage_frac"),
            Some(&json!(0.1)),
            "the recomputed supply leakage must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_return_leakage_frac"),
            Some(&json!(0.05)),
            "the recomputed return leakage must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_supply_ua_w_k"),
            Some(&json!(10.0)),
            "the recomputed supply UA must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_return_ua_w_k"),
            Some(&json!(5.0)),
            "the recomputed return UA must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_supply_area_m2"),
            Some(&json!(20.0)),
            "the recomputed supply area must replace the placeholder"
        );
        assert_eq!(
            data["duct"].get("duct_return_area_m2"),
            Some(&json!(10.0)),
            "the recomputed return area must replace the placeholder"
        );
        assert_eq!(
            data["duct"].get("duct_supply_r_m2_k_w"),
            Some(&json!(1.0)),
            "the recomputed supply nominal R must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_return_r_m2_k_w"),
            Some(&json!(1.0)),
            "the recomputed return nominal R must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_house_volume_m3"),
            Some(&json!(400.0)),
            "the recomputed house volume must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("duct_zone_type"),
            Some(&json!("attic_vented")),
            "the recomputed duct zone type must survive the rebuild"
        );
        assert_eq!(
            data["duct"].get("dse_cool"),
            Some(&json!(0.82)),
            "a caller-supplied explicit DSE override is not in the recomputed key list and survives"
        );
        assert_eq!(
            config.setpoints_reconciled,
            Some(vec![reconciliation.clone()])
        );
        assert_eq!(config.zip, Some(zip));
        assert_eq!(config.electrical_bus_id, hares_types::BusId(7));
        assert_eq!(config.hvac_controller, controller);
        let raw_config = specs[1]
            .typed_config
            .as_ref()
            .expect("the raw-payload spec rebuilds as typed");
        assert_eq!(raw_config.setpoints_reconciled, Some(vec![reconciliation]));
        assert_eq!(raw_config.zip, Some(zip));
        assert_eq!(raw_config.electrical_bus_id, hares_types::BusId(9));
        assert_eq!(raw_config.hvac_controller, controller);
    }

    /// A multi-location rebuild clears stale single-zone dynamic geometry so
    /// the merged config retains the required static Credit fallback.
    #[test]
    fn autosize_rebuild_clears_stale_dynamic_geometry_for_multi_zone_fallback() {
        use hares_input::hpxml::building::{DuctLocation, DuctSystem, DuctType};
        use hares_input::hpxml::resolve_hvac::compute_duct_dse_params;
        use hares_input::hpxml::{Zone, ZoneType};

        let mut spec = typed_autosize_spec(
            "Air Conditioner",
            "autosize_cooling",
            json!({
                "capacity_w": 12_000.0,
                "eir": 0.25,
                "zone_id": 1,
                "duct": {
                    "duct_zone_id": 99,
                    "duct_supply_leakage_frac": 0.9,
                    "duct_return_leakage_frac": 0.8,
                    "duct_supply_ua_w_k": 999.0,
                    "duct_return_ua_w_k": 999.0,
                    "duct_supply_area_m2": 123.0,
                    "duct_return_area_m2": 456.0,
                    "duct_supply_r_m2_k_w": 9.0,
                    "duct_return_r_m2_k_w": 9.0,
                    "duct_house_volume_m3": 100.0,
                    "duct_zone_type": "garage"
                }
            }),
        );
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        hares_input::resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect("the typed autosized spec resolves");

        let duct = |id: &str, duct_type| DuctSystem {
            id: id.to_string(),
            leakage_fraction: (duct_type == DuctType::Return).then_some(0.0),
            leakage_cfm25: None,
            insulation_r_value_m2_k_w: Some(1.0),
            effective_r_value_m2_k_w: Some(2.0),
            surface_area_m2: Some(if duct_type == DuctType::Supply {
                20.0
            } else {
                10.0
            }),
            location: DuctLocation::OutsideConditionedSpace,
            duct_type,
        };
        let zone = |zone_type: ZoneType, location: &str, duct_systems| {
            let (key, kind, conditioning) = match zone_type {
                ZoneType::Conditioned => (
                    "conditioned",
                    hares_types::SpaceKind::Indoor,
                    hares_types::Conditioning::Conditioned,
                ),
                ZoneType::Attic => (
                    "attic",
                    hares_types::SpaceKind::Attic,
                    hares_types::Conditioning::Unconditioned,
                ),
                ZoneType::Garage => (
                    "garage",
                    hares_types::SpaceKind::Garage,
                    hares_types::Conditioning::Unconditioned,
                ),
                ZoneType::Foundation => (
                    "foundation",
                    hares_types::SpaceKind::Foundation,
                    hares_types::Conditioning::Unconditioned,
                ),
                other => panic!("{other:?} is not a modelled zone type"),
            };
            Zone {
                key: hares_types::ZoneKey::from(key),
                kind,
                conditioning,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                height_m: Some(2.5),
                hpxml_location: Some(location.to_string()),
                attached_wall_ids: Vec::new(),
                duct_systems,
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            }
        };
        let mut building = minimal_building();
        building.zones.push(zone(
            ZoneType::Attic,
            "attic - unvented",
            vec![duct("supply", DuctType::Supply)],
        ));
        building.zones.push(zone(
            ZoneType::Garage,
            "garage",
            vec![duct("return", DuctType::Return)],
        ));
        let duct_params = compute_duct_dse_params(&building, None)
            .expect("the multi-location duct measurements resolve");
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params,
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building)
            .expect("the typed equipment autosizes");

        let config = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config")
            .typed::<hares_equipment::hvac::cooling_config::CentralAirConditionerConfig>()
            .expect("the autosized central AC config deserializes");
        assert_eq!(
            config.duct.duct_zone_id, None,
            "multi-location ducts must not inherit the placeholder zone"
        );
        assert_eq!(
            config.duct.duct_supply_ua_w_k, None,
            "multi-location supply ducts must not retain dynamic UA"
        );
        assert_eq!(
            config.duct.duct_return_ua_w_k, None,
            "multi-location return ducts must not retain dynamic UA"
        );
        assert_eq!(
            config.duct.duct_supply_leakage_frac, None,
            "absent rebuilt leakage must not inherit an explicit placeholder fraction"
        );
        assert_eq!(
            config.duct.duct_return_leakage_frac,
            Some(0.0),
            "an explicit zero rebuilt leakage must remain distinct from absence"
        );
        assert_eq!(
            config.duct.duct_zone_type.as_deref(),
            Some("attic_unvented")
        );
    }

    /// A direct `eir` carried only by a typed, autosized resistance-heating
    /// spec survives the capacity rebuild rather than being re-derived from the
    /// appliance-efficiency parameter, so an explicit override is not inverted.
    #[test]
    fn autosize_rebuild_preserves_typed_eir() {
        let declared_eir = 1.15_f64;
        let spec = |name: &str, data: Value| {
            let mut params = Map::new();
            params.insert("autosize_heating".to_string(), json!(true));
            params.insert("heating_efficiency".to_string(), json!(0.5));
            EquipmentSpec {
                distribution_system_idref: None,
                name: name.to_string(),
                instance_name: Some(name.to_string()),
                fuel_type: FuelType::Electric,
                parameters: params,
                zip_params: None,
                typed_overrides: Map::new(),
                typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                    name.to_string(),
                    name.to_string(),
                    hares_equipment::ConfigPayload::Typed {
                        type_name: name.to_string(),
                        version: 1,
                        data,
                    },
                )),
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
        };
        let mut specs = vec![
            spec(
                "Electric Furnace",
                json!({"capacity_w": 10_000.0, "eir": declared_eir, "zone_id": 1, "setpoint": {}}),
            ),
            spec(
                "Electric Boiler",
                json!({"capacity_w": 10_000.0, "eir": declared_eir, "zone_id": 1, "loop_id": 1, "setpoint": {}}),
            ),
            spec(
                "Electric Baseboard",
                json!({"capacity_w": 5_000.0, "eir": declared_eir, "zone_id": 1, "setpoint": {}}),
            ),
        ];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the typed autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        for spec in &specs {
            let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
                .typed_config
                .as_ref()
                .expect("autosizing produces a typed config")
                .payload
            else {
                panic!("the autosized config stays typed")
            };
            let eir = data
                .get("eir")
                .and_then(serde_json::Value::as_f64)
                .expect("the rebuilt config carries eir");
            assert!(
                (eir - declared_eir).abs() < 1e-12,
                "{} must preserve declared eir={declared_eir}, got {eir}",
                spec.name
            );
        }
    }

    /// Furnace specific fan power survives autosizing from both supported
    /// sources: a typed SI override and the raw CFM parameter an HPXML spec
    /// carries while its typed config waits for a capacity.
    #[test]
    fn autosize_rebuild_preserves_specific_fan_power() {
        let declared_specific = 1_059.44_f64;
        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("efficiency_afue".to_string(), json!(0.92));
        let mut specs = vec![EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: Some("Gas Furnace".to_string()),
            fuel_type: FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                "Gas Furnace".to_string(),
                "Gas Furnace".to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: "Gas Furnace".to_string(),
                    version: 1,
                    data: json!({
                        "capacity_w": 10_000.0,
                        "afue": 0.92,
                        "fan_power_w_per_m3_s": declared_specific,
                        "zone_id": 1,
                        "setpoint": {}
                    }),
                },
            )),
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
        }];
        let mut hpxml_params = Map::new();
        hpxml_params.insert("autosize_heating".to_string(), json!(true));
        hpxml_params.insert("efficiency_afue".to_string(), json!(0.92));
        hpxml_params.insert("fan_power_w_per_cfm".to_string(), json!(0.5));
        hpxml_params.insert("auxiliary_power_w".to_string(), json!(300.0));
        specs.push(EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: Some("HPXML Gas Furnace".to_string()),
            fuel_type: FuelType::Gas,
            parameters: hpxml_params,
            zip_params: None,
            typed_overrides: Map::new(),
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
        });

        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        for spec in &mut specs {
            hares_input::resolve_dx_spec_with_defaults(spec, &defaults, &mut Vec::new())
                .expect("the autosized spec resolves");
        }

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the furnace specs autosize");

        let hares_equipment::ConfigPayload::Typed { data, .. } = &specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config")
            .payload
        else {
            panic!("the autosized config stays typed")
        };
        let specific = data
            .get("fan_power_w_per_m3_s")
            .and_then(serde_json::Value::as_f64)
            .expect("the rebuilt config carries the specific fan power");
        assert!(
            (specific - declared_specific).abs() < 1e-12,
            "the rebuild must preserve fan_power_w_per_m3_s={declared_specific}, got {specific}"
        );

        let hpxml_config: hares_equipment::GasFurnaceConfig = specs[1]
            .typed_config
            .as_ref()
            .expect("the HPXML autosize rebuild produces a typed config")
            .typed()
            .expect("the rebuilt HPXML furnace config deserializes");
        assert_eq!(hpxml_config.fan_power_w, None);
        let hpxml_specific = hpxml_config
            .fan_power_w_per_m3_s
            .expect("the HPXML CFM parameter converts to the SI field");
        let expected_hpxml = 0.5 / hares_physics::constants::CFM_TO_M3_S;
        assert!(
            (hpxml_specific - expected_hpxml).abs() < 1e-9,
            "the HPXML rebuild must convert 0.5 W/CFM to {expected_hpxml}, \
             not fall back to EAE or the default; got {hpxml_specific}"
        );
    }

    /// A combustion furnace's declared fuel survives autosizing when it
    /// lives only on the caller's typed config: the capacity rebuild carries
    /// `fuel_type` into the parameter bag rather than falling back to the
    /// natural-gas default.
    #[test]
    fn autosize_rebuild_preserves_combustion_fuel() {
        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("efficiency_afue".to_string(), json!(0.92));
        let mut specs = vec![EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: Some("Gas Furnace".to_string()),
            fuel_type: FuelType::Oil,
            parameters: params,
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                "Gas Furnace".to_string(),
                "Gas Furnace".to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: "Gas Furnace".to_string(),
                    version: 1,
                    data: json!({
                        "capacity_w": 10_000.0,
                        "afue": 0.92,
                        "fuel_type": "Oil",
                        "zone_id": 1,
                        "setpoint": {}
                    }),
                },
            )),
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
        }];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        hares_input::resolve_dx_spec_with_defaults(&mut specs[0], &defaults, &mut Vec::new())
            .expect("the autosized spec resolves");

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the furnace spec autosizes");

        let rebuilt: hares_equipment::GasFurnaceConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config")
            .typed()
            .expect("the rebuilt furnace config deserializes");
        assert_eq!(
            rebuilt.fuel_type,
            FuelType::Oil,
            "the rebuild must preserve the declared combustion fuel"
        );
    }

    /// An autosized DX spec whose typed config carries a placeholder scalar
    /// EIR still resolves that ratio from its declared rating. The carry
    /// scoped to resistance heaters must not re-insert the placeholder.
    #[test]
    fn autosize_rebuild_keeps_dx_rating_ahead_of_typed_placeholder_eir() {
        let placeholder_eir = 0.22_f64;
        let seer = 16.0_f64;
        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        params.insert("efficiency_seer".to_string(), json!(seer));
        params.insert("number_of_speeds".to_string(), json!(1));
        let mut specs = vec![EquipmentSpec {
            distribution_system_idref: None,
            name: "Air Conditioner".to_string(),
            instance_name: Some("Air Conditioner".to_string()),
            fuel_type: FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                "Air Conditioner".to_string(),
                "Air Conditioner".to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: "Air Conditioner".to_string(),
                    version: 1,
                    data: json!({
                        "capacity_w": 24_000.0,
                        "eir": placeholder_eir,
                        "zone_id": 1,
                        "setpoint": {}
                    }),
                },
            )),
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
        }];
        let defaults = hares_input::DefaultsStore::load(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree loads");
        hares_input::resolve_dx_spec_with_defaults(&mut specs[0], &defaults, &mut Vec::new())
            .expect("the typed autosized spec resolves");

        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect("the typed equipment autosizes");

        let config: hares_equipment::CentralAirConditionerConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing produces a typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        let expected_eir = BTU_PER_HR_PER_W / seer;
        assert!(
            (config.eir - expected_eir).abs() < 1e-12,
            "the DX rating must supply eir={expected_eir}, not the typed placeholder \
             {placeholder_eir}; got {}",
            config.eir
        );
    }

    /// A malformed `curves` payload in an autosize spec must fail the
    /// post-autosize rebuild loudly, naming the field, rather than silently
    /// leaving the raw spec (with placeholder capacities) in place.
    #[test]
    fn autosize_rebuild_fails_loudly_on_malformed_curves() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert("curves".to_string(), json!({"stages": "not an array"}));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Air Conditioner".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let err = autosize_equipment_capacities(&mut specs, &thermal, &ctx, &minimal_building())
            .expect_err("a malformed curves payload must fail the autosize rebuild");
        assert!(
            err.to_string().contains("curves"),
            "the failure names the malformed field: {err}"
        );
    }

    #[test]
    fn autosize_applies_limits_clamp() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("autosize_heating_min_w".to_string(), json!(5000.0));
        params.insert("autosize_heating_max_w".to_string(), json!(600.0));
        // The typed config builds after autosizing, so the spec states
        // every field a furnace's config needs.
        params.insert("efficiency_afue".to_string(), json!(0.80));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Furnace".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let sized = raw_capacity * HEATING_OVERSIZE_FACTOR;
        assert!(
            sized > 600.0,
            "raw capacity {sized} must exceed max limit 600 W for this test to be meaningful"
        );
        assert!(
            (capacity_w - 600.0).abs() < 1e-6,
            "capacity must be clamped to max limit 600 W, got {capacity_w}"
        );
    }

    // ── Axis load fraction scaling ────────────────────────────────────────

    /// The autosizing context the fraction tests share: fixed design
    /// conditions, no internal-gain override, default duct parameters.
    fn fraction_ctx() -> AutosizeContext {
        AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        }
    }

    fn hvac_spec(name: &str, fuel: FuelType, params: Map<String, Value>) -> EquipmentSpec {
        EquipmentSpec {
            distribution_system_idref: None,
            name: name.to_string(),
            instance_name: None,
            fuel_type: fuel,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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

    fn read_capacity(spec: &EquipmentSpec, key: &str) -> f64 {
        spec.parameters
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("{key} must be set after autosizing"))
    }

    /// A 0.4 heating fraction (on the generic key a standalone heating
    /// system writes) scales the raw design load before the Manual S
    /// oversizing factor and the limits clamps: an unclamped spec sizes to
    /// `0.4 x raw x 1.4`, and a maximum clamp set below the scaled capacity
    /// wins outright instead of being scaled down with the load.
    #[test]
    fn heating_autosize_scales_by_axis_fraction_before_the_clamps() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let scaled = raw_capacity * 0.4 * HEATING_OVERSIZE_FACTOR;

        let mut unclamped = Map::new();
        unclamped.insert("autosize_heating".to_string(), json!(true));
        unclamped.insert("fraction_load_served".to_string(), json!(0.4));
        unclamped.insert("efficiency_afue".to_string(), json!(0.80));

        // A maximum clamp at half the scaled capacity: the clamp applies to
        // the scaled load, so it wins outright. Clamping the raw load first
        // and scaling afterwards would size the spec to half the clamp.
        let mut clamped = unclamped.clone();
        clamped.insert("autosize_heating_max_w".to_string(), json!(scaled * 0.5));
        // An explicit null unsets the axis-specific channel, so the generic
        // fraction governs exactly as it does in the runtime config reader.
        let mut null_axis = unclamped.clone();
        null_axis.insert("fraction_heating_load_served".to_string(), Value::Null);

        let mut specs = vec![
            hvac_spec("Gas Furnace", FuelType::Gas, unclamped),
            hvac_spec("Gas Furnace", FuelType::Gas, clamped),
            hvac_spec("Gas Furnace", FuelType::Gas, null_axis),
        ];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .unwrap();

        let sized = read_capacity(&specs[0], "heating_capacity_w");
        assert!(scaled > 0.0, "the scaled capacity must be positive");
        assert!(
            (sized - scaled).abs() < 1e-6,
            "a 0.4 axis fraction must size the raw load {raw_capacity} to \
             0.4 x {raw_capacity} x {factor_before_clamps} = {sized_expected}, got {sized}",
            factor_before_clamps = HEATING_OVERSIZE_FACTOR,
            sized_expected = scaled,
        );
        let clamped_w = read_capacity(&specs[1], "heating_capacity_w");
        assert!(
            (clamped_w - scaled * 0.5).abs() < 1e-6,
            "the <AutosizingLimits> maximum must win over the scaled raw load: \
             expected {}, got {clamped_w} (a clamp-then-scale order would give {})",
            scaled * 0.5,
            scaled * 0.25,
        );
        let null_axis_w = read_capacity(&specs[2], "heating_capacity_w");
        assert!(
            (null_axis_w - scaled).abs() < 1e-6,
            "an unset axis-specific fraction must fall back to the generic 0.4 \
             fraction rather than autosizing at full load: expected {scaled}, got {null_axis_w}"
        );
    }

    /// The cooling axis reads the heat pump's axis-specific fraction key
    /// ahead of the generic one, and falls back to the generic key a
    /// standalone cooling system writes; both size to the fraction of the
    /// raw design load before the Manual S cooling factor.
    #[test]
    fn cooling_autosize_scales_by_axis_fraction_before_the_clamps() {
        let env = one_zone_env(26.0, 35.0);
        let thermal = build_1r1c_solver(&env, 26.0);
        let building = minimal_building();
        let ctx = fraction_ctx();
        let (internal_gains_w, _) = compute_default_internal_gains(&ctx, &building).unwrap();
        let raw_capacity = thermal
            .autosize_design_day_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                SiteLocation::default(),
                internal_gains_w,
            )
            .unwrap()
            .abs();
        let scaled = raw_capacity * 0.4 * COOLING_OVERSIZE_FACTOR;

        let ac = |fraction_key: &str| {
            let mut params = Map::new();
            params.insert("autosize_cooling".to_string(), json!(true));
            params.insert(fraction_key.to_string(), json!(0.4));
            params.insert("efficiency_seer".to_string(), json!(13.0));
            hvac_spec("Air Conditioner", FuelType::Electric, params)
        };
        let mut clamped = ac("fraction_cooling_load_served");
        clamped
            .parameters
            .insert("autosize_cooling_max_w".to_string(), json!(scaled * 0.5));
        let mut specs = vec![
            ac("fraction_cooling_load_served"),
            ac("fraction_load_served"),
            clamped,
        ];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        for (spec, key) in specs[..2].iter().zip([
            "the axis-specific cooling fraction key",
            "the generic fraction fallback",
        ]) {
            let sized = read_capacity(spec, "cooling_capacity_w");
            assert!(
                (sized - scaled).abs() < 1e-6,
                "{key} must size the raw load {raw_capacity} to 0.4 x {raw_capacity} x \
                 {cooling_factor} = {scaled}, got {sized}",
                cooling_factor = COOLING_OVERSIZE_FACTOR,
            );
        }
        let clamped_w = read_capacity(&specs[2], "cooling_capacity_w");
        assert!(
            (clamped_w - scaled * 0.5).abs() < 1e-6,
            "the cooling <AutosizingLimits> maximum must win over the scaled raw \
             load: expected {}, got {clamped_w}",
            scaled * 0.5,
        );
    }

    /// A caller-supplied typed config is an authoritative source of the
    /// served fraction when its parameter bag does not duplicate that field.
    /// The fraction must both scale sizing and survive the capacity rebuild.
    #[test]
    fn typed_config_load_fraction_drives_autosizing_and_survives_rebuild() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();

        let mut params = Map::new();
        params.insert("autosize_heating".to_string(), json!(true));
        params.insert("efficiency_afue".to_string(), json!(0.80));
        let mut spec = hvac_spec("Gas Furnace", FuelType::Gas, params);
        let typed: hares_equipment::GasFurnaceConfig = serde_json::from_value(json!({
            "capacity_w": 10_000.0,
            "afue": 0.80,
            "fraction_load_served": 0.4,
            "zone_id": 1,
            "setpoint": {}
        }))
        .expect("the typed furnace config deserializes");
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Gas Furnace".to_string(),
                "Gas Furnace".to_string(),
                typed,
            )
            .expect("the typed furnace config builds"),
        );
        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .expect("the typed furnace autosizes");

        let expected = raw_capacity * 0.4 * HEATING_OVERSIZE_FACTOR;
        let sized = read_capacity(&specs[0], "heating_capacity_w");
        assert!(
            (sized - expected).abs() < 1e-6,
            "the typed config's 0.4 fraction must scale sizing: expected \
             {expected}, got {sized}"
        );
        let rebuilt: hares_equipment::GasFurnaceConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt furnace config deserializes");
        assert_eq!(
            rebuilt.fraction_load_served,
            Some(0.4),
            "the capacity rebuild must retain the typed config's fraction"
        );
    }

    /// A fraction of 1.0 must leave the sized capacity bit for bit equal to
    /// a spec with no fraction at all: full-fraction homes keep their
    /// previous rounding so the parity fixtures and goldens stay unchanged.
    #[test]
    fn full_fraction_autosize_keeps_capacity_bitwise_identical() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut absent = Map::new();
        absent.insert("autosize_heating".to_string(), json!(true));
        absent.insert("efficiency_afue".to_string(), json!(0.80));
        let mut full = absent.clone();
        full.insert("fraction_load_served".to_string(), json!(1.0));

        let mut specs = vec![
            hvac_spec("Gas Furnace", FuelType::Gas, absent),
            hvac_spec("Gas Furnace", FuelType::Gas, full),
        ];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .unwrap();

        let absent_w = read_capacity(&specs[0], "heating_capacity_w");
        let full_w = read_capacity(&specs[1], "heating_capacity_w");
        assert_eq!(
            absent_w.to_bits(),
            full_w.to_bits(),
            "a 1.0 axis fraction must not alter the sized capacity's rounding"
        );
    }

    /// Every zero-fraction sizing axis skips its design-day solve without
    /// error, consumes its autosize inputs, and keeps the strictly positive
    /// capacity floor its equipment constructor requires. Minimum clamps do
    /// not lift a unit that serves no load out of the floor.
    #[test]
    fn zero_axis_fractions_skip_sizing_to_the_positive_floor() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut heating = Map::new();
        heating.insert("autosize_heating".to_string(), json!(true));
        heating.insert("autosize_heating_min_w".to_string(), json!(5000.0));
        heating.insert("fraction_load_served".to_string(), json!(0.0));
        heating.insert("efficiency_afue".to_string(), json!(0.80));

        let mut cooling = Map::new();
        cooling.insert("autosize_cooling".to_string(), json!(true));
        cooling.insert("autosize_cooling_min_w".to_string(), json!(5000.0));
        cooling.insert("fraction_cooling_load_served".to_string(), json!(0.0));
        cooling.insert("efficiency_seer".to_string(), json!(13.0));

        let mut backup = Map::new();
        backup.insert("autosize_backup".to_string(), json!(true));
        backup.insert("autosize_backup_factor".to_string(), json!(1.5));
        backup.insert("fraction_heating_load_served".to_string(), json!(0.0));

        let mut specs = vec![
            hvac_spec("Gas Furnace", FuelType::Gas, heating),
            hvac_spec("Air Conditioner", FuelType::Electric, cooling),
            hvac_spec("ASHP Heater", FuelType::Electric, backup),
        ];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .expect("zero axis fractions must skip sizing without error");

        for (spec, (capacity_key, autosize_key)) in specs.iter().zip([
            ("heating_capacity_w", "autosize_heating"),
            ("cooling_capacity_w", "autosize_cooling"),
            ("backup_capacity_w", "autosize_backup"),
        ]) {
            let floor_w = read_capacity(spec, capacity_key);
            assert_eq!(
                floor_w.to_bits(),
                POSITIVE_CAPACITY_FLOOR_W.to_bits(),
                "{autosize_key}: a zero fraction must keep the 1 Btu/h positive floor"
            );
            assert!(
                !spec.parameters.contains_key(autosize_key),
                "{autosize_key} must be consumed on the zero-fraction skip"
            );
        }
        for (spec, limit_key) in specs[..2]
            .iter()
            .zip(["autosize_heating_min_w", "autosize_cooling_min_w"])
        {
            assert!(
                !spec.parameters.contains_key(limit_key),
                "{limit_key} must be consumed without lifting the zero-fraction floor"
            );
        }
        assert!(
            !specs[2].parameters.contains_key("autosize_backup_factor"),
            "the backup factor must be consumed on the zero-fraction skip"
        );
    }

    /// The backup axis scales by the heating fraction too: a heat pump
    /// serving 0.4 of the heating load sizes its backup to 0.4 of the raw
    /// design load at the default no-oversizing backup factor.
    #[test]
    fn backup_autosize_scales_by_the_heating_axis_fraction() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();

        let mut params = Map::new();
        params.insert("autosize_backup".to_string(), json!(true));
        params.insert("fraction_heating_load_served".to_string(), json!(0.4));
        let mut specs = vec![hvac_spec("ASHP Heater", FuelType::Electric, params)];
        autosize_equipment_capacities(&mut specs, &thermal, &fraction_ctx(), &minimal_building())
            .unwrap();

        let backup_w = read_capacity(&specs[0], "backup_capacity_w");
        let expected = raw_capacity * 0.4 * BACKUP_CAPACITY_FACTOR;
        assert!(
            (backup_w - expected).abs() < 1e-6,
            "the backup must size to the heating fraction's share of the design load: \
             expected {expected}, got {backup_w}"
        );
    }

    // ── Cooling autosizing with peak solar conditions ───────────────────

    /// Build a 1R1C solver with a south-facing window and a solar input
    /// column so that `autosize_capacity_cooling` can exercise the solar path.
    fn build_1r1c_solver_with_window(
        env: &EnvironmentState,
        indoor_temp_c: f64,
        azimuth_deg: f64,
        overhang: Option<OverhangGeometry>,
    ) -> (ThermalSolver, u32) {
        let ua = UA;
        let c = C;
        let a_c = DMatrix::from_row_slice(1, 1, &[-ua / c]);
        let b_c = DMatrix::from_row_slice(1, 3, &[ua / c, 1.0 / c, 1.0 / c]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };
        let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
            .expect("1R1C state-space model must be stable");

        let window_surface_id: u32 = 42;
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::from([(window_surface_id, 2)]),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig {
            window_zone_ids: HashMap::from([(window_surface_id, ZONE)]),
            window_properties: HashMap::from([(
                window_surface_id,
                hares_envelope::WindowSolarProperties {
                    shgc: 0.5,
                    winter_shgc: 0.5,
                    u_factor_w_m2_k: 2.0,
                    area_m2: 2.0,
                    transmittance: 0.4,
                    winter_transmittance: 0.4,
                    radiation_frac: 0.2,
                    glazing_curve: hares_physics::solar::GlazingCurve::from_u_shgc(2.0, 0.5),
                    tilt_deg: 90.0,
                    azimuth_deg,
                    overhang,
                },
            )]),
            ..ThermalSolverConfig::new(ZONE)
        };
        let thermal = ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
            .expect("1R1C ThermalSolver with window must construct");
        (thermal, window_surface_id)
    }

    #[test]
    fn cooling_autosize_with_window_includes_solar_gain() {
        // Zone starts at 26 °C (above cooling setpoint 23.9 °C) so the
        // solver computes the COOLING capacity needed to reach the target.
        // With outdoor at 35 °C and a south-facing window adding solar gain,
        // more cooling capacity is required than the zero-solar case.
        let env = one_zone_env(26.0, 35.0);
        let (thermal, _win_id) = build_1r1c_solver_with_window(&env, 26.0, 180.0, None);

        let zero_solar_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0)
            .abs();
        let solar_capacity = thermal
            .autosize_capacity_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                SiteLocation {
                    latitude_deg: 39.74, // Denver
                    longitude_deg: -104.87,
                    elevation_m: 1609.0,
                },
                0.0, // zero internal gains for baseline
            )
            .unwrap()
            .abs();

        // Cooling with solar should be meaningfully larger than zero-solar.
        assert!(
            solar_capacity > zero_solar_capacity + 100.0,
            "solar cooling capacity {solar_capacity} W should exceed zero-solar \
             {zero_solar_capacity} W by >100 W for building with south-facing window"
        );

        // Both should be positive (cooling needed).
        assert!(
            zero_solar_capacity > 0.0,
            "zero-solar capacity {zero_solar_capacity} should be positive"
        );
        assert!(
            solar_capacity > 0.0,
            "solar capacity {solar_capacity} should be positive"
        );
    }

    /// Both cooling design-day autosizing loops shade their design-day POA
    /// with the window's effective overhang, so an overhung south window sizes
    /// a smaller cooling capacity than its unshaded twin on the steady DC-gain
    /// loop and the hourly design-day loop alike.
    #[test]
    fn cooling_autosize_reduces_load_with_an_overhang_on_both_design_day_loops() {
        let env = one_zone_env(26.0, 35.0);
        let overhang = OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid overhang");
        let (unshaded, _) = build_1r1c_solver_with_window(&env, 26.0, 180.0, None);
        let (shaded, _) = build_1r1c_solver_with_window(&env, 26.0, 180.0, Some(overhang));

        let steady_unshaded = unshaded
            .autosize_capacity_cooling(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0, denver_site(), 0.0)
            .unwrap()
            .abs();
        let steady_shaded = shaded
            .autosize_capacity_cooling(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0, denver_site(), 0.0)
            .unwrap()
            .abs();
        assert!(
            steady_shaded < steady_unshaded,
            "the steady cooling design-day loop must size less with an overhang: \
             shaded {steady_shaded} W, unshaded {steady_unshaded} W"
        );

        let hourly_unshaded = unshaded
            .autosize_design_day_cooling(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0, denver_site(), 0.0)
            .unwrap();
        let hourly_shaded = shaded
            .autosize_design_day_cooling(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0, denver_site(), 0.0)
            .unwrap();
        assert!(
            hourly_shaded < hourly_unshaded,
            "the hourly cooling design-day loop must size less with an overhang: \
             shaded {hourly_shaded} W, unshaded {hourly_unshaded} W"
        );
    }

    #[test]
    fn heating_design_day_uses_zero_solar() {
        // Verify that the production heating design-day path uses zero solar
        // and constant temperature. It should match the preserved DC-gain
        // method (autosize_capacity) which uses zero solar by construction,
        // within a tolerance that accounts for thermal mass lag across warmup
        // and recording days.
        let env = one_zone_env(18.0, -10.0);
        let (thermal, _win_id) = build_1r1c_solver_with_window(&env, 18.0, 180.0, None);

        let heating_design_day = thermal
            .autosize_design_day_heating(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .unwrap();
        let dc_gain = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();

        assert!(
            heating_design_day > 400.0,
            "heating design-day capacity {heating_design_day} W should be substantial at -10 °C"
        );
        let rel_error = (heating_design_day - dc_gain).abs() / dc_gain;
        assert!(
            rel_error < 0.05,
            "heating design-day {heating_design_day:.3} W deviates from \
             DC gain {dc_gain:.3} W by {:.2} % (> 5 % tolerance); \
             heating design day must use zero solar and constant temperature",
            rel_error * 100.0
        );
    }

    // ── Backup heating autosizing (T-0120) ──────────────────────────

    #[test]
    fn autosize_backup_capacity_uses_design_heating_load() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_backup".to_string(), json!(true));
        // ASHP Heater — NOT ending in " Cooler" so needs_backup applies.
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "ASHP Heater".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let backup_w = result
            .parameters
            .get("backup_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("backup_capacity_w must be set after backup autosizing");

        // Default factor = BACKUP_CAPACITY_FACTOR = 1.0 (no oversizing).
        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let expected = raw_capacity * BACKUP_CAPACITY_FACTOR;
        assert!(
            (backup_w - expected).abs() < 1e-6,
            "backup capacity {backup_w} should equal raw {raw_capacity} × factor 1.0 = {expected}"
        );
        // autosize_backup flag must be consumed.
        assert!(
            !result.parameters.contains_key("autosize_backup"),
            "autosize_backup flag must be removed after backup autosizing"
        );
    }

    #[test]
    fn autosize_backup_applies_factor_override() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_backup".to_string(), json!(true));
        params.insert("autosize_backup_factor".to_string(), json!(1.5));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "ASHP Heater".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let backup_w = result
            .parameters
            .get("backup_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("backup_capacity_w must be set after backup autosizing");

        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -10.0)
            .abs();
        let with_override = raw_capacity * 1.5;
        let with_default = raw_capacity * BACKUP_CAPACITY_FACTOR;
        assert!(
            (backup_w - with_override).abs() < 1e-6,
            "with factor 1.5 override, backup {backup_w} should equal raw {raw_capacity} × 1.5 = {with_override}, not {with_default}"
        );
        assert!(
            (backup_w - with_default).abs() > 1.0,
            "with factor 1.5 override, backup {backup_w} must differ from default result {with_default}"
        );
        // autosize_backup flag must be consumed.
        assert!(
            !result.parameters.contains_key("autosize_backup"),
            "autosize_backup flag must be removed after backup autosizing"
        );
    }

    #[test]
    fn cooler_spec_excluded_from_backup_autosizing() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);

        let mut params = Map::new();
        params.insert("autosize_backup".to_string(), json!(true));
        // Ends with " Cooler" — should be excluded from backup autosizing.
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "ASHP Cooler".to_string(),
            instance_name: None,
            fuel_type: hares_types::FuelType::Electric,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -10.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 0.0,
            weather_lon: 0.0,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let building = minimal_building();

        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        // Cooler specs should NOT receive backup_capacity_w.
        assert!(
            !result.parameters.contains_key("backup_capacity_w"),
            "cooler spec must not receive backup_capacity_w"
        );
        // autosize_backup flag should be left intact (not consumed).
        assert!(
            result.parameters.contains_key("autosize_backup"),
            "cooler spec should retain autosize_backup flag since it was excluded"
        );
    }

    #[test]
    fn cooling_autosize_without_windows_matches_zero_solar() {
        // No windows in config → autosize_capacity_cooling should return the
        // same result as autosize_capacity (pure conduction).
        let env = one_zone_env(26.0, 35.0);
        let thermal = build_1r1c_solver(&env, 26.0);

        let zero_solar = thermal
            .autosize_capacity(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0)
            .abs();
        let solar = thermal
            .autosize_capacity_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                SiteLocation::default(),
                0.0,
            )
            .unwrap()
            .abs();

        assert!(
            (solar - zero_solar).abs() < 1e-6,
            "without windows, solar and zero-solar should match: \
             solar={solar}, zero-solar={zero_solar}"
        );
    }

    // ── Multi-node steady-state capacity regression (T-0123) ────────────────

    /// Build a 2-node solver with a thermally massive wall node.
    ///
    /// Thermal network:
    ///   zone (C=C_zone) ── UA_zo W/K ── outdoor
    ///   zone (C=C_zone) ── UA_zw W/K ── wall (C=C_wall) ── UA_wo W/K ── outdoor
    ///
    /// This models a high-R envelope where the wall-mass node has much larger
    /// capacitance than the zone-air node. The cold-start back-solve bug (prior
    /// to T-0123) would dramatically inflate autosize capacity for this model
    /// because it had to heat the wall mass from a uniform initial temperature.
    fn build_2node_high_r_solver(
        env: &EnvironmentState,
        indoor_temp_c: f64,
    ) -> (ThermalSolver, f64) {
        const C_ZONE: f64 = 200_000.0;
        const C_WALL: f64 = 2_000_000.0;
        const UA_ZO: f64 = 20.0;
        const UA_ZW: f64 = 100.0;
        const UA_WO: f64 = 10.0;

        // Effective steady-state UA from zone to outdoor (wall acts as an
        // intermediate thermal path: zone → wall → outdoor).
        // UA_eff = UA_zo + 1 / (1/UA_zw + 1/UA_wo)
        //        = UA_zo + UA_zw × UA_wo / (UA_zw + UA_wo)
        let ua_eff = UA_ZO + UA_ZW * UA_WO / (UA_ZW + UA_WO);

        // A_c: 2×2, d/dt [T_zone; T_wall]
        let a_c = DMatrix::from_row_slice(
            2,
            2,
            &[
                -(UA_ZO + UA_ZW) / C_ZONE,
                UA_ZW / C_ZONE,
                UA_ZW / C_WALL,
                -(UA_ZW + UA_WO) / C_WALL,
            ],
        );

        // B_c: 2×2, columns = [outdoor temp, HVAC to zone]
        let b_c =
            DMatrix::from_row_slice(2, 2, &[UA_ZO / C_ZONE, 1.0 / C_ZONE, UA_WO / C_WALL, 0.0]);

        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = StateSpaceModel::from_continuous(&a_c, &b_c, DT_S, &mapping)
            .expect("2-node model must be stable");

        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };

        let config = ThermalSolverConfig::new(ZONE);

        let thermal = ThermalSolver::new(model, wiring, config, DT_S, env, indoor_temp_c)
            .expect("2-node ThermalSolver must construct");

        (thermal, ua_eff)
    }

    #[test]
    fn multi_node_autosize_matches_analytical_steady_state_load() {
        // Regression test for T-0123: a 2-node model with a thermally massive
        // wall node. The old code's cold-start one-step back-solve inflated
        // the apparent capacity by a factor proportional to C_wall/C_zone
        // (≈ 10× for this model). The fix computes the DC gain via two-call
        // perturbation, which produces the analytical steady-state capacity.
        let env = one_zone_env(20.0, -10.0);
        let (thermal, ua_eff) = build_2node_high_r_solver(&env, 20.0);

        let target_c = DEFAULT_HEATING_SETPOINT_C; // 21.1 °C
        let design_outdoor_c = -10.0;

        let capacity = thermal.autosize_capacity(ZONE, target_c, design_outdoor_c);

        // Analytical steady-state load: UA_eff × (T_target − T_outdoor).
        // For the parameters above: ~29.09 W/K × 31.1 K ≈ 904.7 W.
        let expected = ua_eff * (target_c - design_outdoor_c);
        let rel_error = (capacity - expected).abs() / expected.abs();

        assert!(
            rel_error < 0.02,
            "autosize capacity {capacity:.3} W deviates by {:.3}% from analytical \
             steady-state load {expected:.3} W (UA_eff={ua_eff:.3} W/K, \
             ΔT={:.1} K)",
            rel_error * 100.0,
            target_c - design_outdoor_c,
        );

        // Sanity: the old cold-start back-solve would return capacity inflated
        // by C_wall/C_zone + 1 ≈ 11×. The correct result should be well under 5×
        // the analytical load.
        assert!(
            capacity < 5.0 * expected,
            "capacity {capacity:.1} W is suspiciously inflated beyond 5× \
             steady-state load {expected:.1} W — check DC gain computation"
        );
    }

    #[test]
    fn multi_node_autosize_delta_t_linearity() {
        // The DC gain method is linear — doubling ΔT should double capacity
        // (within numerical precision). This guards against the old cold-start
        // behaviour where the transient energy to heat wall mass did NOT scale
        // linearly with ΔT.
        let env = one_zone_env(20.0, 0.0);
        let (thermal, ua_eff) = build_2node_high_r_solver(&env, 20.0);

        let target = 21.1;
        let d1 = thermal.autosize_capacity(ZONE, target, 0.0); // ΔT = 21.1
        let d2 = thermal.autosize_capacity(ZONE, target, -10.0); // ΔT = 31.1

        let ratio = d2 / d1;
        let expected_ratio = (target - (-10.0)) / (target - 0.0); // 31.1 / 21.1 ≈ 1.474
        let ratio_error = (ratio - expected_ratio).abs() / expected_ratio;

        assert!(
            ratio_error < 0.02,
            "capacity ratio ΔT=31.1 / ΔT=21.1 = {d2:.2} / {d1:.2} = {ratio:.4}, expected \
             {expected_ratio:.4} (±2%): ratio_error={:.3}%",
            ratio_error * 100.0,
        );

        // Both capacities must be positive (heating).
        assert!(d1 > 0.0, "ΔT=21.1 capacity must be positive, got {d1:.2}");
        assert!(d2 > 0.0, "ΔT=31.1 capacity must be positive, got {d2:.2}");

        // Both should be close to the analytical UA_eff × ΔT.
        let exp1 = ua_eff * (target - 0.0);
        let exp2 = ua_eff * (target - (-10.0));
        assert!(
            (d1 - exp1).abs() / exp1 < 0.02,
            "ΔT=21.1 deviates from analytical"
        );
        assert!(
            (d2 - exp2).abs() / exp2 < 0.02,
            "ΔT=31.1 deviates from analytical"
        );
    }

    // ── Full-pipeline integration tests (parse → resolve → autosize) ────

    use hares_input::defaults::DefaultsStore;
    use hares_input::hpxml::building::parse_building;
    use hares_input::hpxml::equipment::resolve_equipment;

    /// Build a minimal HPXML document with a gas furnace that omits
    /// `<HeatingCapacity>` but includes efficiency and building metadata.
    fn furnace_without_heating_capacity_hpxml() -> &'static str {
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <Latitude>39.74</Latitude>
          <Longitude>-104.87</Longitude>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatingSystem>
            <SystemIdentifier id="fur1"/>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>0.92</Value>
            </AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
    }

    /// Build a minimal HPXML document with a gas furnace that includes an
    /// explicit `<HeatingCapacity>` — happy-path control for the autosizing
    /// pipeline test.
    fn furnace_with_heating_capacity_hpxml() -> &'static str {
        r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <Latitude>39.74</Latitude>
          <Longitude>-104.87</Longitude>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatingSystem>
            <SystemIdentifier id="fur1"/>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>0.92</Value>
            </AnnualHeatingEfficiency>
            <HeatingCapacity units="Btuh">60000</HeatingCapacity>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
    }

    /// Resolve equipment from an HPXML string. Returns the gas furnace spec
    /// (the first HVAC spec in the resolved list).
    fn resolve_furnace_spec(xml: &str) -> EquipmentSpec {
        let building = parse_building(xml).expect("HPXML must parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("equipment must resolve");
        specs
            .into_iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace must be in resolved specs")
    }

    #[test]
    fn autosize_pipeline_parse_to_capacity_with_epw_conditions() {
        let xml = furnace_without_heating_capacity_hpxml();
        let spec = resolve_furnace_spec(xml);

        // After resolve: autosize flag must be set, no capacity, no typed config.
        assert!(
            spec.parameters
                .get("autosize_heating")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "autosize_heating must be true when HeatingCapacity is omitted"
        );
        assert!(
            !spec.parameters.contains_key("heating_capacity_w"),
            "heating_capacity_w must be absent before autosizing"
        );
        assert!(
            spec.typed_config.is_none(),
            "typed_config must be None before autosizing"
        );

        // Build a 1R1C solver and run autosizing with EPW-derived design conditions.
        let env = one_zone_env(20.0, -5.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -15.0,
                cooling_design_db_c: 38.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing");

        // Autosize flag must be consumed.
        assert!(
            !result.parameters.contains_key("autosize_heating"),
            "autosize_heating must be removed after autosizing"
        );

        // Typed config must be rebuilt.
        assert!(
            result.typed_config.is_some(),
            "typed_config must be Some after autosizing"
        );

        // Capacity must be positive.
        assert!(
            capacity_w > 0.0,
            "autosized capacity {capacity_w} must be positive"
        );

        // Plausible range for this building: ΔT = 21.1 - (-15.0) = 36.1 K,
        // UA = 20 W/K, raw ≈ 722 W, after 1.4x ≈ 1010 W.
        let min_plausible = 100.0;
        let max_plausible = 50_000.0;
        assert!(
            capacity_w > min_plausible,
            "autosized capacity {capacity_w} W below plausible minimum {min_plausible} W"
        );
        assert!(
            capacity_w < max_plausible,
            "autosized capacity {capacity_w} W above plausible maximum {max_plausible} W"
        );

        // Capacity should scale with ΔT: computed value matches raw × Manual S factor.
        let raw_capacity = thermal
            .autosize_capacity(ZONE, DEFAULT_HEATING_SETPOINT_C, -15.0)
            .abs();
        let expected = raw_capacity * HEATING_OVERSIZE_FACTOR;
        assert!(
            (capacity_w - expected).abs() < 1e-6,
            "capacity {capacity_w} should equal raw {raw_capacity} × Manual S factor {HEATING_OVERSIZE_FACTOR} = {expected}"
        );
    }

    #[test]
    fn autosize_pipeline_preserves_connected_device_controller_metadata() {
        let xml = furnace_without_heating_capacity_hpxml().replace(
            "<HeatingSystem>",
            "<HVACControl><ConnectedDevice>\
             <IsConnected>true</IsConnected>\
             <DemandResponseCapability>true</DemandResponseCapability>\
             </ConnectedDevice></HVACControl><HeatingSystem>",
        );
        let spec = resolve_furnace_spec(&xml);
        assert!(
            spec.typed_config.is_none(),
            "the missing capacity defers the initial typed config"
        );

        let env = one_zone_env(20.0, -5.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -15.0,
                cooling_design_db_c: 38.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building)
            .expect("the connected furnace autosizes");

        let config = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing builds the deferred typed config");
        assert_eq!(
            config.hvac_controller.connectivity(),
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            "the deferred rebuild retains the controller parsed from HPXML"
        );
    }

    #[test]
    fn autosize_pipeline_parse_to_capacity_with_ashrae_152_fallback() {
        let xml = furnace_without_heating_capacity_hpxml();
        let spec = resolve_furnace_spec(xml);

        assert!(
            spec.parameters
                .get("autosize_heating")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "autosize_heating must be true when HeatingCapacity is omitted"
        );

        // Build a 1R1C solver and run autosizing with design_conditions = None
        // to exercise the ASHRAE 152 climate station fallback.
        let env = one_zone_env(20.0, -5.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: None,
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set after autosizing via ASHRAE 152 fallback");

        assert!(
            !result.parameters.contains_key("autosize_heating"),
            "autosize_heating must be removed after autosizing"
        );
        assert!(
            result.typed_config.is_some(),
            "typed_config must be Some after autosizing via ASHRAE 152 fallback"
        );
        assert!(
            capacity_w > 0.0,
            "autosized capacity {capacity_w} must be positive with ASHRAE 152 fallback"
        );

        // Denver ASHRAE 152 heating design temp is 3 °F (≈ -16 °C).
        // ΔT = 21.1 − (−16.1) ≈ 37 K, UA = 20 W/K → raw ≈ 740 W, after 1.4× ≈ 1040 W.
        let min_plausible = 100.0;
        let max_plausible = 50_000.0;
        assert!(
            capacity_w > min_plausible,
            "ASHRAE 152 fallback capacity {capacity_w} W below plausible minimum {min_plausible} W"
        );
        assert!(
            capacity_w < max_plausible,
            "ASHRAE 152 fallback capacity {capacity_w} W above plausible maximum {max_plausible} W"
        );
    }

    #[test]
    fn autosize_pipeline_explicit_capacity_skips_autosizing() {
        let xml = furnace_with_heating_capacity_hpxml();
        let spec = resolve_furnace_spec(xml);

        // With explicit HeatingCapacity, autosize should NOT be flagged.
        assert!(
            !spec
                .parameters
                .get("autosize_heating")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            "autosize_heating must be false when HeatingCapacity is explicitly provided"
        );

        // The explicit capacity is stored in params by the resolver.
        let capacity_before = spec
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be present when capacity is explicit");

        // The typed config should already be populated.
        assert!(
            spec.typed_config.is_some(),
            "typed_config must be Some when capacity is explicitly provided"
        );

        // Running autosize should not change the spec (no autosize flags
        // means the spec is skipped entirely).
        let env = one_zone_env(20.0, -5.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -15.0,
                cooling_design_db_c: 38.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        let mut specs = vec![spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building).unwrap();

        let result = &specs[0];
        assert!(
            !result.parameters.contains_key("autosize_heating"),
            "autosize_heating was not set, must not appear after autosizing"
        );
        // Explicit capacity must still be present and unchanged.
        let capacity_after = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must still be present after autosizing");
        assert!(
            (capacity_after - capacity_before).abs() < 1e-6,
            "explicit capacity must be unchanged by autosizing"
        );
    }

    // ── Design-day autosizing tests (T-0192) ────────────────────────────

    #[test]
    fn design_day_heating_zero_load_produces_zero_peak() {
        // When indoor and outdoor temperatures are equal, the required
        // HVAC input should be near zero (only thermal-mass redistribution
        // residuals remain, which approach zero after warmup).
        let target = 20.0;
        let design_outdoor = 20.0;
        let env = one_zone_env(target, design_outdoor);
        let thermal = build_1r1c_solver(&env, target);

        let peak = thermal
            .autosize_design_day_heating(ZONE, target, design_outdoor)
            .unwrap();
        assert!(
            peak.abs() < 1.0,
            "zero ΔT: peak load {peak} W should be near zero (< 1 W)"
        );
        assert!(peak.is_finite(), "peak load must be finite");
    }

    #[test]
    fn design_day_cooling_with_solar_returns_finite_positive() {
        // The cooling design day includes a diurnal outdoor temperature
        // profile and (when lat/lon is non-zero) solar gains. At a minimum,
        // verify the result is finite, non-negative, and non-zero when
        // there is a driving temperature difference.
        let target = 24.0;
        let design_outdoor = 35.0;
        let env = one_zone_env(target + 2.0, design_outdoor);
        let thermal = build_1r1c_solver(&env, target + 2.0);

        let peak = thermal
            .autosize_design_day_cooling(ZONE, target, design_outdoor, SiteLocation::default(), 0.0)
            .unwrap();
        assert!(peak.is_finite(), "cooling peak load must be finite");
        assert!(peak >= 0.0, "cooling capacity must be non-negative");
        assert!(
            peak > 1.0,
            "{target} °C target vs {design_outdoor} °C outdoor should produce \
             non-trivial cooling load, got {peak} W"
        );
    }

    #[test]
    fn design_day_heating_matches_dc_gain_within_tolerance() {
        // With constant outdoor temperature (no diurnal variation), the
        // design-day simulation with 2 warmup days should converge to the
        // discrete steady-state load, which closely approximates the DC
        // gain result. The expected discrepancy is < 0.1 % for a 1R1C model.
        let target = 21.1;
        let design_outdoor = -10.0;
        let env = one_zone_env(target - 1.0, design_outdoor);
        let thermal = build_1r1c_solver(&env, target - 1.0);

        let dc_gain_capacity = thermal
            .autosize_capacity(ZONE, target, design_outdoor)
            .abs();
        let design_day_capacity = thermal
            .autosize_design_day_heating(ZONE, target, design_outdoor)
            .unwrap();

        let rel_error = (design_day_capacity - dc_gain_capacity).abs() / dc_gain_capacity;
        assert!(
            rel_error < 0.005,
            "constant-outdoor design-day heating {design_day_capacity:.5} W deviates from \
             DC gain {dc_gain_capacity:.5} W by {:.3} % (> 0.5 % tolerance)",
            rel_error * 100.0
        );
    }

    #[test]
    fn design_day_cooling_matches_dc_gain_within_thermal_mass_tolerance() {
        // With constant outdoor temperature and zero solar (lat=0,lon=0 at
        // equator gives zero or near-zero solar at all hours for the July 21
        // clear-sky model), the design-day cooling simulation should
        // approximate the DC gain result. The diurnal outdoor temperature
        // variation introduces a small discrepancy from thermal mass lag.
        let target = 24.0;
        let design_outdoor = 35.0;
        let env = one_zone_env(target + 2.0, design_outdoor);
        let thermal = build_1r1c_solver(&env, target + 2.0);

        let dc_gain_capacity = thermal
            .autosize_capacity(ZONE, target, design_outdoor)
            .abs();
        let design_day_capacity = thermal
            .autosize_design_day_cooling(ZONE, target, design_outdoor, SiteLocation::default(), 0.0)
            .unwrap();

        // The design-day method uses a diurnal range of 11.7 °C, so the
        // outdoor temperature cycles between 23.3 and 35.0 °C. The peak
        // load approximately matches the DC gain (which uses constant
        // 35 °C). The thermal mass introduces a lag, so the peak may be
        // slightly lower. Allow 5 % tolerance for this thermal mass effect.
        let rel_error = (design_day_capacity - dc_gain_capacity).abs() / dc_gain_capacity;
        assert!(
            rel_error < 0.05,
            "design-day cooling {design_day_capacity:.3} W deviates from \
             DC gain {dc_gain_capacity:.3} W by {:.2} % (> 5 % tolerance)",
            rel_error * 100.0
        );
    }

    #[test]
    fn design_day_empty_zone_completes_without_panicking() {
        // A zone with zero thermal capacitance is a pathological (invalid)
        // model, but the design-day simulation loop must not panic when
        // encountering it. The solver should return 0 or a finite value
        // rather than producing NaN or panicking.
        //
        // Build a solver with C = 0 (no thermal mass). The state-space
        // model and autosize methods must handle this gracefully.
        let ua = 20.0;
        // C = 0 produces singular matrices (A_c = -UA/0 = -inf). The design-day
        // loop must not panic on degenerate input; it should return a finite value.
        // Use a tiny non-zero C to exercise the fast-response path.
        let _c = 0.0;
        let dt = 60.0;
        let c_tiny = 1.0; // J/K — extremely fast thermal response
        let a_c = DMatrix::from_row_slice(1, 1, &[-ua / c_tiny]);
        let b_c = DMatrix::from_row_slice(1, 2, &[ua / c_tiny, 1.0 / c_tiny]);
        let mapping = OutputMapping {
            output_count: 1,
            node_to_output: vec![(0, 0, 1.0)],
            input_to_output: vec![],
        };

        let model = match StateSpaceModel::from_continuous(&a_c, &b_c, dt, &mapping) {
            Ok(m) => m,
            Err(_) => {
                // With C=0 the matrices are singular; skip if construction fails.
                return;
            }
        };
        let wiring = StateSpaceWiring {
            zone_state_indices: HashMap::from([(ZONE, 0)]),
            zone_output_indices: HashMap::from([(ZONE, 0)]),
            zone_sensible_input_indices: HashMap::from([(ZONE, 1)]),
            outdoor_temp_input_indices: vec![0],
            ground_temp_input_indices: vec![],
            ground_drivers: vec![],
            indoor_temp_input_indices: vec![],
            solar_input_indices: HashMap::new(),
            c_zone_j_k: HashMap::new(),
            node_capacitances: HashMap::new(),
            node_index: HashMap::new(),
        };
        let config = ThermalSolverConfig::new(ZONE);

        let env = one_zone_env(20.0, 10.0);
        let thermal = match ThermalSolver::new(model, wiring, config, dt, &env, 20.0) {
            Ok(t) => t,
            Err(_) => return, // construction failure is acceptable
        };

        // Heating
        let h = thermal
            .autosize_design_day_heating(ZONE, 21.0, -10.0)
            .unwrap();
        assert!(h.is_finite(), "heating design-day must return finite value");
        assert!(h >= 0.0, "heating capacity must be non-negative");

        // Cooling
        let c = thermal
            .autosize_design_day_cooling(ZONE, 24.0, 35.0, SiteLocation::default(), 0.0)
            .unwrap();
        assert!(c.is_finite(), "cooling design-day must return finite value");
        assert!(c >= 0.0, "cooling capacity must be non-negative");
    }

    // ── Diurnal solar scan orientation regression tests (T-0195) ─────────

    #[test]
    fn west_window_diurnal_exceeds_noon_only_capacity() {
        // A zone with only west-facing windows should produce a higher peak
        // cooling capacity from the design-day diurnal simulation than from
        // the single-point noon-only DC gain method. At solar noon, the sun
        // azimuth is ~180° (south), which is nearly orthogonal to a west-facing
        // (270°) vertical window — yielding negligible direct beam gain. The
        // diurnal simulation captures the 4–6 PM solar peak where the sun
        // azimuth aligns with the window, producing significantly higher solar
        // gain and therefore a larger cooling requirement.
        // ACCA Manual J-2016 §7–8: hour-by-hour solar profiles per exposure
        // are required for accurate design cooling loads.
        let target = DEFAULT_COOLING_SETPOINT_C;
        let design_outdoor = 35.0;

        let env_west = one_zone_env(target + 2.0, design_outdoor);
        let (thermal, _win_id) =
            build_1r1c_solver_with_window(&env_west, target + 2.0, 270.0, None);

        let noon_only = thermal
            .autosize_capacity_cooling(ZONE, target, design_outdoor, denver_site(), 0.0)
            .unwrap()
            .abs();

        let diurnal = thermal
            .autosize_design_day_cooling(ZONE, target, design_outdoor, denver_site(), 0.0)
            .unwrap()
            .abs();

        // Both should produce positive cooling capacity.
        assert!(
            noon_only > 0.0,
            "noon-only cooling capacity {noon_only} must be positive"
        );
        assert!(
            diurnal > 0.0,
            "diurnal cooling capacity {diurnal} must be positive"
        );

        // The diurnal simulation must exceed noon-only by a meaningful
        // margin: the west-facing window receives substantial solar at
        // 4 PM that the noon-only method entirely misses.
        assert!(
            diurnal > noon_only + 25.0,
            "west-facing (270°) diurnal peak {diurnal} W must exceed noon-only \
             {noon_only} W (diurnal captures 4 PM west solar; noon misses it)"
        );
    }

    #[test]
    fn south_window_diurnal_matches_noon_only_within_tolerance() {
        // A zone with only south-facing windows should produce approximately
        // the same peak cooling capacity from the diurnal simulation as from
        // the single-point noon-only method. Solar noon (solar azimuth ~180°
        // for Northern Hemisphere) aligns well with a south-facing (180°)
        // vertical window, so the noon-only snapshot captures the peak solar
        // condition for this orientation. The remaining discrepancy comes
        // from the diurnal outdoor temperature profile (peak at 3 PM) and
        // thermal mass lag — both second-order effects compared to the
        // dominant solar-gain timing match.
        // ACCA Manual J-2016 §7–8: south-facing peak load coincides with
        // solar noon.
        let target = DEFAULT_COOLING_SETPOINT_C;
        let design_outdoor = 35.0;

        let env_south = one_zone_env(target + 2.0, design_outdoor);
        let (thermal, _win_id) =
            build_1r1c_solver_with_window(&env_south, target + 2.0, 180.0, None);

        let noon_only = thermal
            .autosize_capacity_cooling(ZONE, target, design_outdoor, denver_site(), 0.0)
            .unwrap()
            .abs();

        let diurnal = thermal
            .autosize_design_day_cooling(ZONE, target, design_outdoor, denver_site(), 0.0)
            .unwrap()
            .abs();

        // Both should produce positive cooling capacity.
        assert!(
            noon_only > 0.0,
            "noon-only cooling capacity {noon_only} must be positive"
        );
        assert!(
            diurnal > 0.0,
            "diurnal cooling capacity {diurnal} must be positive"
        );

        // South-facing windows peak near solar noon, so the diurnal result
        // should be close to the noon-only DC gain. Allow 10 % tolerance
        // for diurnal outdoor temperature profile (11.7 °C range peaking
        // at 3 PM) and thermal mass lag effects.
        let rel_error = (diurnal - noon_only).abs() / noon_only;
        assert!(
            rel_error < 0.10,
            "south-facing (180°) diurnal peak {diurnal:.3} W deviates from \
             noon-only {noon_only:.3} W by {:.2} % (> 10 % tolerance); \
             south windows peak near noon so the two methods should agree",
            rel_error * 100.0
        );
    }

    // ── Internal gains cooling autosizing tests (T-0193) ────────────────

    #[test]
    fn cooling_autosize_internal_gains_increases_capacity() {
        // With non-zero internal gains, the cooling capacity should increase
        // because the HVAC must remove additional heat generated inside the zone.
        let env = one_zone_env(26.0, 35.0);
        let (thermal, _win_id) = build_1r1c_solver_with_window(&env, 26.0, 180.0, None);

        let zero_gains_capacity = thermal
            .autosize_capacity_cooling(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0, denver_site(), 0.0)
            .unwrap()
            .abs();

        let with_gains_capacity = thermal
            .autosize_capacity_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                denver_site(),
                500.0, // 500 W internal gains
            )
            .unwrap()
            .abs();

        // Cooling with internal gains should be larger than without by
        // approximately the amount of the internal gains (within a small
        // tolerance for DC-gain linearity).
        let delta = with_gains_capacity - zero_gains_capacity;
        assert!(
            delta > 400.0,
            "internal gains increase should be close to 500 W, got {delta} W: \
             zero_gains={zero_gains_capacity}, with_gains={with_gains_capacity}"
        );
        assert!(
            (delta - 500.0).abs() < 10.0,
            "internal gains delta {delta} should be within 10 W of 500 W \
             (DC gain method is linear to machine precision for linear models)"
        );
    }

    #[test]
    fn cooling_autosize_zero_internal_gains_preserves_baseline() {
        // Backward compatibility: zone with internal gains = 0 should produce
        // the same sizing result as before the internal gains change.
        let env = one_zone_env(26.0, 35.0);
        let thermal = build_1r1c_solver(&env, 26.0);

        // DC-gain without solar (autosize_capacity)
        let dc_gain = thermal
            .autosize_capacity(ZONE, DEFAULT_COOLING_SETPOINT_C, 35.0)
            .abs();

        // Cooling-specific method with zero internal gains and zero solar
        // should match the DC-gain baseline.
        let cooling_zero_gains = thermal
            .autosize_capacity_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                SiteLocation::default(),
                0.0,
            )
            .unwrap()
            .abs();

        assert!(
            (cooling_zero_gains - dc_gain).abs() < 1e-6,
            "with zero internal gains and zero solar, \
             autosize_capacity_cooling ({cooling_zero_gains}) \
             must match autosize_capacity ({dc_gain})"
        );
    }

    #[test]
    fn compute_default_internal_gains_errors_when_no_floor_area_is_determinable() {
        // A zero conditioned volume and no zone floor area leave no floor
        // area: an input defect, an error naming the missing input (the silent-default rule;
        // the pre-fix code warned and sized on occupancy-only gains).
        let mut building = minimal_building();
        building.conditioned_volume_m3 = 0.0;
        let ctx = AutosizeContext {
            design_conditions: None,
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        let err = compute_default_internal_gains(&ctx, &building)
            .expect_err("no floor area is an error, not occupancy-only gains");
        let message = err.to_string();
        assert!(
            message.contains("floor area"),
            "the error must name the missing floor area, got: {message}"
        );
    }

    #[test]
    fn compute_default_internal_gains_matches_ashrae_defaults() {
        // Verify that the default internal gains match:
        // - Occupancy: 2 × 75 W/person = 150 W sensible (ASHRAE HoF 2021 Ch.18 Table 1)
        // - Lighting/plug: 5 W/m² per ASHRAE 62.2-2022 Appendix B
        // - Occupancy latent: 2 × 55 W/person = 110 W (ASHRAE HoF 2021 Ch.18 Table 1)

        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: None,
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        // minimal_building's volume 400 m³ over 2.5 m gives 160 m² of floor
        // area: occupancy plus the lighting/plug density.
        let (sensible, latent) = compute_default_internal_gains(&ctx, &building).unwrap();

        // Sensible: occupancy (150 W) + 160 m² × 5 W/m² = 950 W.
        let expected_occ_sensible = 2.0 * OCCUPANT_SENSIBLE_GAIN_W + 160.0 * 5.0;
        let expected_occ_latent = 2.0 * OCCUPANT_LATENT_GAIN_W; // 110 W

        assert!(
            (sensible - expected_occ_sensible).abs() < 1e-6,
            "occupancy-only sensible gains {sensible} should match \
             2 × {OCCUPANT_SENSIBLE_GAIN_W} = {expected_occ_sensible}"
        );
        assert!(
            (latent - expected_occ_latent).abs() < 1e-6,
            "occupancy-only latent gains {latent} should match \
             2 × {OCCUPANT_LATENT_GAIN_W} = {expected_occ_latent}"
        );
    }

    #[test]
    fn compute_default_internal_gains_includes_lighting_plug_from_floor_area() {
        // When the building has a conditioned floor area, the default internal
        // gains should include occupancy + 5 W/m² lights/plug loads.
        use hares_input::hpxml::building::Zone;

        let mut building = minimal_building();
        building.conditioned_volume_m3 = 180.0; // 150 m² × 2.4 m ceiling
        building.ceiling_height_m = 2.4;
        building.zones = vec![Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(75.0),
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
        }];

        let ctx = AutosizeContext {
            design_conditions: None,
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        let (sensible, latent) = compute_default_internal_gains(&ctx, &building).unwrap();

        // conditioned_volume / ceiling_height = 180 / 2.4 = 75 m²
        // Occupancy: 2 × 75 = 150 W
        // Lighting/plug: 75 × 5 = 375 W
        // Total sensible: 150 + 375 = 525 W
        let expected_sensible = 150.0 + 75.0 * 5.0;
        assert!(
            (sensible - expected_sensible).abs() < 1e-6,
            "gains with floor area: sensible {sensible} should match \
             occupancy (150 W) + lighting/plug (75m² × 5W/m² = 375 W) = {expected_sensible} W"
        );
        assert!(
            (latent - 110.0).abs() < 1e-6,
            "latent gains {latent} should match 2 × {OCCUPANT_LATENT_GAIN_W} = 110 W"
        );
    }

    #[test]
    fn compute_default_internal_gains_respects_context_override() {
        // When AutosizeContext provides non-zero internal gains (HPXML override),
        // those should take precedence over the computed defaults.
        let building = minimal_building();
        let ctx = AutosizeContext {
            design_conditions: None,
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 800.0,
            internal_gains_latent_w: 200.0,
        };

        let (sensible, latent) = compute_default_internal_gains(&ctx, &building).unwrap();

        assert!(
            (sensible - 800.0).abs() < 1e-6,
            "override: sensible should be 800 W, got {sensible}"
        );
        assert!(
            (latent - 200.0).abs() < 1e-6,
            "override: latent should be 200 W, got {latent}"
        );
    }

    #[test]
    fn design_day_cooling_internal_gains_increases_peak() {
        // Design-day cooling with internal gains should produce higher peak
        // than without (conservative sizing with gains).
        let target = 24.0;
        let design_outdoor = 35.0;
        let env = one_zone_env(target + 2.0, design_outdoor);
        let thermal = build_1r1c_solver(&env, target + 2.0);

        let zero_gains = thermal
            .autosize_design_day_cooling(ZONE, target, design_outdoor, SiteLocation::default(), 0.0)
            .unwrap();
        let with_gains = thermal
            .autosize_design_day_cooling(
                ZONE,
                target,
                design_outdoor,
                SiteLocation::default(),
                500.0,
            )
            .unwrap();

        assert!(
            with_gains > zero_gains + 400.0,
            "design-day cooling with 500 W internal gains ({with_gains} W) \
             should exceed zero-gains peak ({zero_gains} W) by ~500 W"
        );
        assert!(with_gains.is_finite(), "with-gains peak must be finite");
    }

    // ── Water heater autosizing tests ─────────────────────────

    fn wh_spec(name: &str, fuel: FuelType, extra_params: &[(&str, Value)]) -> EquipmentSpec {
        let mut params = Map::new();
        params.insert("autosize_water_heater".to_string(), json!(true));
        for (k, v) in extra_params {
            params.insert(k.to_string(), v.clone());
        }
        EquipmentSpec {
            distribution_system_idref: None,
            name: name.to_string(),
            instance_name: None,
            fuel_type: fuel,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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

    fn hpwh_spec_with_typed_overrides(
        extra_params: &[(&str, Value)],
        config: Value,
        overrides: &[(&str, Value)],
    ) -> EquipmentSpec {
        let mut spec = wh_spec("Heat Pump Water Heater", FuelType::Electric, extra_params);
        let cfg: hares_equipment::HeatPumpWaterHeaterConfig =
            serde_json::from_value(config).expect("the typed HPWH config deserializes");
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Heat Pump Water Heater".to_string(),
                "Heat Pump Water Heater".to_string(),
                cfg,
            )
            .expect("the typed HPWH config builds"),
        );
        for (key, value) in overrides {
            spec.typed_overrides.insert(key.to_string(), value.clone());
        }
        crate::dwelling::conversions::apply_spec_bag_to_typed_config(&mut spec)
            .expect("the spec overrides land on the typed payload");
        spec
    }

    /// A typed, autosized spec keeps its branch circuit when the parameter bag
    /// does not duplicate that instance configuration.
    #[test]
    fn wh_autosize_preserves_a_typed_branch_circuit() {
        let branch_circuit = json!({
            "breaker_a": 20,
            "voltage_v": 230.0,
            "phase_count": 1,
            "continuous_derate": 1.0
        });
        let mut spec = wh_spec("Electric Resistance Water Heater", FuelType::Electric, &[]);
        let config: hares_equipment::ElectricResistanceWaterHeaterConfig =
            serde_json::from_value(json!({"branch_circuit": branch_circuit}))
                .expect("the typed water-heater config deserializes");
        let mut typed = hares_equipment::EquipmentConfig::from_typed(
            "Electric Resistance Water Heater".to_string(),
            "Electric Resistance Water Heater".to_string(),
            config,
        )
        .expect("the typed water-heater config builds");
        typed.electrical_bus_id = hares_types::BusId(1);
        typed.zip = Some(hares_physics::zip::ZipLoad::constant_power());
        typed.hvac_sequence_rank = Some(5);
        spec.typed_config = Some(typed);

        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect("the typed water heater autosizes");
        let rebuilt: hares_equipment::ElectricResistanceWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.branch_circuit,
            serde_json::from_value(branch_circuit).expect("the expected branch circuit"),
            "the rebuild must not drop the typed instance's branch circuit"
        );
        let config = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config");
        assert_eq!(
            config.electrical_bus_id,
            hares_types::BusId(1),
            "the rebuild must not drop the typed instance's electrical bus"
        );
        assert_eq!(
            config.zip,
            Some(hares_physics::zip::ZipLoad::constant_power()),
            "the rebuild must not drop the typed instance's ZIP sidecar"
        );
        assert_eq!(
            config.hvac_sequence_rank,
            Some(5),
            "the rebuild must not drop the typed instance's sequence rank"
        );
    }

    /// A typed, autosized water heater spec keeps its `fixture_delivery_temp_c`
    /// when the parameter bag does not duplicate that field (covering both
    /// tankless and storage water heaters).
    #[test]
    fn typed_fixture_delivery_target_survives_the_water_heater_autosize_rebuild() {
        let mut tankless_spec = wh_spec(
            "Tankless Water Heater",
            FuelType::Gas,
            &[("autosize_water_heater_min_w", json!(50_000.0))],
        );
        tankless_spec.instance_name = Some("Tankless Water Heater #2".to_string());
        let tankless_cfg: hares_equipment::TanklessWaterHeaterConfig =
            serde_json::from_value(json!({
                "fuel_type": "Gas",
                "fixture_delivery_temp_c": 45.0
            }))
            .expect("the typed tankless config deserializes");
        tankless_spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Tankless Water Heater".to_string(),
                "Tankless Water Heater".to_string(),
                tankless_cfg,
            )
            .expect("the typed tankless config builds"),
        );

        let mut storage_spec = wh_spec("Electric Resistance Water Heater", FuelType::Electric, &[]);
        let storage_cfg: hares_equipment::ElectricResistanceWaterHeaterConfig =
            serde_json::from_value(json!({"fixture_delivery_temp_c": 43.5}))
                .expect("the typed storage water-heater config deserializes");
        storage_spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Electric Resistance Water Heater".to_string(),
                "Electric Resistance Water Heater".to_string(),
                storage_cfg,
            )
            .expect("the typed storage water-heater config builds"),
        );

        let mut specs = vec![tankless_spec, storage_spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect("the typed water heaters autosize");

        let rebuilt_tankless: hares_equipment::TanklessWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed tankless config")
            .typed()
            .expect("the rebuilt tankless config deserializes");
        assert_eq!(
            rebuilt_tankless.fixture_delivery_temp_c,
            Some(45.0),
            "the rebuild must not drop the typed tankless fixture delivery target"
        );
        assert_eq!(
            specs[0]
                .typed_config
                .as_ref()
                .expect("autosizing rebuilds the typed tankless config")
                .name,
            "Tankless Water Heater #2",
            "the water-heater autosize rebuild must preserve the spec's instance name"
        );

        let rebuilt_storage: hares_equipment::ElectricResistanceWaterHeaterConfig = specs[1]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed storage config")
            .typed()
            .expect("the rebuilt storage config deserializes");
        assert_eq!(
            rebuilt_storage.fixture_delivery_temp_c,
            Some(43.5),
            "the rebuild must not drop the typed storage fixture delivery target"
        );
    }

    /// A typed, autosized heat pump water heater spec keeps its
    /// `cop_curve_is_normalized` when the parameter bag does not duplicate it,
    /// so an autosize rebuild cannot silently revert a caller's explicit
    /// curve-scaling choice.
    #[test]
    fn typed_cop_curve_normalization_survives_the_water_heater_autosize_rebuild() {
        for expected in [false, true] {
            let mut spec = wh_spec("Heat Pump Water Heater", FuelType::Electric, &[]);
            let cfg: hares_equipment::HeatPumpWaterHeaterConfig =
                serde_json::from_value(json!({"cop_curve_is_normalized": expected}))
                    .expect("the typed heat pump water-heater config deserializes");
            spec.typed_config = Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Heat Pump Water Heater".to_string(),
                    "Heat Pump Water Heater".to_string(),
                    cfg,
                )
                .expect("the typed heat pump water-heater config builds"),
            );

            let mut specs = vec![spec];
            autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
                .expect("the typed heat pump water heater autosizes");
            let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
                .typed_config
                .as_ref()
                .expect("autosizing rebuilds the typed config")
                .typed()
                .expect("the rebuilt config deserializes");
            assert_eq!(
                rebuilt.cop_curve_is_normalized,
                Some(expected),
                "the rebuild must not drop cop_curve_is_normalized = {expected}"
            );
        }
    }

    /// A spec-level normalization override lands on the typed payload when the
    /// spec joins a blueprint. Autosizing must not let the resolver's older
    /// parameter-bag value replace that explicit choice on the rebuild.
    #[test]
    fn spec_cop_curve_normalization_override_survives_the_autosize_rebuild() {
        let mut spec = wh_spec("Heat Pump Water Heater", FuelType::Electric, &[]);
        spec.parameters
            .insert("cop_curve_is_normalized".to_string(), json!(false));
        let cfg: hares_equipment::HeatPumpWaterHeaterConfig =
            serde_json::from_value(json!({"cop_curve_is_normalized": false}))
                .expect("the typed heat pump water-heater config deserializes");
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Heat Pump Water Heater".to_string(),
                "Heat Pump Water Heater".to_string(),
                cfg,
            )
            .expect("the typed heat pump water-heater config builds"),
        );
        spec.typed_overrides
            .insert("cop_curve_is_normalized".to_string(), json!(true));
        crate::dwelling::conversions::apply_spec_bag_to_typed_config(&mut spec)
            .expect("the spec-level override lands on the typed payload");

        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect("the typed heat pump water heater autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.cop_curve_is_normalized,
            Some(true),
            "the rebuild must retain the explicit spec-level override over the resolver default"
        );
    }

    /// An explicit low-power override wins over the resolver's automatic
    /// cross-fade when an autosize rebuild constructs the typed config again.
    #[test]
    fn spec_low_power_override_survives_the_autosize_rebuild() {
        let mut spec = wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("uniform_energy_factor", json!(4.85))],
        );
        let cfg: hares_equipment::HeatPumpWaterHeaterConfig =
            serde_json::from_value(json!({"uniform_energy_factor": 4.85}))
                .expect("the typed heat pump water-heater config deserializes");
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Heat Pump Water Heater".to_string(),
                "Heat Pump Water Heater".to_string(),
                cfg,
            )
            .expect("the typed heat pump water-heater config builds"),
        );
        spec.typed_overrides
            .insert("low_power_hpwh".to_string(), json!(false));
        crate::dwelling::conversions::apply_spec_bag_to_typed_config(&mut spec)
            .expect("the spec-level override lands on the typed payload");

        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect("the typed heat pump water heater autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.low_power_hpwh,
            Some(false),
            "an explicit opt-out must not revert to automatic UEF cross-fade"
        );
    }

    #[test]
    fn wh_autosize_three_bedrooms_fifty_f_mains_120_f_setpoint() {
        // 3 bedrooms → tank 50 gal, FHR 48 GPH
        // mains = 50 °F (10 °C), setpoint = 120 °F (48.89 °C) → ΔT = 38.89 °C
        // usable vol = 0.7 × 50 = 35 gal
        // capacity = (48 − 35) × 4.3943 × 38.89 ≈ 13 × 170.9 ≈ 2222 W
        let setpoint_c = hares_physics::units::temperature_f_to_c(120.0);
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[("setpoint_c", json!(setpoint_c))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("heating_capacity_w must be set");
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("tank_volume_m3 must be set");

        assert!(
            !result.parameters.contains_key("autosize_water_heater"),
            "autosize flag must be consumed"
        );

        let expected_gal = 50.0;
        let expected_vol_m3 = hares_physics::units::volume_gal_to_m3(expected_gal);
        assert!(
            (volume_m3 - expected_vol_m3).abs() < 1e-6,
            "tank volume {volume_m3} m3 should match {expected_gal} gal → {expected_vol_m3} m3"
        );

        // 3 BR → FHR = 48 GPH
        let fhr_gph = required_fhr_gph(3.0);
        assert!(
            (fhr_gph - 48.0).abs() < 1e-6,
            "FHR for 3 BR should be 48 GPH"
        );

        let tank_gal = tank_volume_from_bedrooms_gal(3.0);
        assert!(
            (tank_gal - 50.0).abs() < 1e-6,
            "tank for 3 BR should be 50 gal"
        );

        // ΔT = 120 °F − 50 °F = 70 °F = 38.89 °C (setpoint 120 °F, mains 50 °F)
        // usable = 0.7 × 50 = 35 gal
        // capacity = (48 − 35) × 4.3943 × 38.89 = 13 × 170.9 ≈ 2222 W
        let expected_cap = (48.0 - 0.7 * 50.0) * WATER_ENERGY_FACTOR * (setpoint_c - 10.0);
        assert!(
            (capacity_w - expected_cap).abs() < 1e-3,
            "capacity {capacity_w:.2} W should match computed {expected_cap:.2} W \
             (13 gal deficit × 4.3943 factor × 38.89 K ΔT)"
        );
        assert!(
            capacity_w > 2000.0,
            "capacity {capacity_w} W should be reasonable"
        );
    }

    #[test]
    fn wh_autosize_false_explicit_capacity_not_overridden() {
        // When autosize_water_heater is false and explicit capacity is
        // provided, the autosizer must leave the spec unchanged.
        let mut params = Map::new();
        // No autosize_water_heater flag — explicit values only.
        params.insert("heating_capacity_w".to_string(), json!(4500.0));
        params.insert("tank_volume_m3".to_string(), json!(0.151));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Water Heater".to_string(),
            instance_name: None,
            fuel_type: FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("explicit capacity must remain");
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("explicit volume must remain");

        assert!(
            (capacity_w - 4500.0).abs() < 1e-6,
            "explicit capacity 4500 W should not be overridden, got {capacity_w}"
        );
        assert!(
            (volume_m3 - 0.151).abs() < 1e-6,
            "explicit volume 0.151 m3 should not be overridden, got {volume_m3}"
        );
    }

    #[test]
    fn wh_autosize_zero_bedrooms_uses_conservative_defaults() {
        // Zero bedrooms should NOT panic. The autosizer must fall back to
        // conservative defaults (50 gal, computed from default 2.0 bedroom
        // tier logic → 50 GPH FHR).
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[],
        )];
        autosize_water_heater_capacities(&mut specs, Some(0.0), 10.0).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("capacity must be set even with zero bedrooms");
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("volume must be set even with zero bedrooms");

        // Default tank for 0 BR is 50 gal.
        let expected_vol_m3 = hares_physics::units::volume_gal_to_m3(50.0);
        assert!(
            (volume_m3 - expected_vol_m3).abs() < 1e-6,
            "zero-bedroom default volume should be 50 gal, got {volume_m3} m3"
        );
        assert!(
            capacity_w > 0.0 && capacity_w.is_finite(),
            "zero-bedroom capacity {capacity_w} must be positive and finite"
        );
    }

    #[test]
    fn wh_autosize_unreasonable_mains_temp_errors() {
        // A mains temp of 60 °C is not cold water: the value is the weather's
        // (EnergyPlus's Site Mains Water Temperature; OS-HPXML applies no
        // static default), so a value outside the range is an input defect
        // and no temperature is substituted for it.
        let mut specs = vec![wh_spec("Gas Water Heater", FuelType::Gas, &[])];
        let err = autosize_water_heater_capacities(&mut specs, Some(3.0), 60.0)
            .expect_err("an unreasonable mains temperature must fail the autosizing");
        let shown = err.to_string();
        assert!(
            shown.contains("mains temperature") && shown.contains("60"),
            "the error names the input and its value: {shown}"
        );

        // Negative and non-finite temperatures fail the same way: the
        // weather's value is either present and sane or the input is
        // defective. Exactly 0 °C no longer fails: it is the
        // Burch-Christensen clamp floor (32 °F), the weather's own value
        // through the faithful `(t - 32.0) * 5.0 / 9.0` conversion (the
        // previous conversion's rounding sat an epsilon above the floor, so
        // the exclusive bound never met the clamp). A negative cannot come
        // from the weather model, so it stays a stand-in's signature.
        let mut zero_specs = vec![wh_spec("Gas Water Heater", FuelType::Gas, &[])];
        autosize_water_heater_capacities(&mut zero_specs, Some(3.0), 0.0)
            .expect("the clamp floor 0 °C is the weather's value and sizes");
        for temp in [-5.0, f64::NAN, f64::INFINITY] {
            let mut specs = vec![wh_spec("Gas Water Heater", FuelType::Gas, &[])];
            let err = autosize_water_heater_capacities(&mut specs, Some(3.0), temp)
                .expect_err("an out-of-range mains temperature must fail the autosizing");
            assert!(
                err.to_string().contains("mains temperature"),
                "the error names the input: {}",
                err
            );
        }
    }

    #[test]
    fn wh_autosize_missing_bedrooms_errors() {
        // NumberofBedrooms is required input (the HPXML schema requires it;
        // OS-HPXML applies no default), so an unavailable count fails the
        // autosizing naming the equipment: no tank volume or FHR is sized
        // from a stand-in count.
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[],
        )];
        let err = autosize_water_heater_capacities(&mut specs, None, 10.0)
            .expect_err("an unavailable bedroom count must fail the autosizing");
        let shown = err.to_string();
        assert!(
            shown.contains("Electric Resistance Water Heater") && shown.contains("bedroom count"),
            "the error names the equipment and the missing input: {shown}"
        );
    }

    #[test]
    fn wh_autosize_non_positive_capacity_errors() {
        // A non-positive sizing factor sizes nothing: the computed capacity
        // is the factor's product and everything else in it is positive by
        // construction. The pre-fix code substituted the 4500 W element
        // default and a 50 gal tank behind a warning.
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[("autosize_water_heater_factor", json!(0.0))],
        )];
        let err = autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect_err("a non-positive computed capacity must fail the autosizing");
        let shown = err.to_string();
        assert!(
            shown.contains("Electric Resistance Water Heater") && shown.contains("not positive"),
            "the error names the equipment and the capacity: {shown}"
        );

        // A negative factor fails the same way.
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[("autosize_water_heater_factor", json!(-1.5))],
        )];
        let err = autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect_err("a negative sizing factor must fail the autosizing");
        assert!(
            err.to_string().contains("not positive"),
            "the error names the capacity: {err}"
        );
    }

    /// A water heater whose typed rebuild fails is an error naming the
    /// water heater; the rebuild never silently downgrades the spec to its
    /// raw parameters, where the autosized capacity would run through
    /// placeholder equipment (the same rule the HVAC rebuild keeps).
    #[test]
    fn a_wh_typed_rebuild_failure_is_an_error_not_a_downgrade() {
        // A supported water-heater class with an invalid zone id fails the
        // rebuild's input validation. The typed config is present before
        // autosizing runs, so a silent downgrade would be visible as a
        // cleared field.
        let mut spec = wh_spec("Gas Water Heater", FuelType::Gas, &[("zone_id", json!(0))]);
        spec.typed_config = Some(hares_equipment::EquipmentConfig::with_payload(
            "Gas Water Heater".to_string(),
            "Gas Water Heater".to_string(),
            hares_equipment::ConfigPayload::Typed {
                type_name: "GasWaterHeaterConfig".to_string(),
                version: 1,
                data: serde_json::json!({}),
            },
        ));

        let mut specs = vec![spec];
        let before = specs[0].typed_config.clone();
        let err = autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
            .expect_err("a water heater whose typed rebuild fails must error, not downgrade");
        assert!(
            err.to_string().contains("Gas Water Heater"),
            "the error names the water heater, got: {err}"
        );
        assert_eq!(
            specs[0].typed_config, before,
            "a failed rebuild leaves the caller's typed config in place"
        );
    }

    #[test]
    fn wh_autosize_applies_factor_override() {
        // Water heater factor override should scale the capacity.
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[("autosize_water_heater_factor", json!(1.5))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("capacity must be set");

        // Base: 3 BR → FHR = 48, tank = 50 → deficit 13 gal
        // capacity_base = 13 × 4.3943 × 41.67 ≈ 2380 W
        // With factor 1.5: 2380 × 1.5 = 3570 W
        let base_cap = (48.0 - 0.7 * 50.0) * WATER_ENERGY_FACTOR * (DEFAULT_WH_SETPOINT_C - 10.0);
        let expected = base_cap * 1.5;
        assert!(
            (capacity_w - expected).abs() < 1e-3,
            "with factor 1.5, capacity should be base {base_cap:.2} × 1.5 = {expected:.2}, \
             got {capacity_w:.2}"
        );
        assert!(
            !result
                .parameters
                .contains_key("autosize_water_heater_factor"),
            "autosize_water_heater_factor must be consumed"
        );
    }

    #[test]
    fn wh_autosize_respects_min_capacity_limit() {
        // Minimum capacity clamp must work.
        let mut specs = vec![wh_spec(
            "Electric Resistance Water Heater",
            FuelType::Electric,
            &[("autosize_water_heater_min_w", json!(10000.0))],
        )];
        // 1 BR → tank = 40 gal, FHR = 36 GPH, usable = 28 gal, deficit = 8 gal
        // capacity = 8 × 4.3943 × 41.67 ≈ 1465 W, below 10kW min
        autosize_water_heater_capacities(&mut specs, Some(1.0), 10.0).unwrap();

        let result = &specs[0];
        let capacity_w = result
            .parameters
            .get("heating_capacity_w")
            .and_then(|v| v.as_f64())
            .expect("capacity must be set");

        assert!(
            (capacity_w - 10000.0).abs() < 1e-3,
            "capacity must be clamped to min 10 kW, got {capacity_w}"
        );
        assert!(
            !result
                .parameters
                .contains_key("autosize_water_heater_min_w"),
            "min limit must be consumed"
        );
    }

    #[test]
    fn wh_fhr_table_values_match_per_bedroom_sizing() {
        // Verify the FHR lookup table values.
        assert!((required_fhr_gph(1.0) - 36.0).abs() < 1e-6);
        assert!((required_fhr_gph(2.0) - 42.0).abs() < 1e-6);
        assert!((required_fhr_gph(3.0) - 48.0).abs() < 1e-6);
        assert!((required_fhr_gph(4.0) - 54.0).abs() < 1e-6);
        assert!((required_fhr_gph(5.0) - 62.0).abs() < 1e-6);
        assert!((required_fhr_gph(6.0) - 62.0).abs() < 1e-6);
        assert!((required_fhr_gph(0.0) - 50.0).abs() < 1e-6);
    }

    #[test]
    fn wh_tank_volume_table_matches_sizing_rules() {
        // Verify the tank volume lookup table.
        assert!((tank_volume_from_bedrooms_gal(1.0) - 40.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(2.0) - 40.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(3.0) - 50.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(4.0) - 50.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(5.0) - 60.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(6.0) - 60.0).abs() < 1e-6);
        assert!((tank_volume_from_bedrooms_gal(0.0) - DEFAULT_TANK_VOLUME_GAL).abs() < 1e-6);
    }

    /// A heat pump water heater sizes its compressor from the effective rated
    /// COP (`500 W * cop * factor`) and leaves the backup element capacity
    /// untouched, so the equipment model's 4500 W default applies.
    #[test]
    fn wh_autosize_hpwh_sizes_compressor_from_cop() {
        let cop = 1.174_536_058 * 3.75;
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("cop", json!(cop))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let compressor_w = result
            .parameters
            .get("compressor_power_w")
            .and_then(|v| v.as_f64())
            .expect("params must have compressor_power_w");
        let expected_w = 500.0 * cop;
        assert!(
            (compressor_w - expected_w).abs() < 1e-6,
            "expected {expected_w} W, got {compressor_w} W"
        );
        assert!(
            !result.parameters.contains_key("heating_capacity_w"),
            "the HPWH compressor capacity must not be written to the generic key"
        );
        assert!(
            result.parameters.get("backup_element_power_w").is_none(),
            "an omitted backup element capacity must stay absent so the 4500 W default applies"
        );
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("params must have tank_volume_m3");
        assert!(volume_m3 > 0.0);
        assert!(!result.parameters.contains_key("autosize_water_heater"));

        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = result
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert!(
            (rebuilt.compressor_power_w.expect("compressor capacity") - expected_w).abs() < 1e-6
        );
        assert_eq!(
            rebuilt.backup_element_power_w, None,
            "the rebuilt config must leave the backup element capacity absent"
        );
    }

    /// An explicit compressor capacity is the caller's: autosizing sizes only
    /// the missing tank volume and never overwrites the declared compressor.
    #[test]
    fn wh_autosize_hpwh_preserves_explicit_compressor_and_sizes_missing_volume() {
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("compressor_power_w", json!(3_200.0))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();
        let result = &specs[0];
        assert_eq!(
            result
                .parameters
                .get("compressor_power_w")
                .and_then(|v| v.as_f64()),
            Some(3_200.0),
            "an explicit compressor capacity is preserved"
        );
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("the missing tank volume is sized");
        let expected_vol_m3 = hares_physics::units::volume_gal_to_m3(50.0);
        assert!((volume_m3 - expected_vol_m3).abs() < 1e-6);
    }

    /// The legacy generic capacity key declares the same compressor capacity
    /// as the typed field, so autosizing only a missing tank must preserve it.
    #[test]
    fn wh_autosize_hpwh_preserves_legacy_compressor_capacity() {
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("heating_capacity_w", json!(6_000.0))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.compressor_power_w,
            Some(6_000.0),
            "the legacy heating_capacity_w alias is an explicit compressor capacity"
        );
        let expected_volume = hares_physics::units::volume_gal_to_m3(50.0);
        assert_eq!(
            rebuilt.tank_volume_m3,
            Some(expected_volume),
            "only the missing tank volume is autosized"
        );
    }

    /// Spec-level declarations landed on the typed payload before autosizing
    /// remain the caller's explicit compressor capacity and tank volume.
    #[test]
    fn wh_autosize_hpwh_preserves_spec_compressor_and_volume_overrides() {
        let spec = hpwh_spec_with_typed_overrides(
            &[],
            json!({}),
            &[
                ("compressor_power_w", json!(3_200.0)),
                ("tank_volume_m3", json!(0.2)),
            ],
        );
        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.compressor_power_w,
            Some(3_200.0),
            "the explicit spec-level compressor capacity must not be autosized away"
        );
        assert_eq!(
            rebuilt.tank_volume_m3,
            Some(0.2),
            "the explicit spec-level tank volume must not be replaced by bedroom sizing"
        );
    }

    /// Unsetting a typed tank volume through the spec override channel makes
    /// it absent for autosizing rather than suppressing the bedroom-derived
    /// volume with a null parameter-bag entry.
    #[test]
    fn wh_autosize_hpwh_sizes_a_spec_unset_volume() {
        let spec = hpwh_spec_with_typed_overrides(
            &[],
            json!({"tank_volume_m3": 0.2}),
            &[("tank_volume_m3", Value::Null)],
        );
        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        let expected = hares_physics::units::volume_gal_to_m3(50.0);
        assert_eq!(
            rebuilt.tank_volume_m3,
            Some(expected),
            "an unset tank volume is absent and must be sized from the three-bedroom home"
        );
    }

    /// Autosizing changes capacity and a missing volume, not the caller's
    /// tank discretization or the curves evaluated at its condenser nodes.
    #[test]
    fn wh_autosize_hpwh_preserves_tank_layout_and_curve_coefficients() {
        let capacity_coeffs = [0.6, 0.04, 0.00003, 0.005, -0.0001, -0.0002];
        let cop_coeffs = [1.1, 0.05, 0.00002, -0.01, 0.00003, -0.0004];
        let spec = hpwh_spec_with_typed_overrides(
            &[],
            json!({}),
            &[
                ("tank_nodes", json!(12)),
                ("capacity_biquadratic_coeffs", json!(capacity_coeffs)),
                ("cop_biquadratic_coeffs", json!(cop_coeffs)),
            ],
        );
        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(rebuilt.tank_nodes, Some(12));
        assert_eq!(rebuilt.capacity_biquadratic_coeffs, Some(capacity_coeffs));
        assert_eq!(rebuilt.cop_biquadratic_coeffs, Some(cop_coeffs));
    }

    /// Effective-COP inputs supplied through the spec override channel drive
    /// both the compressor calculation and the rebuilt typed configuration.
    #[test]
    fn wh_autosize_hpwh_uses_spec_cop_and_performance_overrides() {
        let spec = hpwh_spec_with_typed_overrides(
            &[
                ("cop", json!(3.0)),
                ("performance_adjustment", json!(1.0)),
                ("autosize_water_heater_factor", json!(1.25)),
            ],
            json!({"cop": 3.0, "performance_adjustment": 1.0}),
            &[("cop", json!(4.0)), ("performance_adjustment", json!(0.8))],
        );
        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(rebuilt.cop, Some(4.0));
        assert_eq!(rebuilt.performance_adjustment, Some(0.8));
        assert_eq!(
            rebuilt.compressor_power_w,
            Some(2_000.0),
            "500 W * COP 4.0 * performance adjustment 0.8 * factor 1.25"
        );
    }

    /// An explicit zero backup element capacity (a backup-less 120 V unit)
    /// survives autosizing and its rebuild.
    #[test]
    fn wh_autosize_hpwh_preserves_explicit_zero_backup() {
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("backup_element_power_w", json!(0.0))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();
        let result = &specs[0];
        assert_eq!(
            result
                .parameters
                .get("backup_element_power_w")
                .and_then(|v| v.as_f64()),
            Some(0.0),
            "an explicit zero backup capacity survives autosizing"
        );
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = result
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.backup_element_power_w,
            Some(0.0),
            "the rebuild must preserve the explicit zero backup capacity"
        );
        assert_eq!(
            rebuilt.compressor_power_w,
            Some(1_725.0),
            "with no declared COP, autosizing uses the rated default 500 W * 3.45"
        );
    }

    /// A zero or negative autosizing factor on a heat pump water heater fails
    /// closed rather than substituting a default compressor capacity.
    #[test]
    fn wh_autosize_hpwh_rejects_non_positive_sizing_factor() {
        for bad_factor in [0.0, -0.5] {
            let mut specs = vec![wh_spec(
                "Heat Pump Water Heater",
                FuelType::Electric,
                &[
                    ("cop", json!(3.5)),
                    ("autosize_water_heater_factor", json!(bad_factor)),
                ],
            )];
            let err = autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0)
                .expect_err("a non-positive HPWH sizing factor must fail autosizing");
            let msg = err.to_string();
            assert!(
                msg.contains("Heat Pump Water Heater") && msg.contains("not positive and finite"),
                "expected error naming the HPWH and non-positive capacity for factor {bad_factor}, got: {msg}"
            );
        }
    }

    /// The declared autosizing limits clamp the sized compressor capacity.
    #[test]
    fn wh_autosize_hpwh_respects_limits() {
        for (limit, bound, expected) in [
            ("autosize_water_heater_max_w", 1_000.0, 1_000.0),
            ("autosize_water_heater_min_w", 2_000.0, 2_000.0),
        ] {
            let mut specs = vec![wh_spec(
                "Heat Pump Water Heater",
                FuelType::Electric,
                &[("cop", json!(3.0)), (limit, json!(bound))],
            )];
            autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();
            assert_eq!(
                specs[0]
                    .parameters
                    .get("compressor_power_w")
                    .and_then(|v| v.as_f64()),
                Some(expected),
                "the declared {limit} clamps the sized compressor capacity"
            );
            assert!(
                !specs[0].parameters.contains_key(limit),
                "the consumed {limit} does not leak into the rebuilt parameters"
            );
        }
    }

    /// The rebuild must not drop the caller's operating mode when the parameter
    /// bag does not duplicate it.
    #[test]
    fn wh_autosize_hpwh_preserves_hp_only_mode() {
        let mut spec = wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("cop", json!(3.0))],
        );
        let cfg: hares_equipment::HeatPumpWaterHeaterConfig =
            serde_json::from_value(json!({"hp_only_mode": true}))
                .expect("the typed heat pump water-heater config deserializes");
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Heat Pump Water Heater".to_string(),
                "Heat Pump Water Heater".to_string(),
                cfg,
            )
            .expect("the typed heat pump water-heater config builds"),
        );
        let mut specs = vec![spec];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).expect("autosizes");
        let rebuilt: hares_equipment::HeatPumpWaterHeaterConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("autosizing rebuilds the typed config")
            .typed()
            .expect("the rebuilt config deserializes");
        assert_eq!(
            rebuilt.hp_only_mode,
            Some(true),
            "the rebuild must not drop the operating mode"
        );
    }

    /// The autosized HPWH path emits its own event, distinct from the
    /// preserved-capacity path, so an operator can tell a sized compressor from
    /// one the input declared.
    #[test]
    fn wh_autosize_hpwh_emits_a_distinct_autosize_event() {
        let subscriber = crate::environment::tracing_capture::WarningCapture::new(
            "autosized heat pump water heater compressor capacity",
        );
        let _guard = subscriber.install();
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("cop", json!(3.45))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();
        assert!(
            subscriber.count() > 0,
            "the autosized path must emit its own event"
        );
    }

    #[test]
    fn wh_autosize_hpwh_emits_a_distinct_preserve_event() {
        let subscriber = crate::environment::tracing_capture::WarningCapture::new(
            "preserved explicit heat pump water heater compressor capacity",
        );
        let _guard = subscriber.install();
        let mut specs = vec![wh_spec(
            "Heat Pump Water Heater",
            FuelType::Electric,
            &[("compressor_power_w", json!(3_200.0))],
        )];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();
        assert!(
            subscriber.count() > 0,
            "the preserved path must emit its own event"
        );
    }

    #[test]
    fn wh_autosize_indirect_tank_only_sets_volume() {
        // Indirect tanks get heat from the boiler. The autosizer computes
        // heating_capacity_w and writes it to spec.parameters (the generic
        // capacity field), but skips patching typed_config for Indirect Tank
        // because the config struct uses a different field name for capacity.
        // This test verifies: tank volume is set, flag is consumed.
        let mut specs = vec![wh_spec("Indirect Tank", FuelType::Gas, &[])];
        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("tank_volume_m3 must be set");

        let expected_vol_m3 = hares_physics::units::volume_gal_to_m3(50.0);
        assert!((volume_m3 - expected_vol_m3).abs() < 1e-6);

        // Indirect Tank typed_config is not patched (different field name);
        // heating_capacity_w in params is set by the generic capacity path
        // but not asserted here. Key verification: volume is set and flag consumed.
        assert!(
            !result.parameters.contains_key("autosize_water_heater"),
            "autosize flag must be consumed"
        );
    }

    #[test]
    fn wh_autosize_preserves_existing_volume() {
        // When HPXML provides TankVolume, the autosizer must NOT override it.
        let mut params = Map::new();
        params.insert("autosize_water_heater".to_string(), json!(true));
        params.insert("tank_volume_m3".to_string(), json!(0.1));
        let spec = EquipmentSpec {
            distribution_system_idref: None,
            name: "Gas Water Heater".to_string(),
            instance_name: None,
            fuel_type: FuelType::Gas,
            parameters: params,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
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
        };
        let mut specs = vec![spec];

        autosize_water_heater_capacities(&mut specs, Some(3.0), 10.0).unwrap();

        let result = &specs[0];
        let volume_m3 = result
            .parameters
            .get("tank_volume_m3")
            .and_then(|v| v.as_f64())
            .expect("volume must remain");

        assert!(
            (volume_m3 - 0.1).abs() < 1e-6,
            "explicit volume 0.1 m3 must not be overridden, got {volume_m3}"
        );
    }

    /// The conversion factor's one home is the physics constants: the
    /// autosize module imports `BTU_PER_HR_PER_W` from there and defines
    /// no local copy. The witness pins the value identity: the module's
    /// factor is the physics constant's number, so re-homing the import
    /// changes no number the sizing computes.
    #[test]
    fn btu_per_hr_per_w_is_the_physics_constant_not_a_local_copy() {
        assert_eq!(
            BTU_PER_HR_PER_W,
            hares_physics::constants::BTU_PER_HR_PER_W,
            "the autosize conversion factor is the physics constant's value"
        );
    }

    fn zone_with_area(
        key: &str,
        conditioning: hares_types::Conditioning,
        area_m2: f64,
    ) -> hares_input::hpxml::building::Zone {
        hares_input::hpxml::building::Zone {
            key: hares_types::ZoneKey::from(key),
            kind: hares_types::SpaceKind::Indoor,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            floor_area_m2: Some(area_m2),
            volume_m3: Some(area_m2 * 2.5),
            height_m: Some(2.5),
            hpxml_location: None,
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
        }
    }

    fn multi_zone_gain_building() -> Building {
        let mut building = minimal_building();
        building.conditioned_volume_m3 = 225.0;
        building.ceiling_height_m = 2.5;
        building.zones = vec![
            zone_with_area("living", hares_types::Conditioning::Conditioned, 60.0),
            zone_with_area("bedroom", hares_types::Conditioning::Conditioned, 30.0),
            zone_with_area("sunroom", hares_types::Conditioning::Unconditioned, 30.0),
        ];
        building
    }

    #[test]
    fn multi_zone_whole_building_gains_apportion_by_conditioned_floor_area() {
        assert!(multi_zone_gain_building().is_multi_zone());
        let building = multi_zone_gain_building();
        let ctx = fraction_ctx();
        let living = compute_zone_internal_gains(&ctx, &building, ZoneId(1)).unwrap();
        let bedroom = compute_zone_internal_gains(&ctx, &building, ZoneId(2)).unwrap();
        let whole_sensible = 2.0 * OCCUPANT_SENSIBLE_GAIN_W + 90.0 * 5.0;
        let whole_latent = 2.0 * OCCUPANT_LATENT_GAIN_W;
        assert!((living.0 - whole_sensible * 60.0 / 90.0).abs() < 1e-6);
        assert!((bedroom.0 - whole_sensible * 30.0 / 90.0).abs() < 1e-6);
        assert!((living.1 - whole_latent * 60.0 / 90.0).abs() < 1e-6);
        assert!((bedroom.1 - whole_latent * 30.0 / 90.0).abs() < 1e-6);
        assert!(
            (living.0 + bedroom.0 - whole_sensible).abs() < 1e-6
                && (living.1 + bedroom.1 - whole_latent).abs() < 1e-6,
            "apportioned zone gains must sum to the whole-building design gains, never duplicate them"
        );
        let sunroom = compute_zone_internal_gains(&ctx, &building, ZoneId(3));
        assert!(
            sunroom.is_err(),
            "an unconditioned zone must not receive design gains apportionment"
        );
    }

    #[test]
    fn multi_zone_mixed_manual_j_gain_presence_fails_closed() {
        let mut building = multi_zone_gain_building();
        let ctx = fraction_ctx();
        building.space_manual_j_inputs = vec![(
            hares_types::ZoneKey::from("living"),
            hares_input::hpxml::building::ManualJDesignInputs {
                sensible_w: Some(500.0),
                latent_w: Some(100.0),
                occupants: Some(2.0),
            },
        )];
        let err = compute_zone_internal_gains(&ctx, &building, ZoneId(1))
            .expect_err("mixed per-zone Manual J presence must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("Manual J") && message.contains("bedroom"),
            "the error must name the missing conditioned zone: {message}"
        );

        building.space_manual_j_inputs.push((
            hares_types::ZoneKey::from("bedroom"),
            hares_input::hpxml::building::ManualJDesignInputs {
                sensible_w: Some(300.0),
                latent_w: None,
                occupants: Some(1.0),
            },
        ));
        let err = compute_zone_internal_gains(&ctx, &building, ZoneId(1))
            .expect_err("incomplete per-zone Manual J fields must fail closed");
        assert!(
            err.to_string().contains("consistently"),
            "the error must explain the inconsistent fields: {err}"
        );
    }

    #[test]
    fn multi_zone_consistent_manual_j_gains_are_used_per_zone() {
        let mut building = multi_zone_gain_building();
        let ctx = fraction_ctx();
        building.space_manual_j_inputs = vec![
            (
                hares_types::ZoneKey::from("living"),
                hares_input::hpxml::building::ManualJDesignInputs {
                    sensible_w: Some(500.0),
                    latent_w: Some(100.0),
                    occupants: Some(2.0),
                },
            ),
            (
                hares_types::ZoneKey::from("bedroom"),
                hares_input::hpxml::building::ManualJDesignInputs {
                    sensible_w: Some(300.0),
                    latent_w: Some(50.0),
                    occupants: Some(1.0),
                },
            ),
        ];
        let living = compute_zone_internal_gains(&ctx, &building, ZoneId(1)).unwrap();
        let bedroom = compute_zone_internal_gains(&ctx, &building, ZoneId(2)).unwrap();
        assert!((living.0 - (500.0 + 2.0 * OCCUPANT_SENSIBLE_GAIN_W)).abs() < 1e-6);
        assert!((living.1 - (100.0 + 2.0 * OCCUPANT_LATENT_GAIN_W)).abs() < 1e-6);
        assert!((bedroom.0 - (300.0 + OCCUPANT_SENSIBLE_GAIN_W)).abs() < 1e-6);
        assert!((bedroom.1 - (50.0 + OCCUPANT_LATENT_GAIN_W)).abs() < 1e-6);
    }

    #[test]
    fn multi_zone_building_manual_j_inputs_apportion_by_conditioned_floor_area() {
        let mut building = multi_zone_gain_building();
        let ctx = fraction_ctx();
        building.building_manual_j_inputs = hares_input::hpxml::building::ManualJDesignInputs {
            sensible_w: Some(800.0),
            latent_w: Some(100.0),
            occupants: Some(3.0),
        };
        let living = compute_zone_internal_gains(&ctx, &building, ZoneId(1)).unwrap();
        let bedroom = compute_zone_internal_gains(&ctx, &building, ZoneId(2)).unwrap();
        let total_sensible = 800.0 + 3.0 * OCCUPANT_SENSIBLE_GAIN_W;
        let total_latent = 100.0 + 3.0 * OCCUPANT_LATENT_GAIN_W;
        assert!((living.0 - total_sensible * 60.0 / 90.0).abs() < 1e-6);
        assert!((bedroom.0 - total_sensible * 30.0 / 90.0).abs() < 1e-6);
        assert!((living.1 - total_latent * 60.0 / 90.0).abs() < 1e-6);
        assert!((bedroom.1 - total_latent * 30.0 / 90.0).abs() < 1e-6);

        building.building_manual_j_inputs.occupants = None;
        let err = compute_zone_internal_gains(&ctx, &building, ZoneId(1))
            .expect_err("partial whole-building Manual J inputs must fail closed");
        assert!(err.to_string().contains("consistently"));
    }

    #[test]
    fn multi_zone_autosize_resolution_reads_a_typed_zone_id() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = multi_zone_gain_building();
        let spec = typed_autosize_spec("Gas Furnace", "autosize_heating", json!({"zone_id": 2}));

        assert_eq!(
            resolve_autosize_zone_id(&spec, &building, &thermal).unwrap(),
            ZoneId(2)
        );
    }

    #[test]
    fn multi_zone_autosize_resolution_rejects_conflicting_numeric_zone_ids() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = multi_zone_gain_building();
        let mut spec =
            typed_autosize_spec("Gas Furnace", "autosize_heating", json!({"zone_id": 2}));
        spec.parameters.insert("zone_id".to_string(), json!(1));

        let err = resolve_autosize_zone_id(&spec, &building, &thermal)
            .expect_err("conflicting numeric bindings must fail closed");
        assert!(
            err.to_string().contains("conflicting zone bindings"),
            "the error names the conflict: {err}"
        );
    }

    #[test]
    fn multi_zone_autosize_resolution_rejects_a_key_that_conflicts_with_zone_id() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = multi_zone_gain_building();
        let mut spec =
            typed_autosize_spec("Gas Furnace", "autosize_heating", json!({"zone_id": 2}));
        spec.zone_key = Some(hares_types::ZoneKey::from("living"));
        spec.parameters.insert("zone_id".to_string(), json!(2));

        let err = resolve_autosize_zone_id(&spec, &building, &thermal)
            .expect_err("a zone key that conflicts with zone_id must fail closed");
        assert!(
            err.to_string().contains("conflicting zone bindings"),
            "the error names the conflict: {err}"
        );
    }

    #[test]
    fn multi_zone_design_setpoints_read_typed_daily_profiles() {
        let mut building = multi_zone_gain_building();
        building.heating_weekday_setpoints_c = Some(vec![21.1; 24]);
        building.cooling_weekday_setpoints_c = Some(vec![23.9; 24]);
        let source = |midnight: f64| {
            serde_json::to_value(hares_types::ScheduleSourceConfig::DailyProfile {
                weekday: [midnight; 24],
                weekend: [midnight; 24],
                month_multipliers: [1.0; 12],
                max_value: 1.0,
            })
            .expect("the setpoint profile serializes")
        };
        let spec = typed_autosize_spec(
            "Gas Furnace",
            "autosize_heating",
            json!({
                "zone_id": 1,
                "setpoint": {
                    "heating_setpoint_source": source(18.0),
                    "cooling_setpoint_source": source(22.0)
                }
            }),
        );
        let specs = [spec];
        let spec_zone_ids = [Some(ZoneId(1))];

        assert_eq!(
            resolve_zone_heating_setpoint_c(&building, ZoneId(1), &specs, &spec_zone_ids),
            18.0
        );
        assert_eq!(
            resolve_zone_cooling_setpoint_c(&building, ZoneId(1), &specs, &spec_zone_ids),
            22.0
        );
    }

    #[test]
    fn multi_zone_design_setpoints_use_each_specs_daily_profile() {
        let mut building = multi_zone_gain_building();
        building.heating_weekday_setpoints_c = Some(vec![21.1; 24]);
        building.cooling_weekday_setpoints_c = Some(vec![23.9; 24]);
        let profile = |midnight: f64| {
            serde_json::to_value(hares_types::ScheduleSourceConfig::DailyProfile {
                weekday: [midnight; 24],
                weekend: [midnight; 24],
                month_multipliers: [1.0; 12],
                max_value: 1.0,
            })
            .expect("the setpoint profile serializes")
        };
        let mut living = hvac_spec("Gas Furnace", FuelType::Gas, Map::new());
        living.zone_key = Some(hares_types::ZoneKey::from("living"));
        living
            .parameters
            .insert("heating_setpoint_source".to_string(), profile(18.0));
        living
            .parameters
            .insert("cooling_setpoint_source".to_string(), profile(22.0));
        let mut bedroom = hvac_spec("Gas Furnace", FuelType::Gas, Map::new());
        bedroom.zone_key = Some(hares_types::ZoneKey::from("bedroom"));
        bedroom
            .parameters
            .insert("heating_setpoint_source".to_string(), profile(24.0));
        bedroom
            .parameters
            .insert("cooling_setpoint_source".to_string(), profile(27.0));
        let specs = [living, bedroom];
        let spec_zone_ids = [Some(ZoneId(1)), Some(ZoneId(2))];

        assert_eq!(
            resolve_zone_heating_setpoint_c(&building, ZoneId(1), &specs, &spec_zone_ids),
            18.0
        );
        assert_eq!(
            resolve_zone_heating_setpoint_c(&building, ZoneId(2), &specs, &spec_zone_ids),
            24.0
        );
        assert_eq!(
            resolve_zone_cooling_setpoint_c(&building, ZoneId(1), &specs, &spec_zone_ids),
            22.0
        );
        assert_eq!(
            resolve_zone_cooling_setpoint_c(&building, ZoneId(2), &specs, &spec_zone_ids),
            27.0
        );
    }
    #[test]
    fn single_zone_design_gains_read_space_and_building_manual_j_inputs() {
        let ctx = fraction_ctx();
        let mut building = minimal_building();
        building.zones = vec![zone_with_area(
            "living",
            hares_types::Conditioning::Conditioned,
            100.0,
        )];
        assert!(!building.is_multi_zone());
        let space_inputs = hares_input::hpxml::building::ManualJDesignInputs {
            sensible_w: Some(500.0),
            latent_w: Some(100.0),
            occupants: Some(2.0),
        };
        building
            .space_manual_j_inputs
            .push((hares_types::ZoneKey::from("living"), space_inputs));
        let (sensible, latent) = compute_zone_internal_gains(&ctx, &building, ZoneId(1))
            .expect("single-zone space Manual J gains resolve");
        assert!((sensible - (500.0 + 2.0 * OCCUPANT_SENSIBLE_GAIN_W)).abs() < 1e-9);
        assert!((latent - (100.0 + 2.0 * OCCUPANT_LATENT_GAIN_W)).abs() < 1e-9);

        building.space_manual_j_inputs.clear();
        building.building_manual_j_inputs.sensible_w = Some(700.0);
        building.building_manual_j_inputs.latent_w = Some(150.0);
        building.building_manual_j_inputs.occupants = Some(3.0);
        let (sensible, latent) = compute_zone_internal_gains(&ctx, &building, ZoneId(1))
            .expect("single-zone building Manual J gains resolve");
        assert!((sensible - (700.0 + 3.0 * OCCUPANT_SENSIBLE_GAIN_W)).abs() < 1e-9);
        assert!((latent - (150.0 + 3.0 * OCCUPANT_LATENT_GAIN_W)).abs() < 1e-9);
    }

    #[test]
    fn single_zone_manual_j_gains_reach_cooling_capacity() {
        let env = one_zone_env(26.0, 35.0);
        let thermal = build_1r1c_solver(&env, 26.0);
        let mut building = minimal_building();
        building.building_manual_j_inputs = hares_input::hpxml::building::ManualJDesignInputs {
            sensible_w: Some(500.0),
            latent_w: Some(100.0),
            occupants: Some(0.0),
        };
        let ctx = AutosizeContext {
            design_conditions: Some(DesignConditions {
                heating_design_db_c: -15.0,
                cooling_design_db_c: 35.0,
            }),
            weather_lat: 39.74,
            weather_lon: -104.87,
            weather_elevation_m: 0.0,
            duct_params: DuctDseParams::default(),
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };
        let mut spec = hvac_spec("Air Conditioner", FuelType::Electric, Map::new());
        spec.parameters
            .insert("autosize_cooling".to_string(), json!(true));
        spec.parameters
            .insert("efficiency_seer".to_string(), json!(16.0));
        let mut specs = [spec];
        autosize_equipment_capacities(&mut specs, &thermal, &ctx, &building)
            .expect("the Manual J declaration reaches scalar cooling autosizing");

        let actual = specs[0]
            .parameters
            .get("cooling_capacity_w")
            .and_then(Value::as_f64)
            .expect("cooling capacity is assigned");
        let expected = thermal
            .autosize_design_day_cooling(
                ZONE,
                DEFAULT_COOLING_SETPOINT_C,
                35.0,
                denver_site(),
                500.0,
            )
            .expect("the expected design-day solve runs")
            .abs()
            * COOLING_OVERSIZE_FACTOR;
        assert!(
            (actual - expected).abs() <= expected * 1e-9,
            "the sized capacity must include the declared Manual J gains: actual={actual}, expected={expected}"
        );
    }

    #[test]
    fn design_zone_ids_include_explicitly_sized_hvac_specs() {
        let env = one_zone_env(20.0, 10.0);
        let thermal = build_1r1c_solver(&env, 20.0);
        let building = multi_zone_gain_building();
        let mut fixed_heat = hvac_spec("Gas Furnace", FuelType::Gas, Map::new());
        fixed_heat.zone_key = Some(hares_types::ZoneKey::from("living"));
        let mut fixed_cool = hvac_spec("Air Conditioner", FuelType::Electric, Map::new());
        fixed_cool.zone_key = Some(hares_types::ZoneKey::from("bedroom"));
        let mut water_heater = hvac_spec("Gas Water Heater", FuelType::Gas, Map::new());
        water_heater.zone_key = Some(hares_types::ZoneKey::from("living"));
        let specs = [fixed_heat, fixed_cool, water_heater];
        let ids = design_zone_ids_for(&specs, &building, &thermal).expect("bindings resolve");
        assert_eq!(
            ids,
            vec![Some(ZoneId(1)), Some(ZoneId(2)), None],
            "both explicitly bound HVAC specs supply their design zone regardless of autosize flags"
        );
    }

    fn multi_head_raw_spec(
        cooling_axis: Value,
        heating_axis: Value,
        design_cr: f64,
    ) -> EquipmentSpec {
        let mut params = Map::new();
        params.insert(
            "heads".to_string(),
            json!([
                {
                    "head_id": "h_bed",
                    "zone_key": "bedroom",
                    "rated_shr": 0.8,
                    "fan_power_w": 25.0,
                    "fraction_heat_load_served": 1.0,
                    "fraction_cool_load_served": 1.0
                },
                {
                    "head_id": "h_liv",
                    "zone_key": "living",
                    "rated_shr": 0.82,
                    "fan_power_w": 30.0,
                    "fraction_heat_load_served": 1.0,
                    "fraction_cool_load_served": 1.0
                }
            ]),
        );
        params.insert("cooling".to_string(), cooling_axis);
        params.insert("heating".to_string(), heating_axis);
        params.insert("piping_correction_factor_cooling".to_string(), json!(0.5));
        params.insert("piping_correction_factor_heating".to_string(), json!(0.6));
        params.insert("design_combination_ratio".to_string(), json!(design_cr));
        params.insert("autosize_cooling".to_string(), json!(true));
        params.insert("autosize_heating".to_string(), json!(true));
        let mut spec = hvac_spec("Multi Head Mini Split", FuelType::Electric, params);
        spec.instance_name = Some("MSHP-Autosize".to_string());
        spec.head_zone_keys = vec![
            hares_types::ZoneKey::from("bedroom"),
            hares_types::ZoneKey::from("living"),
        ];
        spec
    }

    fn two_zone_autosize_building() -> Building {
        let mut building = minimal_building();
        building.zones = vec![
            zone_with_area("bedroom", hares_types::Conditioning::Conditioned, 30.0),
            zone_with_area("living", hares_types::Conditioning::Conditioned, 40.0),
        ];
        building
    }

    #[test]
    fn multi_head_autosize_sizes_heads_from_zone_loads_and_outdoor_from_terminal_sum() {
        let curves = json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }]
        });
        let cooling = json!({
            "model": "multispeed_stages",
            "stage_capacity_ratios": [0.25, 0.5, 0.75, 1.0],
            "stage_eirs": [0.3, 0.32, 0.34, 0.36],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.25,
            "curves": curves.clone()
        });
        let heating = json!({
            "model": "multispeed_stages",
            "stage_capacity_ratios": [0.3, 0.5, 0.75, 1.0],
            "stage_eirs": [0.5, 0.52, 0.54, 0.56],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.22
        });
        let mut spec = multi_head_raw_spec(cooling, heating, 0.8);
        let building = two_zone_autosize_building();
        let heating_loads = [(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)];
        let cooling_loads = [(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)];
        autosize_multi_head_spec(
            &mut spec,
            &building,
            &heating_loads,
            &cooling_loads,
            &fraction_ctx(),
        )
        .expect("the composite autosizes");

        let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
            .typed_config
            .as_ref()
            .expect("typed config rebuilt")
            .payload
        else {
            panic!("typed payload");
        };
        let config: hares_equipment::MultiHeadMiniSplitConfig =
            serde_json::from_value(data.clone()).expect("typed config deserializes");
        assert_eq!(config.heads[0].head_id, "h_bed");
        assert!((config.heads[0].heating_capacity_w - 1250.0).abs() < 1e-9);
        assert!((config.heads[0].cooling_capacity_w - 1725.0).abs() < 1e-9);
        assert!((config.heads[1].heating_capacity_w - 2500.0).abs() < 1e-9);
        assert!((config.heads[1].cooling_capacity_w - 2875.0).abs() < 1e-9);
        assert!(config.autosize_cooling && config.autosize_heating);
        let hares_equipment::OutdoorPerformanceModel::MultispeedStages(stages) = &config.cooling
        else {
            panic!("cooling stages");
        };
        assert!((stages.stage_capacities_w.last().copied().unwrap() - 5750.0).abs() < 1e-9);
        for (capacity, ratio) in stages.stage_capacities_w.iter().zip([0.25, 0.5, 0.75, 1.0]) {
            assert!((capacity / 5750.0 - ratio).abs() < 1e-12);
        }
        assert_eq!(stages.stage_eirs, vec![0.3, 0.32, 0.34, 0.36]);
        assert_eq!(
            stages.speed_control_mode,
            hares_equipment::hvac::SpeedControlMode::MultiSpeedInterpolated
        );
        assert_eq!(stages.plf_cd.to_bits(), 0.25_f64.to_bits());
        assert_eq!(
            serde_json::to_value(stages.curves.as_ref().expect("curves preserved")).unwrap(),
            curves,
            "resolved curves survive the autosize rebuild bitwise"
        );
        let hares_equipment::OutdoorPerformanceModel::MultispeedStages(heating_stages) =
            &config.heating
        else {
            panic!("heating stages");
        };
        assert!(
            (heating_stages.stage_capacities_w.last().copied().unwrap() - 4687.5).abs() < 1e-9,
            "outdoor heating capacity is sum(head rated)/CR_design and never divided by piping"
        );
        assert_eq!(heating_stages.stage_eirs, vec![0.5, 0.52, 0.54, 0.56]);
        assert_eq!(heating_stages.plf_cd.to_bits(), 0.22_f64.to_bits());
    }

    #[test]
    fn multi_head_autosize_preserves_explicit_vrf_curve_axes() {
        let cooling = json!({
            "model": "vrf_sys_curve",
            "rated_capacity_w": 8000.0,
            "rated_eir": 0.31,
            "cap_ft": [0.98, 0.001, 0.0001, 0.002, -0.0001, 0.0],
            "eir_ft": [1.01, -0.001, 0.0002, 0.001, 0.0001, 0.0],
            "eir_fplr_low": [0.8, 0.2, 0.0, 0.0],
            "plf_fplr": [0.85, 0.15, 0.0],
            "min_plr": 0.2
        });
        let heating = json!({
            "model": "vrf_sys_curve",
            "rated_capacity_w": 7000.0,
            "rated_eir": 0.41,
            "eir_fplr_high": [0.9, 0.1, 0.0, 0.0],
            "outdoor_temp_boundary_c": 30.0,
            "cap_ft_high": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft_high": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        });
        let mut cooling_fields = cooling.clone();
        cooling_fields
            .as_object_mut()
            .expect("cooling object")
            .remove("model");
        let mut heating_fields = heating.clone();
        heating_fields
            .as_object_mut()
            .expect("heating object")
            .remove("model");
        let expected_cooling: hares_equipment::VrfSysCurveAxisConfig =
            serde_json::from_value(cooling_fields).expect("cooling test axis");
        let expected_heating: hares_equipment::VrfSysCurveAxisConfig =
            serde_json::from_value(heating_fields).expect("heating test axis");
        let mut spec = multi_head_raw_spec(cooling, heating, 1.0);

        autosize_multi_head_spec(
            &mut spec,
            &two_zone_autosize_building(),
            &[(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)],
            &[(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)],
            &fraction_ctx(),
        )
        .expect("head autosizing preserves the explicit VRF axes");

        let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
            .typed_config
            .as_ref()
            .expect("typed config rebuilt")
            .payload
        else {
            panic!("typed payload");
        };
        let config: hares_equipment::MultiHeadMiniSplitConfig =
            serde_json::from_value(data.clone()).expect("typed config deserializes");
        let hares_equipment::OutdoorPerformanceModel::VrfSysCurve(cooling) = &config.cooling else {
            panic!("cooling VRF axis");
        };
        let hares_equipment::OutdoorPerformanceModel::VrfSysCurve(heating) = &config.heating else {
            panic!("heating VRF axis");
        };
        assert_eq!(cooling, &expected_cooling);
        assert_eq!(heating, &expected_heating);
    }

    #[test]
    fn multi_head_autosize_rejects_post_final_combination_ratio_outside_envelope() {
        let cooling = json!({
            "model": "multispeed_stages",
            "stage_capacities_w": [100.0, 150.0, 200.0, 300.0],
            "stage_eirs": [0.3, 0.32, 0.34, 0.36],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.25
        });
        let heating = json!({
            "model": "multispeed_stages",
            "stage_capacities_w": [110.0, 160.0, 210.0, 310.0],
            "stage_eirs": [0.5, 0.52, 0.54, 0.56],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.22
        });
        let mut spec = multi_head_raw_spec(cooling, heating, 1.0);
        let building = two_zone_autosize_building();
        let heating_loads = [(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)];
        let cooling_loads = [(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)];
        let err = autosize_multi_head_spec(
            &mut spec,
            &building,
            &heating_loads,
            &cooling_loads,
            &fraction_ctx(),
        )
        .expect_err("an out-of-envelope post-final CR fails closed");
        let message = err.to_string();
        assert!(
            message.contains("combination ratio") && message.contains("outside the supported"),
            "got: {message}"
        );
    }

    fn autosize_stage_axes() -> (Value, Value) {
        let cooling = json!({
            "model": "multispeed_stages",
            "stage_capacity_ratios": [0.25, 0.5, 0.75, 1.0],
            "stage_eirs": [0.3, 0.32, 0.34, 0.36],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.25
        });
        let heating = json!({
            "model": "multispeed_stages",
            "stage_capacity_ratios": [0.3, 0.5, 0.75, 1.0],
            "stage_eirs": [0.5, 0.52, 0.54, 0.56],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.22
        });
        (cooling, heating)
    }

    #[test]
    fn multi_head_autosize_applies_parent_limits_to_outdoor_capacity_not_each_head() {
        let (cooling, heating) = autosize_stage_axes();
        let mut spec = multi_head_raw_spec(cooling, heating, 0.8);
        spec.parameters
            .insert("autosize_cooling_max_w".to_string(), json!(5000.0));
        spec.parameters
            .insert("autosize_heating_min_w".to_string(), json!(6000.0));
        autosize_multi_head_spec(
            &mut spec,
            &two_zone_autosize_building(),
            &[(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)],
            &[(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)],
            &fraction_ctx(),
        )
        .expect("the composite autosizes within the outdoor limits");
        let hares_equipment::ConfigPayload::Typed { data, .. } = &spec
            .typed_config
            .as_ref()
            .expect("typed config rebuilt")
            .payload
        else {
            panic!("typed payload");
        };
        let config: hares_equipment::MultiHeadMiniSplitConfig =
            serde_json::from_value(data.clone()).expect("typed config deserializes");
        assert!((config.heads[0].cooling_capacity_w - 1725.0).abs() < 1e-9);
        assert!((config.heads[1].cooling_capacity_w - 2875.0).abs() < 1e-9);
        assert!((config.heads[0].heating_capacity_w - 1250.0).abs() < 1e-9);
        assert!((config.heads[1].heating_capacity_w - 2500.0).abs() < 1e-9);
        let hares_equipment::OutdoorPerformanceModel::MultispeedStages(cooling) = &config.cooling
        else {
            panic!("cooling stages");
        };
        assert!(
            (cooling.stage_capacities_w.last().copied().unwrap() - 5000.0).abs() < 1e-9,
            "the cooling max limit clamps the outdoor terminal capacity once"
        );
        let hares_equipment::OutdoorPerformanceModel::MultispeedStages(heating) = &config.heating
        else {
            panic!("heating stages");
        };
        assert!(
            (heating.stage_capacities_w.last().copied().unwrap() - 6000.0).abs() < 1e-9,
            "the heating min limit raises the outdoor terminal capacity once"
        );
    }

    #[test]
    fn multi_head_autosize_rejects_outdoor_limits_that_force_an_impossible_ratio() {
        let (cooling, heating) = autosize_stage_axes();
        let mut spec = multi_head_raw_spec(cooling, heating, 0.8);
        spec.parameters
            .insert("autosize_cooling_max_w".to_string(), json!(1500.0));
        let err = autosize_multi_head_spec(
            &mut spec,
            &two_zone_autosize_building(),
            &[(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)],
            &[(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)],
            &fraction_ctx(),
        )
        .expect_err("a limit that forces CR outside the envelope fails closed");
        assert!(err.to_string().contains("combination ratio"), "{err}");
    }

    #[test]
    fn multi_head_autosize_rejects_parent_limits_with_explicit_outdoor_and_pending_heads() {
        let cooling = json!({
            "model": "multispeed_stages",
            "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
            "stage_eirs": [0.3, 0.32, 0.34, 0.36],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.25
        });
        let heating = json!({
            "model": "multispeed_stages",
            "stage_capacities_w": [2000.0, 4000.0, 6000.0, 8000.0],
            "stage_eirs": [0.5, 0.52, 0.54, 0.56],
            "speed_control_mode": "MultiSpeedInterpolated",
            "plf_cd": 0.22
        });
        let mut spec = multi_head_raw_spec(cooling, heating, 1.0);
        spec.parameters
            .insert("autosize_cooling_max_w".to_string(), json!(5000.0));
        let err = autosize_multi_head_spec(
            &mut spec,
            &two_zone_autosize_building(),
            &[(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)],
            &[(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)],
            &fraction_ctx(),
        )
        .expect_err("mixed explicit outdoor and pending heads with limits fails closed");
        assert!(err.to_string().contains("explicit outdoor"), "{err}");
    }

    #[test]
    fn multi_head_autosize_rejects_non_positive_or_inverted_parent_limits() {
        let (cooling, heating) = autosize_stage_axes();
        for (min_key, max_key, min, max) in [
            (
                "autosize_cooling_min_w",
                "autosize_cooling_max_w",
                6000.0,
                5000.0,
            ),
            (
                "autosize_heating_min_w",
                "autosize_heating_max_w",
                -1.0,
                5000.0,
            ),
        ] {
            let mut spec = multi_head_raw_spec(cooling.clone(), heating.clone(), 1.0);
            spec.parameters.insert(min_key.to_string(), json!(min));
            spec.parameters.insert(max_key.to_string(), json!(max));
            let err = autosize_multi_head_spec(
                &mut spec,
                &two_zone_autosize_building(),
                &[(ZoneId(1), 1000.0), (ZoneId(2), 2000.0)],
                &[(ZoneId(1), 1500.0), (ZoneId(2), 2500.0)],
                &fraction_ctx(),
            )
            .expect_err("invalid parent limits fail closed");
            assert!(err.to_string().contains("autosize"), "{err}");
        }
    }
}
