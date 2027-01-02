//! Pre-build dwelling state: the builder resolves equipment once and the
//! frozen blueprint builds dwellings that share its parsed inputs.

use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Datelike, Duration, FixedOffset};
use hares_equipment::Equipment;
use hares_input::hpxml::ElectricPanel;
use hares_input::{
    EquipmentSpec, HvacStageTable, InputRecords, InputSource, ParsedInputs, SiteLocation,
    WeatherDstDates, WeatherInput, epw::DesignConditions, hpxml::resolve_equipment,
    resolve_dx_spec_with_defaults, site_location::resolve_site_location,
};
use hares_output::Catalogue;
use hares_types::{DstWindow, ElectricalService, EndUse, HaresError, ServicePhase, Warning};

use super::solver_builder::{
    WeatherAverages, compute_external_weather_averages, compute_weather_averages,
};
use crate::clock::DstRule;
use crate::derive_dwelling_rng_scenario;
use crate::dwelling::{DwellingConfig, DwellingSettings, WarningLog};
use crate::environment::effective_overhang;
use crate::resolved::ResolvedModel;

/// A host-equipment factory: invoked once per assembly to produce a fresh,
/// uninitialized equipment, so no assembled dwelling aliases another's
/// mutable host state. PyO3-free: the host binding supplies a closure that
/// constructs its adapter.
pub type CustomEquipmentFactory =
    Arc<dyn Fn() -> Result<Box<dyn Equipment>, HaresError> + Send + Sync>;

/// The dwelling's pre-build state, immutable and shared as
/// `Arc<DwellingBlueprint>`: the parsed-input handles (one parse per
/// unique input, shared with every other blueprint built from them), the
/// resolved site, the resampled weather and schedule, the resolved
/// equipment, and the derived run constants. Every
/// [`build`](DwellingBlueprint::build) clones the rng and the equipment
/// specs and shares the rest.
pub struct DwellingBlueprint {
    pub(super) inputs: ParsedInputs,
    pub(super) settings: DwellingSettings,
    pub(super) building: Arc<hares_input::Building>,
    /// The electrical service this blueprint's dwellings start with, resolved
    /// once during blueprint construction: an explicit config service wins
    /// wholesale, otherwise a single HPXML service panel supplies its ampacity
    /// and topology.
    pub(super) electrical_service: ElectricalService,
    pub(super) resampled_weather: Option<Arc<hares_input::ResampledWeather>>,
    pub(super) resampled_schedule: Arc<hares_input::ScheduleTimeSeries>,
    pub(super) weather_avgs: WeatherAverages,
    /// Daily weather history for Kiva ground-domain initialization, derived
    /// once from the parsed source weather series with its annual calendar and
    /// start-day mapping.
    pub(super) daily_weather_history: super::solver_builder::DailyWeatherHistory,
    pub(super) design_conditions: Option<DesignConditions>,
    pub(super) site_location: SiteLocation,
    pub(super) equipment_specs: Vec<EquipmentSpec>,
    /// The host-equipment factories registered before the freeze, in
    /// registration order: each is invoked once per assembly to produce a
    /// fresh, uninitialized equipment. Shared by `Arc` so every clone and
    /// `refrozen()` carries the same factories.
    pub(super) custom_equipment_factories: Vec<CustomEquipmentFactory>,
    /// Warnings raised while building the blueprint, in the order they are
    /// reported: the HPXML parse warnings first, then the climate zone
    /// resolution's, then any electrical-panel ambiguity warning, then the
    /// equipment resolution warnings. The dwelling build moves these into its
    /// warning log before the schedule-injection warnings and each equipment's
    /// `init` warnings.
    pub(super) equipment_warnings: Vec<Warning>,
    pub(super) local_start: DateTime<FixedOffset>,
    pub(super) init_chrono: Duration,
    pub(super) time_res: std::time::Duration,
    pub(super) dst_rule: DstRule,
    pub(super) rng: rand_chacha::ChaCha8Rng,
    /// Whether a `DwellingBlueprintBuilder` mutator changed the parsed
    /// equipment before this blueprint froze: a run built from it is not
    /// the inputs' resolution a replay would rebuild, so the dwelling
    /// records `ReplayBlocker::BlueprintEdited` for it.
    pub(super) blueprint_edited: bool,
    /// The residual-attribution study's experimental interior-LWR method,
    /// named at the builder by the study's explicit construction path and
    /// frozen into the blueprint. The production construction never sets
    /// it off StarMesh (the solver-builder's constant): the field exists
    /// behind the `experimental-scriptf` feature alone, is reachable from
    /// no config field, schema surface or TOML key, and its runs are
    /// experiment-only.
    #[cfg(feature = "experimental-scriptf")]
    pub(super) experimental_interior_lwr_method: hares_envelope::InteriorLwrMethod,
    /// The optional canonical multi-zone manifest applied to the building.
    pub(super) zone_manifest: Option<Arc<hares_input::ZoneManifest>>,
    /// The input records of the files the config's parse read: the HPXML,
    /// the schedule when it is a file, the weather with its resolved
    /// format, and the defaults digest. `None` for the synthetic TOML
    /// dwellings: that path reads the TOML, recorded nowhere in the
    /// records, and the absence discloses that.
    pub(super) input_records: Option<InputRecords>,
}

/// The composition-resolved stage table of the DX equipment named `name`
/// among `specs`, or `None` when no such equipment exists or it is not a DX
/// unit the composition-time resolver owns. `name` matches the display name
/// (the instance name when set, the canonical name otherwise).
fn hvac_stage_table_for(specs: &[EquipmentSpec], name: &str) -> Option<HvacStageTable> {
    let spec = specs
        .iter()
        .find(|spec| spec.instance_name.as_deref().unwrap_or(&spec.name) == name)?;
    HvacStageTable::from_spec(spec).ok().flatten()
}

/// The resolved multi-head stage summary of the `Multi Head Mini Split`
/// equipment named `name` among `specs`, or `None` for any other class.
fn multi_head_stage_table_for(
    specs: &[EquipmentSpec],
    name: &str,
) -> Option<hares_equipment::MultiHeadStageTable> {
    let spec = specs
        .iter()
        .find(|spec| spec.instance_name.as_deref().unwrap_or(&spec.name) == name)?;
    hares_input::multi_head_stage_table_from_spec(spec)
        .ok()
        .flatten()
}

/// Resolves the dwelling's electrical service from wholesale precedence: an
/// explicit configured service wins without merging any HPXML panel field,
/// otherwise a single HPXML service panel supplies its ampacity (and 120 V
/// single-phase topology when declared), with `busbar_rating_a` always left
/// unset because HPXML declares no busbar rating. An absent panel set is the
/// North American split-phase default; multiple panels are ambiguous, warn,
/// and leave the main breaker unset.
fn resolve_electrical_service(
    configured: Option<ElectricalService>,
    panels: &[ElectricPanel],
) -> (ElectricalService, Option<Warning>) {
    if let Some(service) = configured {
        return (service, None);
    }
    match panels {
        [] => (ElectricalService::north_america_split_phase(), None),
        [panel] => {
            let mut service = ElectricalService::north_america_split_phase();
            if panel.voltage_v == Some(120.0) {
                service.phase = ServicePhase::SinglePhase;
                service.line_to_line_v = None;
            }
            service.main_breaker_a = panel.max_current_rating_a;
            service.busbar_rating_a = None;
            (service, None)
        }
        _ => {
            let ids: Vec<String> = panels
                .iter()
                .enumerate()
                .map(|(index, panel)| {
                    panel
                        .system_id
                        .clone()
                        .unwrap_or_else(|| format!("panel {}", index + 1))
                })
                .collect();
            let warning = Warning::new(
                "hpxml",
                format!(
                    "building declares {} electric service panels ({}); the service panel \
                     ampacity is ambiguous, so main_breaker_a is left unset; declare the \
                     electrical service in [simulation.grid] to choose deliberately",
                    panels.len(),
                    ids.join(", "),
                ),
            );
            (
                ElectricalService::north_america_split_phase(),
                Some(warning),
            )
        }
    }
}

/// Indices of the equipment specs a manifest binding names: by HPXML
/// `SystemIdentifier` first (a heat pump's heater and cooler share one), else
/// by effective instance name or class name.
fn matching_equipment_indices(specs: &[EquipmentSpec], equipment: &str) -> Vec<usize> {
    let by_system: Vec<usize> = specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.system_id.as_deref() == Some(equipment))
        .map(|(idx, _)| idx)
        .collect();
    if !by_system.is_empty() {
        return by_system;
    }
    let exact: Vec<usize> = specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.effective_instance_name() == equipment || spec.name == equipment)
        .map(|(idx, _)| idx)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let normalize = |name: &str| -> String {
        name.chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    };
    let wanted = normalize(equipment);
    let wanted = if wanted == "plugloads" {
        "mels".to_string()
    } else {
        wanted
    };
    specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| {
            normalize(spec.effective_instance_name()) == wanted || normalize(&spec.name) == wanted
        })
        .map(|(idx, _)| idx)
        .collect()
}

/// Bind equipment named by a manifest's `hvac_bindings` and `zone_loads`
/// sections, materializing explicit per-zone bindings on the specs.
fn apply_manifest_equipment_bindings(
    manifest: Option<&hares_input::ZoneManifest>,
    building: &hares_input::Building,
    specs: &mut Vec<EquipmentSpec>,
    hpxml_spec_count: usize,
) -> Result<(), HaresError> {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    let zone_index =
        |key: &hares_types::ZoneKey| -> Result<(u16, hares_types::ZoneKey), HaresError> {
            let idx = building.zone_index_by_key(key).ok_or_else(|| {
                HaresError::Dwelling(format!("zone manifest references unknown zone '{}'", key))
            })?;
            let id = u16::try_from(idx + 1).map_err(|_| {
                HaresError::Dwelling(format!("zone '{}' id exceeds the u16 zone range", key))
            })?;
            Ok((id, building.zones[idx].key.clone()))
        };

    let mut bound_specs = std::collections::BTreeSet::new();
    let mut hvac_bound_specs = std::collections::BTreeSet::new();
    for binding in &manifest.hvac_bindings {
        let (zone_id, zone_key) = zone_index(&binding.zone_key)?;
        let indices = matching_equipment_indices(specs, &binding.equipment);
        if indices.is_empty() {
            return Err(HaresError::Dwelling(format!(
                "hvac_bindings entry '{}' matches no resolved equipment (known: {})",
                binding.equipment,
                specs
                    .iter()
                    .map(|spec| spec.effective_instance_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        let shared_system_id = indices.len() > 1
            && indices
                .iter()
                .all(|&idx| specs[idx].system_id.as_deref() == Some(binding.equipment.as_str()));
        if indices.len() > 1 && !shared_system_id {
            return Err(HaresError::Dwelling(format!(
                "hvac_bindings entry '{}' is ambiguous: it matches multiple resolved equipment instances; name one SystemIdentifier or instance name",
                binding.equipment
            )));
        }
        if indices
            .iter()
            .any(|&idx| hares_input::hpxml::is_multi_head_mini_split(&specs[idx].name))
        {
            return Err(HaresError::Dwelling(format!(
                "hvac_bindings entry '{}' cannot bind a Multi Head Mini Split; declare its head zones in [[mini_split_systems]]",
                binding.equipment
            )));
        }
        for idx in indices {
            if !bound_specs.insert(idx) {
                return Err(HaresError::Dwelling(format!(
                    "hvac_bindings entry '{}' duplicates a binding for resolved equipment '{}'",
                    binding.equipment,
                    specs[idx].effective_instance_name()
                )));
            }
            bind_spec_zone(&mut specs[idx], zone_id, &zone_key)?;
            hvac_bound_specs.insert(idx);
            hares_input::hpxml::apply_zone_hvac_control_profile(building, &mut specs[idx])
                .map_err(|err| HaresError::Io(err.to_string()))?;
            if hares_input::hpxml::is_hvac_setpoint_equipment(&specs[idx].name) {
                let zone = manifest.zone(&binding.zone_key);
                let heating = binding
                    .heating_setpoint_c
                    .or_else(|| zone.and_then(hares_input::ZoneManifest::zone_heating_setpoint_c));
                let cooling = binding
                    .cooling_setpoint_c
                    .or_else(|| zone.and_then(hares_input::ZoneManifest::zone_cooling_setpoint_c));
                apply_hvac_setpoint_overrides(&mut specs[idx], heating, cooling)?;
            } else if binding.heating_setpoint_c.is_some() || binding.cooling_setpoint_c.is_some() {
                return Err(HaresError::Dwelling(format!(
                    "hvac_bindings entry '{}' declares setpoints for non-HVAC equipment '{}'",
                    binding.equipment,
                    specs[idx].effective_instance_name()
                )));
            }
        }
    }
    for binding in &manifest.zone_loads {
        let (zone_id, zone_key) = zone_index(&binding.zone_key)?;
        let indices = matching_equipment_indices(specs, &binding.load);
        if indices.is_empty() {
            return Err(HaresError::Dwelling(format!(
                "zone_loads entry '{}' matches no resolved equipment",
                binding.load
            )));
        }
        if indices.len() > 1 {
            return Err(HaresError::Dwelling(format!(
                "zone_loads entry '{}' is ambiguous: it matches multiple resolved equipment instances; name one SystemIdentifier or instance name",
                binding.load
            )));
        }
        for idx in indices {
            if !bound_specs.insert(idx) {
                return Err(HaresError::Dwelling(format!(
                    "zone_loads entry '{}' duplicates a binding for resolved equipment '{}'",
                    binding.load,
                    specs[idx].effective_instance_name()
                )));
            }
            bind_spec_zone(&mut specs[idx], zone_id, &zone_key)?;
            hares_input::hpxml::apply_zone_hvac_control_profile(building, &mut specs[idx])
                .map_err(|err| HaresError::Io(err.to_string()))?;
        }
    }
    // Apply manifest zone setpoint defaults to HVAC specs resolved without an
    // explicit manifest binding. Explicit binding setpoints already override
    // the zone defaults and must not be overwritten here.
    for (idx, spec) in specs.iter_mut().enumerate() {
        if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
            if idx < hpxml_spec_count {
                apply_manifest_zone_defaults_to_hpxml_composite(manifest, spec)?;
            }
            continue;
        }
        if hvac_bound_specs.contains(&idx)
            || !hares_input::hpxml::is_hvac_setpoint_equipment(&spec.name)
        {
            continue;
        }
        let Some(zone_key) = spec.zone_key.clone() else {
            continue;
        };
        let Some(zone) = manifest.zone(&zone_key) else {
            continue;
        };
        let heating = hares_input::ZoneManifest::zone_heating_setpoint_c(zone);
        let cooling = hares_input::ZoneManifest::zone_cooling_setpoint_c(zone);
        if heating.is_some() || cooling.is_some() {
            apply_hvac_setpoint_overrides(spec, heating, cooling)?;
        }
    }
    if manifest.apportion_by_floor_area && building.is_multi_zone() {
        apportion_unbound_zone_loads(manifest, building, specs)?;
    }
    Ok(())
}

/// Materialize explicit per-zone zone-heat load bindings by splitting each
/// unbound whole-building load across the manifest's indoor zones in
/// proportion to floor area. Each resulting equipment instance serves exactly
/// one zone and carries its scaled annual energy or power.
fn apportion_unbound_zone_loads(
    manifest: &hares_input::ZoneManifest,
    building: &hares_input::Building,
    specs: &mut Vec<EquipmentSpec>,
) -> Result<(), HaresError> {
    let zones: Vec<(hares_types::ZoneKey, u16, f64)> = manifest
        .zones
        .iter()
        .filter(|zone| zone.kind == hares_types::SpaceKind::Indoor)
        .map(|zone| {
            let area = zone.floor_area_m2.ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "apportion_by_floor_area requires floor_area_m2 on zone '{}'",
                    zone.key
                ))
            })?;
            let idx = building.zone_index_by_key(&zone.key).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "apportion_by_floor_area references unknown zone '{}'",
                    zone.key
                ))
            })?;
            let id = u16::try_from(idx + 1)
                .map_err(|_| HaresError::Dwelling(format!("zone '{}' id overflow", zone.key)))?;
            Ok((zone.key.clone(), id, area))
        })
        .collect::<Result<Vec<_>, HaresError>>()?;
    if zones.is_empty() {
        return Ok(());
    }
    let total_area: f64 = zones.iter().map(|(_, _, area)| *area).sum();
    if !total_area.is_finite() || total_area <= 0.0 {
        return Err(HaresError::Dwelling(
            "apportion_by_floor_area requires positive indoor floor area".to_string(),
        ));
    }
    let shares: Vec<f64> = zones.iter().map(|(_, _, area)| area / total_area).collect();

    let mut additions: Vec<EquipmentSpec> = Vec::new();
    for spec in specs.iter_mut() {
        if spec.zone_key.is_some()
            || has_effective_zone_id(spec)
            || spec.typed_config.is_some()
            || matches!(spec.name.as_str(), "Occupancy" | "Ventilation Fan")
            || !spec_allows_zone_apportionment(spec)
        {
            continue;
        }
        // Scale the original for the first zone and clone it for the rest.
        let base = spec.clone();
        scale_spec_energy(spec, shares[0]);
        bind_spec_zone(spec, zones[0].1, &zones[0].0)?;
        for ((zone_key, zone_id, _), &share) in zones.iter().zip(shares.iter()).skip(1) {
            if share <= 0.0 {
                continue;
            }
            let mut clone = base.clone();
            scale_spec_energy(&mut clone, share);
            clone.system_id = None;
            clone.instance_name =
                Some(format!("{} [{}]", base.effective_instance_name(), zone_key));
            bind_spec_zone(&mut clone, *zone_id, zone_key)?;
            additions.push(clone);
        }
    }
    specs.extend(additions);
    // A single-instance zone-sited appliance (water heater, dehumidifier,
    // ventilation fan) cannot be split across zones; bind it explicitly to
    // the manifest's conditioned host zone so manifest ordering cannot move
    // it into a floating room.
    for spec in specs.iter_mut() {
        if spec.zone_key.is_some() || has_effective_zone_id(spec) {
            continue;
        }
        let name = spec.name.to_ascii_lowercase();
        if spec.typed_config.is_some()
            && (name.contains("water heater")
                || name.contains("dehumidifier")
                || name.contains("ventilation"))
        {
            let host_key = manifest.conditioned_host_key().ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "apportion_by_floor_area: equipment '{}' needs an explicit zone binding because the manifest declares no conditioned host zone",
                    spec.effective_instance_name()
                ))
            })?;
            let host = zones
                .iter()
                .find(|(key, _, _)| key == host_key)
                .ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "apportion_by_floor_area: conditioned host zone '{}' has no indoor floor area",
                        host_key
                    ))
                })?;
            bind_spec_zone(spec, host.1, &host.0)?;
        }
    }
    Ok(())
}

/// Whether a spec is a zone-heat load that the opt-in area expansion may
/// split across zones: a raw load carrying a schedulable annual energy or
/// power field, excluding thermal equipment and outside-unit classes.
fn spec_allows_zone_apportionment(spec: &EquipmentSpec) -> bool {
    let name = spec.name.to_ascii_lowercase();
    if name.contains("heating")
        || name.contains("cooling")
        || name.contains("hvac")
        || name.contains("water heater")
        || name.contains("boiler")
        || name.contains("furnace")
        || name.contains("baseboard")
        || name.contains("dehumidifier")
        || name.contains("ventilation")
        || name.starts_with("pv")
        || name.contains("battery")
        || name.contains("generator")
        || name.contains("electric vehicle")
        || name.contains("exterior")
        || name.contains("outdoor")
    {
        return false;
    }
    spec.parameters.keys().any(|key| {
        matches!(
            key.as_str(),
            "annual_electric_j" | "annual_gas_j" | "max_electric_power_w"
        )
    })
}

/// Whether a spec already carries a usable numeric zone binding.
fn has_effective_zone_id(spec: &EquipmentSpec) -> bool {
    spec.parameters
        .get("zone_id")
        .and_then(serde_json::Value::as_f64)
        .is_some_and(|value| value.is_finite() && value >= 1.0)
}

/// Scale a load instance's annual energy and explicit power fields by one
/// floor-area share.
fn scale_spec_energy(spec: &mut EquipmentSpec, share: f64) {
    for key in [
        "annual_electric_j",
        "annual_gas_j",
        "max_electric_power_w",
        "max_gas_power_w",
    ] {
        if let Some(value) = spec.parameters.get(key).and_then(serde_json::Value::as_f64) {
            spec.parameters
                .insert(key.to_string(), serde_json::json!(value * share));
        }
    }
}

/// Set one spec's explicit zone binding on the parameter bag and typed
/// payload, failing closed when the binding cannot land.
pub(super) fn bind_spec_zone(
    spec: &mut EquipmentSpec,
    zone_id: u16,
    zone_key: &hares_types::ZoneKey,
) -> Result<(), HaresError> {
    if hares_input::hpxml::is_multi_head_mini_split(&spec.name) {
        return Err(HaresError::Equipment(format!(
            "equipment '{}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id",
            spec.effective_instance_name()
        )));
    }
    if !spec.head_zone_keys.is_empty() {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': head_zone_keys is only supported on Multi Head Mini Split equipment",
            spec.effective_instance_name()
        )));
    }
    spec.zone_key = Some(zone_key.clone());
    spec.parameters
        .insert("zone_id".to_string(), serde_json::json!(zone_id));
    if let Some(typed) = &mut spec.typed_config
        && let hares_equipment::ConfigPayload::Typed {
            type_name,
            data: serde_json::Value::Object(map),
            ..
        } = &mut typed.payload
    {
        let mut candidate = map.clone();
        candidate.insert("zone_id".to_string(), serde_json::json!(zone_id));
        match hares_equipment::validate_typed_payload(
            type_name,
            &serde_json::Value::Object(candidate.clone()),
        ) {
            Ok(()) => *map = candidate,
            Err(message) if message.contains("unknown field `zone_id`") => {
                // The typed schema has no zone_id field; the raw parameter
                // bag carries the binding for such classes.
            }
            Err(message) => {
                return Err(HaresError::Equipment(format!(
                    "equipment '{}': its typed config rejected the zone binding: {message}",
                    spec.effective_instance_name()
                )));
            }
        }
    }
    Ok(())
}

/// Apply manifest zone setpoint defaults to every head of an HPXML-declared
/// multi-head composite spec. Manifest-declared composites resolve their own
/// per-head precedence during materialization and are not routed here.
fn apply_manifest_zone_defaults_to_hpxml_composite(
    manifest: &hares_input::ZoneManifest,
    spec: &mut EquipmentSpec,
) -> Result<(), HaresError> {
    let updates: Vec<(hares_types::ZoneKey, Option<f64>, Option<f64>)> = spec
        .head_zone_keys
        .iter()
        .filter_map(|zone_key| {
            let zone = manifest.zone(zone_key)?;
            let heating = hares_input::ZoneManifest::zone_heating_setpoint_c(zone);
            let cooling = hares_input::ZoneManifest::zone_cooling_setpoint_c(zone);
            (heating.is_some() || cooling.is_some()).then(|| (zone_key.clone(), heating, cooling))
        })
        .collect();
    if updates.is_empty() {
        return Ok(());
    }
    let equipment_name = spec.effective_instance_name().to_string();
    let apply_setpoint = |setpoint: &mut serde_json::Map<String, serde_json::Value>,
                          heating: Option<f64>,
                          cooling: Option<f64>| {
        if let Some(value) = heating {
            setpoint.insert("heating_setpoint_c".to_string(), serde_json::json!(value));
            setpoint.insert(
                "heating_setpoint_source".to_string(),
                serde_json::Value::Null,
            );
        }
        if let Some(value) = cooling {
            setpoint.insert("cooling_setpoint_c".to_string(), serde_json::json!(value));
            setpoint.insert(
                "cooling_setpoint_source".to_string(),
                serde_json::Value::Null,
            );
        }
    };
    let apply_heads = |heads: &mut Vec<serde_json::Value>, label: &str| -> Result<(), HaresError> {
        for head in heads {
            let Some(zone_key) = head.get("zone_key").and_then(serde_json::Value::as_str) else {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}': {label} head is missing its zone_key",
                    equipment_name
                )));
            };
            let Some((_, heating, cooling)) = updates
                .iter()
                .find(|(candidate, _, _)| candidate.as_str() == zone_key)
            else {
                continue;
            };
            let head_object = head.as_object_mut().ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "equipment '{}': {label} head is not an object",
                    equipment_name
                ))
            })?;
            let setpoint = head_object
                .entry("setpoint".to_string())
                .or_insert_with(|| serde_json::json!({}));
            let setpoint = setpoint.as_object_mut().ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "equipment '{}': {label} head setpoint is not an object",
                    equipment_name
                ))
            })?;
            apply_setpoint(setpoint, *heating, *cooling);
        }
        Ok(())
    };
    if let Some(heads) = spec
        .parameters
        .get_mut("heads")
        .and_then(serde_json::Value::as_array_mut)
    {
        apply_heads(heads, "parameter")?;
    }
    if let Some(config) = spec.typed_config.as_mut()
        && let hares_equipment::ConfigPayload::Typed {
            type_name, data, ..
        } = &mut config.payload
    {
        let heads = data
            .get_mut("heads")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "equipment '{}': typed payload carries no heads",
                    equipment_name
                ))
            })?;
        apply_heads(heads, "typed")?;
        hares_equipment::validate_typed_payload(type_name, data).map_err(|err| {
            HaresError::Dwelling(format!(
                "equipment '{}': manifest setpoint defaults were rejected by the typed config: {err}",
                equipment_name
            ))
        })?;
    }
    Ok(())
}

/// Override an HVAC spec's constant heating/cooling setpoints, clearing any
/// resolved profile source so the constant is the authoritative setting.
fn apply_hvac_setpoint_overrides(
    spec: &mut EquipmentSpec,
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
) -> Result<(), HaresError> {
    if heating_setpoint_c.is_none() && cooling_setpoint_c.is_none() {
        return Ok(());
    }
    if let Some(value) = heating_setpoint_c {
        spec.parameters
            .insert("heating_setpoint_c".to_string(), serde_json::json!(value));
        spec.parameters.insert(
            "heating_setpoint_source".to_string(),
            serde_json::Value::Null,
        );
        spec.heating_setpoint_source =
            Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: value });
    }
    if let Some(value) = cooling_setpoint_c {
        spec.parameters
            .insert("cooling_setpoint_c".to_string(), serde_json::json!(value));
        spec.parameters.insert(
            "cooling_setpoint_source".to_string(),
            serde_json::Value::Null,
        );
        spec.cooling_setpoint_source =
            Some(hares_input::SetpointSource::OverrideConstant { setpoint_c: value });
    }
    if let Some(typed) = &spec.typed_config {
        let hares_equipment::ConfigPayload::Typed { type_name, .. } = &typed.payload else {
            return Ok(());
        };
        let hares_equipment::ConfigPayload::Typed {
            data: serde_json::Value::Object(existing),
            ..
        } = &typed.payload
        else {
            return Ok(());
        };
        let mut setpoint = existing
            .get("setpoint")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let Some(obj) = setpoint.as_object_mut() else {
            return Ok(());
        };
        if let Some(value) = heating_setpoint_c {
            obj.insert("heating_setpoint_c".to_string(), serde_json::json!(value));
            obj.insert(
                "heating_setpoint_source".to_string(),
                serde_json::Value::Null,
            );
        }
        if let Some(value) = cooling_setpoint_c {
            obj.insert("cooling_setpoint_c".to_string(), serde_json::json!(value));
            obj.insert(
                "cooling_setpoint_source".to_string(),
                serde_json::Value::Null,
            );
        }
        // Only HVAC typed payloads carry a setpoint table; confirm the
        // schema reads it before landing so a non-HVAC zone load ignores it.
        let Ok(reads) =
            hares_equipment::typed_payload_reads(type_name, existing, "setpoint", &setpoint)
        else {
            return Ok(());
        };
        if reads {
            spec.typed_overrides
                .insert("setpoint".to_string(), setpoint);
            super::conversions::apply_spec_bag_to_typed_config(spec)?;
        }
    }
    Ok(())
}

/// Validate the zone a space-conditioning unit serves in a multi-zone
/// building. Numeric and key-based bindings share this check, including
/// equipment added after the initial blueprint was resolved.
pub(super) fn validate_conditioning_equipment_zone(
    building: &hares_input::Building,
    equipment_name: &str,
    zone_id: hares_types::ZoneId,
    allow_unconditioned: bool,
) -> Result<(), HaresError> {
    let zone = building
        .zones
        .get(usize::from(zone_id.0).saturating_sub(1))
        .ok_or_else(|| {
            HaresError::Dwelling(format!(
                "equipment '{equipment_name}' targets zone {} which is not modelled",
                zone_id.0
            ))
        })?;
    if zone.kind != hares_types::SpaceKind::Indoor {
        return Err(HaresError::Dwelling(format!(
            "equipment '{equipment_name}' targets non-indoor zone '{}'; HVAC, dehumidifier, and ventilation bindings require an indoor zone",
            zone.key
        )));
    }
    if !allow_unconditioned && zone.conditioning != hares_types::Conditioning::Conditioned {
        return Err(HaresError::Dwelling(format!(
            "equipment '{equipment_name}' targets unconditioned zone '{}'; HVAC and dehumidifier bindings require a conditioned zone",
            zone.key
        )));
    }
    Ok(())
}

/// Fail closed when a multi-zone building carries an HVAC or dehumidifier
/// unit with no explicit zone binding.
fn validate_multi_zone_equipment_bindings(
    building: &hares_input::Building,
    specs: &[EquipmentSpec],
) -> Result<(), HaresError> {
    for spec in specs {
        let is_multi_head = hares_input::hpxml::is_multi_head_mini_split(&spec.name);
        if !is_multi_head && !spec.head_zone_keys.is_empty() {
            return Err(HaresError::Dwelling(format!(
                "equipment '{}': head_zone_keys is only supported on Multi Head Mini Split equipment",
                spec.effective_instance_name()
            )));
        }
        if is_multi_head {
            if spec.zone_key.is_some() || spec.parameters.contains_key("zone_id") {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}' has conflicting zone bindings: a Multi Head Mini Split uses ordered head_zone_keys, not zone_key/zone_id",
                    spec.effective_instance_name()
                )));
            }
            if spec.head_zone_keys.len() < 2 {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}': head_zone_keys must contain at least 2 heads mapped to unique conditioned indoor zones",
                    spec.effective_instance_name()
                )));
            }
            let mut seen = std::collections::BTreeSet::new();
            for key in &spec.head_zone_keys {
                if !seen.insert(key.clone()) {
                    return Err(HaresError::Dwelling(format!(
                        "equipment '{}': Multi Head Mini Split head zone '{}' is declared more than once",
                        spec.effective_instance_name(),
                        key
                    )));
                }
            }
            let heads = hares_input::hpxml::multi_head_spec_heads(spec)
                .map_err(|err| HaresError::Dwelling(err.to_string()))?;
            if heads.len() != spec.head_zone_keys.len() {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}': head declaration count {} does not match head_zone_keys count {}",
                    spec.effective_instance_name(),
                    heads.len(),
                    spec.head_zone_keys.len()
                )));
            }
            let mut ordered_pairs: Vec<(hares_types::ZoneId, String)> =
                Vec::with_capacity(heads.len());
            for (index, key) in spec.head_zone_keys.iter().enumerate() {
                let zone_index = building.zone_index_by_key(key).ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "equipment '{}' references unknown zone '{}'",
                        spec.effective_instance_name(),
                        key
                    ))
                })?;
                let zone_id = hares_types::ZoneId(u16::try_from(zone_index + 1).map_err(|_| {
                    HaresError::Dwelling(format!(
                        "equipment '{}' references zone '{}' beyond the u16 zone range",
                        spec.effective_instance_name(),
                        key
                    ))
                })?);
                validate_conditioning_equipment_zone(
                    building,
                    spec.effective_instance_name(),
                    zone_id,
                    false,
                )?;
                ordered_pairs.push((zone_id, heads[index].head_id.clone()));
            }
            if ordered_pairs.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}': head_zone_keys must be ordered by ascending (ZoneId, head_id)",
                    spec.effective_instance_name()
                )));
            }
            continue;
        }
        let is_conditioning_equipment = hares_input::hpxml::is_hvac_setpoint_equipment(&spec.name)
            || matches!(spec.name.as_str(), "Dehumidifier" | "Ventilation Fan");
        if !is_conditioning_equipment {
            continue;
        }
        let raw_zone_id = spec
            .parameters
            .get("zone_id")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| {
                value.is_finite()
                    && *value >= 1.0
                    && value.fract() == 0.0
                    && *value <= f64::from(u16::MAX)
            })
            .map(|value| hares_types::ZoneId(value as u16));
        let typed_zone_id = spec
            .typed_config
            .as_ref()
            .map(hares_equipment::EquipmentConfig::zone_id)
            .transpose()?
            .flatten();
        if let (Some(raw), Some(typed)) = (raw_zone_id, typed_zone_id)
            && raw != typed
        {
            return Err(HaresError::Dwelling(format!(
                "equipment '{}' has conflicting zone bindings: raw zone_id is {} but the typed config names {}",
                spec.effective_instance_name(),
                raw.0,
                typed.0
            )));
        }
        let numeric_zone_id = raw_zone_id.or(typed_zone_id);
        let key_zone_id = if let Some(zone_key) = &spec.zone_key {
            let index = building.zone_index_by_key(zone_key).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "equipment '{}' references unknown zone '{}'",
                    spec.effective_instance_name(),
                    zone_key
                ))
            })?;
            Some(hares_types::ZoneId(u16::try_from(index + 1).map_err(
                |_| {
                    HaresError::Dwelling(format!(
                        "equipment '{}' references zone '{}' beyond the u16 zone range",
                        spec.effective_instance_name(),
                        zone_key
                    ))
                },
            )?))
        } else {
            None
        };
        if let (Some(key), Some(numeric)) = (key_zone_id, numeric_zone_id)
            && key != numeric
        {
            return Err(HaresError::Dwelling(format!(
                "equipment '{}' has conflicting zone bindings: zone_key '{}' resolves to zone {}, but zone_id is {}",
                spec.effective_instance_name(),
                spec.zone_key.as_ref().expect("key binding is present"),
                key.0,
                numeric.0
            )));
        }
        let zone_id = match key_zone_id.or(numeric_zone_id) {
            Some(zone_id) => zone_id,
            None if building.is_multi_zone() => {
                return Err(HaresError::Dwelling(format!(
                    "equipment '{}' has no explicit zone binding in a multi-zone building; bind it with HPXML AttachedToZone or a manifest hvac_bindings entry",
                    spec.effective_instance_name()
                )));
            }
            None => continue,
        };
        validate_conditioning_equipment_zone(
            building,
            spec.effective_instance_name(),
            zone_id,
            spec.name == "Ventilation Fan",
        )?;
    }
    Ok(())
}

impl DwellingBlueprint {
    /// Build the blueprint from a config by parsing every input once: the
    /// one construction path through
    /// [`DwellingBlueprintBuilder::from_config`] and
    /// [`DwellingBlueprintBuilder::freeze`], the one construction path
    /// through the builder.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the config is invalid or any input fails to
    /// parse.
    pub fn from_config(config: DwellingConfig) -> Result<Arc<Self>, HaresError> {
        DwellingBlueprintBuilder::from_config(config)?.freeze()
    }

    /// The blueprint's parsed-input handles: the shared parses.
    #[must_use]
    pub fn inputs(&self) -> &ParsedInputs {
        &self.inputs
    }

    /// The multi-zone manifest overlaid on this blueprint's building, if any.
    #[must_use]
    pub fn zone_manifest(&self) -> Option<&Arc<hares_input::ZoneManifest>> {
        self.zone_manifest.as_ref()
    }

    /// The input records of the files the config's parse read: the HPXML,
    /// the schedule when it is a file, the weather with its resolved
    /// format, and the defaults digest. `None` when the parse read no
    /// file (the synthetic assemblies).
    #[must_use]
    pub fn input_records(&self) -> Option<&InputRecords> {
        self.input_records.as_ref()
    }

    /// The blueprint's settings: the sim config, the overrides, the
    /// building id, the warm-up duration and the HPXML patches.
    #[must_use]
    pub fn settings(&self) -> &DwellingSettings {
        &self.settings
    }

    /// The composition-resolved stage table of the DX equipment named
    /// `name`, or `None` when no such equipment exists or it is not a DX
    /// unit the composition-time resolver owns.
    ///
    /// `name` matches the equipment's display name (its instance name when
    /// set, its canonical name otherwise), the same names the builder's
    /// `equipment_names` reports.
    #[must_use]
    pub fn hvac_stage_table(&self, name: &str) -> Option<HvacStageTable> {
        hvac_stage_table_for(&self.equipment_specs, name)
    }

    /// The composition-resolved multi-head stage summary of the
    /// `Multi Head Mini Split` equipment named `name`, or `None` for any other
    /// class.
    #[must_use]
    pub fn multi_head_stage_table(
        &self,
        name: &str,
    ) -> Option<hares_equipment::MultiHeadStageTable> {
        multi_head_stage_table_for(&self.equipment_specs, name)
    }

    /// The weather grid resampled to the blueprint's step, shared with
    /// every blueprint at the same resolution over the same weather file;
    /// `None` for a file-free external-weather blueprint.
    #[must_use]
    pub fn resampled_weather(&self) -> Option<Arc<hares_input::ResampledWeather>> {
        self.resampled_weather.as_ref().map(Arc::clone)
    }

    /// The schedule resampled to the blueprint's step.
    #[must_use]
    pub fn resampled_schedule(&self) -> Arc<hares_input::ScheduleTimeSeries> {
        Arc::clone(&self.resampled_schedule)
    }

    /// A conservative estimate of the shared byte footprint this blueprint
    /// holds: its parsed-input handles (HPXML, weather with any forcing
    /// caches, schedule, defaults), its resampled weather grid, its resampled
    /// schedule, optional zone manifest, and cloned input records. Arithmetic
    /// saturates at `usize::MAX`; the estimate is diagnostic input for memory accounting,
    /// not a live RSS reading.
    #[must_use]
    pub fn estimated_shared_memory_bytes(&self) -> usize {
        let mut bytes = self.inputs.estimated_memory_bytes();
        bytes = bytes.saturating_add(
            self.resampled_weather
                .as_ref()
                .map_or(0, |grid| grid.estimated_memory_bytes()),
        );
        bytes = bytes.saturating_add(self.resampled_schedule.estimated_memory_bytes());
        if let Some(manifest) = &self.zone_manifest {
            bytes = bytes.saturating_add(manifest.estimated_memory_bytes());
        }
        if let Some(records) = &self.input_records {
            bytes = bytes.saturating_add(records.estimated_memory_bytes());
        }
        bytes
    }

    /// Build the dwelling from this blueprint: the rng is cloned, the
    /// equipment specs are cloned, the parsed inputs are shared.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the assembly or the warm-up fails.
    pub fn build(self: &Arc<Self>) -> Result<super::Dwelling, HaresError> {
        super::build_from_blueprint(self)
    }

    /// Run the assembly alone and read the resolved model back: every
    /// construction-time check `build` runs, through the same code, with
    /// no warm-up and no step. The returned `ResolvedModel` is the one the
    /// built dwelling's `resolved_model()` carries. An infeasible input
    /// fails here with the same error the build fails with, in a fraction
    /// of its cost (the warm-up's simulated days are the build's cost the
    /// caller does not pay to learn the input is infeasible). The
    /// assembly's construction-time warnings travel as caller-readable
    /// values on [`ResolvedModel::warnings`] (the same values a built
    /// dwelling's `resolved_model()` carries) and are also emitted through
    /// `tracing` on both paths, so a read-back that succeeds still reports
    /// an uncovered explicit schedule.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the assembly fails, naming the cause the build
    /// names.
    pub fn validate(self: &Arc<Self>) -> Result<ResolvedModel, HaresError> {
        let mut dwelling = self.assemble_for_readback()?;
        // The returned model already carries the warnings
        // (`ResolvedModel::warnings`); draining and tracing them here keeps
        // the log signal for a caller with a subscriber installed (the
        // `Err` path already traces).
        for entry in dwelling.take_warnings() {
            tracing::warn!("{entry}");
        }
        Ok(dwelling.into_resolved_model())
    }

    /// Run the assembly alone and return the output variable catalogue:
    /// the equipment and the auto-registered actors the assembly
    /// instantiates, with no warm-up and no step. The catalogue equals the
    /// built dwelling's `catalogue()`; variables of actors a caller
    /// registers or `set_tariff` adds after build are not in it.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the assembly fails, naming the cause the build
    /// names.
    pub fn catalogue(self: &Arc<Self>) -> Result<Arc<Catalogue>, HaresError> {
        let dwelling = self.assemble_for_readback()?;
        Ok(dwelling.catalogue())
    }

    /// The assembly phase alone, with the blueprint's own settings: the
    /// construction-time warnings seeded the build seeds them, and a
    /// failure emits them the way the build's failure path emits them.
    fn assemble_for_readback(self: &Arc<Self>) -> Result<super::Dwelling, HaresError> {
        let mut warnings = WarningLog::new();
        for warning in &self.equipment_warnings {
            warnings.push_warning(warning.clone());
        }
        super::assemble_from_blueprint_with_seed(
            self,
            &self.settings,
            self.settings.sim_config.master_seed,
            &mut warnings,
        )
        .map_err(|err| {
            for entry in warnings.iter() {
                tracing::warn!("{entry}");
            }
            if warnings.dropped() > 0 {
                tracing::warn!(
                    "warning log capacity ({}) reached; {} additional warning(s) were dropped",
                    WarningLog::CAPACITY,
                    warnings.dropped()
                );
            }
            tracing::warn!("dwelling construction failed: {err}");
            err
        })
    }

    /// Build the dwelling from this blueprint with the master seed given,
    /// the rng derived from the seed instead of the blueprint's own.
    ///
    /// The generated schedule's diversity draws key on the same
    /// scenario-mixed per-dwelling key as the rng, so a build under
    /// another seed re-derives the schedule under that seed's key before
    /// the assembly reads it; the rest of the blueprint (the parses, the
    /// equipment, the weather) is seed-independent and passes through.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the assembly or the warm-up fails.
    pub fn build_with_seed(
        self: &Arc<Self>,
        master_seed: u64,
    ) -> Result<super::Dwelling, HaresError> {
        let mut settings = self.settings.clone();
        settings.sim_config.master_seed = master_seed;
        // Only a generated, diversified schedule keys on the master seed;
        // every other blueprint builds in place with no re-derivation.
        if master_seed == self.settings.sim_config.master_seed
            || !self.inputs.schedule.was_generated()
            || !self.settings.sim_config.schedule_diversity.is_on()
        {
            return super::build_from_blueprint_with_seed(self, &settings, master_seed);
        }
        let rebuilt = self.refrozen(master_seed)?;
        super::build_from_blueprint_with_seed(&rebuilt, &settings, master_seed)
    }

    /// The blueprint re-frozen under `master_seed`: the generated
    /// schedule re-derives under the seed's key (the one field the seed
    /// keys beyond the rng, which the freeze re-derives), and everything
    /// else is the frozen blueprint's own.
    fn refrozen(self: &Arc<Self>, master_seed: u64) -> Result<Arc<Self>, HaresError> {
        let mut builder = DwellingBlueprintBuilder {
            inputs: self.inputs.clone(),
            settings: self.settings.clone(),
            building: Arc::clone(&self.building),
            electrical_service: self.electrical_service,
            site_location: self.site_location,
            equipment_specs: self.equipment_specs.clone(),
            zone_manifest: self.zone_manifest.clone(),
            custom_equipment_factories: self.custom_equipment_factories.clone(),
            equipment_warnings: self.equipment_warnings.clone(),
            local_start: self.local_start,
            init_chrono: self.init_chrono,
            time_res: self.time_res,
            dst_rule: self.dst_rule,
            input_records: self.input_records.clone(),
            blueprint_edited: self.blueprint_edited,
            #[cfg(feature = "experimental-scriptf")]
            experimental_interior_lwr_method: self.experimental_interior_lwr_method,
        };
        builder.settings.sim_config.master_seed = master_seed;
        builder.rediversify_schedule()?;
        builder.freeze()
    }
}

/// Pre-build dwelling state under construction: the parsed inputs (which
/// [`new`](DwellingBlueprintBuilder::new) never parses) and the settings,
/// with the equipment resolved once and mutable until
/// [`freeze`](DwellingBlueprintBuilder::freeze). The mutators are the
/// blueprint's former ones: equipment inspection and swap before the
/// immutable blueprint is frozen. A read-only call that runs the assembly
/// without consuming the builder (`validate`, `catalogue` on the Python
/// surface) clones it: every field is a shared handle or a small vector.
#[derive(Clone)]
pub struct DwellingBlueprintBuilder {
    pub(super) inputs: ParsedInputs,
    pub(super) settings: DwellingSettings,
    pub(super) building: Arc<hares_input::Building>,
    pub(super) electrical_service: ElectricalService,
    pub(super) site_location: SiteLocation,
    pub(super) equipment_specs: Vec<EquipmentSpec>,
    /// The canonical multi-zone manifest supplied with the parsed inputs.
    pub(super) zone_manifest: Option<Arc<hares_input::ZoneManifest>>,
    /// The host-equipment factories registered so far, in registration
    /// order; each is invoked once per assembly for a fresh, uninitialized
    /// equipment.
    pub(super) custom_equipment_factories: Vec<CustomEquipmentFactory>,
    pub(super) equipment_warnings: Vec<Warning>,
    pub(super) local_start: DateTime<FixedOffset>,
    pub(super) init_chrono: Duration,
    pub(super) time_res: std::time::Duration,
    pub(super) dst_rule: DstRule,
    pub(super) input_records: Option<InputRecords>,
    /// Whether a mutator changed the parsed equipment: frozen into the
    /// blueprint as the blueprint-edited replay blocker's record.
    pub(super) blueprint_edited: bool,
    /// The study's experimental interior-LWR method (the
    /// `experimental-scriptf` feature): StarMesh at construction, named
    /// ScriptF only by the study's explicit construction path. Never a
    /// config or schema surface; see the blueprint field's contract.
    #[cfg(feature = "experimental-scriptf")]
    pub(super) experimental_interior_lwr_method: hares_envelope::InteriorLwrMethod,
}

/// The generated-schedule family's behavioral diversity: a no-CSV
/// dwelling's generated schedule is diversified under the dwelling's
/// scenario-mixed key before anything reads it. A CSV schedule's or a
/// code-built series' inputs pass through untouched, and the config's knob
/// turns the layer off. The span is the run's own, the same span the
/// schedule was generated over.
fn diversify_generated_schedule(
    inputs: ParsedInputs,
    settings: &DwellingSettings,
) -> Result<ParsedInputs, HaresError> {
    let dwelling_key = hares_types::rng::dwelling_seed_scenario(
        settings.sim_config.master_seed,
        settings.sim_config.scenario_seed,
        settings.bldg_id,
    );
    inputs.diversify_generated_schedule(
        settings.schedule_generation()?,
        dwelling_key,
        settings.sim_config.schedule_diversity.is_on(),
    )
}

/// Normalize an equivalent one-zone manifest, applied building, and resolved
/// equipment zone keys together once equipment resolution is complete.
///
/// The manifest zone key stays addressable while HPXML `<AttachedToZone>`
/// references and manifest equipment bindings resolve, then the building,
/// manifest references, and resolved spec keys move to the legacy
/// conditioned-zone identity in one step.
fn normalize_resolved_one_zone_composition(
    inputs: &mut ParsedInputs,
    specs: &mut [EquipmentSpec],
) -> Result<(), HaresError> {
    let Some(manifest) = inputs.zone_manifest.as_deref() else {
        return Ok(());
    };
    let mut normalized_manifest = (*manifest).clone();
    let Some(manifest_old_key) = normalized_manifest.normalize_single_zone_identity() else {
        return Ok(());
    };
    let mut normalized_building = (*inputs.hpxml.building()).clone();
    let Some(building_old_key) = normalized_building.normalize_single_zone_identity() else {
        return Err(HaresError::Dwelling(format!(
            "zone manifest one-zone declaration '{}' cannot normalize because the applied building is not equivalent to a single conditioned indoor zone",
            manifest_old_key
        )));
    };
    if building_old_key != manifest_old_key {
        return Err(HaresError::Dwelling(format!(
            "zone manifest one-zone declaration '{}' does not match the applied building zone '{}'",
            manifest_old_key, building_old_key
        )));
    }
    let normalized_key = normalized_manifest
        .zones
        .first()
        .map(|zone| zone.key.clone())
        .ok_or_else(|| {
            HaresError::Dwelling("normalized one-zone manifest has no declared zone".to_string())
        })?;
    for spec in specs {
        if spec.zone_key.as_ref() == Some(&building_old_key) {
            spec.zone_key = Some(normalized_key.clone());
        }
    }
    inputs.hpxml = Arc::new(inputs.hpxml.with_building(normalized_building));
    inputs.zone_manifest = Some(Arc::new(normalized_manifest));
    Ok(())
}

impl DwellingBlueprintBuilder {
    /// The parsed building this builder mutates equipment for.
    #[must_use]
    pub fn building(&self) -> &hares_input::Building {
        &self.building
    }

    /// Assemble the builder over handles parsed once and shared across
    /// blueprints: parses nothing, resolves the site and the equipment
    /// from the handles once.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the simulation config is invalid, the site cannot
    /// be resolved, or the equipment resolution fails.
    pub fn new(inputs: ParsedInputs, settings: DwellingSettings) -> Result<Self, HaresError> {
        // Pre-parsed callers bypass `from_config`, so this is their validation
        // boundary too. Reject before schedule generation or assembly can
        // publish an invalid runtime configuration.
        settings
            .sim_config
            .validate()
            .map_err(|err| HaresError::Io(err.to_string()))?;
        let mut inputs = diversify_generated_schedule(inputs, &settings)?;
        if inputs.weather.is_external() && settings.sim_config.warmup.config().is_some() {
            return Err(HaresError::Dwelling(
                "external weather supports warmup = \"disabled\" only: a warm-up replay \
                 needs a repeatable weather series, which a file-free external source does \
                 not carry"
                    .to_string(),
            ));
        }
        let building = inputs.hpxml.building();
        // Generated synthetic weather resolves the same override over its
        // fallback for its solar clock; this assembly resolution is the
        // canonical one and runs the same resolver over the same inputs, so
        // the two cannot diverge.
        let site_location = match inputs.weather.external_config() {
            Some(config) => external_site_location(config, &settings.sim_config.site_location)?,
            None => resolve_site_location(
                &building.site,
                inputs.weather.meta(),
                &settings.sim_config.site_location,
            ),
        };

        // The blueprint's construction-time warnings, in report order: the
        // HPXML parse warnings first, then the climate zone resolution's,
        // then any electrical-panel ambiguity warning, then the equipment
        // resolution warnings. The parsed building's own warnings are the
        // shared parse's; the zone warning is this blueprint's (it names the
        // weather file's station).
        let mut equipment_warnings: Vec<Warning> = building.parse_warnings.clone();
        if let Some(warning) = &inputs.climate_zone_warning {
            equipment_warnings.push(warning.clone());
        }
        // The electrical service is resolved once from the explicit config or
        // the HPXML service panels; an ambiguous multi-panel declaration warns
        // and leaves the main breaker unset rather than guessing one panel.
        let (electrical_service, panel_warning) =
            resolve_electrical_service(settings.sim_config.grid.service, &building.electric_panels);
        if let Some(warning) = panel_warning {
            equipment_warnings.push(warning);
        }
        // A Building can attach an overhang to a skylight, a non-vertical
        // window, or a non-exterior window. The effective-overhang filter drops
        // it everywhere, so warn once per boundary that carries one to keep the
        // dropped geometry visible. HPXML skylights already resolved their
        // overhang to `None` with their own parse warning, so this scan never
        // double-warns them.
        for boundary in &building.boundaries {
            let declared = building
                .fenestration(&boundary.boundary_type, &boundary.id)
                .and_then(|window| window.overhang);
            if declared.is_some() && effective_overhang(&building, boundary).is_none() {
                equipment_warnings.push(Warning::new(
                    "hpxml",
                    format!(
                        "boundary '{}': an overhang is attached to a skylight, a \
                         non-vertical window, or a non-exterior window; geometric overhang \
                         shading applies only to exterior vertical windows, so the \
                         overhang is ignored",
                        boundary.id,
                    ),
                ));
            }
        }
        let effective_zone = inputs.effective_climate_zone.clone();

        let time_res = super::conversions::chrono_to_std_duration(settings.sim_config.time_res)?;
        // The warm-up's extra clock span: a converging warm-up replays one
        // 24-hour day (the run's first day), so the clock needs a day's
        // span beyond the run; disabled, none.
        let init_chrono = if settings.sim_config.warmup.config().is_some() {
            Duration::hours(24)
        } else {
            Duration::zero()
        };

        let dst_rule =
            resolve_dst_rule(&settings.sim_config, &building.site, inputs.weather.meta())?;

        // A FixedOffset has no gaps or repeated hours, so a naive local
        // wall time converts to exactly one instant at that offset: the
        // infallible construction (naive UTC + offset). The offset is a
        // physical site input, so an unrepresentable or non-finite one is
        // a construction error naming the value (the checked conversion
        // the fleet's alignment pre-pass shares).
        let tz_offset = checked_offset(site_location.utc_offset_h)?;
        dst_rule
            .validate_base_offset(tz_offset)
            .map_err(|shifted| {
                HaresError::Dwelling(format!(
                    "site UTC offset {} h plus daylight-saving shift produces {} s, \
                 outside the representable +-24 h range",
                    site_location.utc_offset_h, shifted
                ))
            })?;
        let naive_utc = settings.sim_config.start_time.naive_local() - tz_offset;
        let local_start = DateTime::<FixedOffset>::from_naive_utc_and_offset(naive_utc, tz_offset);

        // A start_time on a skipped Feb 29 is an error naming the date:
        // the day is not simulated (the weather-year rule's Feb 29 skip
        // depends on the weather file, which SimulationConfig::validate
        // does not see), so the run cannot start there.
        if let Some(series) = inputs.weather.series()
            && settings.sim_config.weather_year.skips_feb29(&series)
        {
            let start_date = settings.sim_config.start_time.naive_local().date();
            if start_date.month() == 2 && start_date.day() == 29 {
                return Err(HaresError::Io(format!(
                    "the simulation starts on {start_date}, a Feb 29 the weather file has no \
                     records for: a typical-year run over a file without Feb 29 does not \
                     simulate that day, so the run cannot start on it"
                )));
            }
        }
        if let Some(config) = inputs.weather.external_config() {
            config
                .resolve_initial_weather(local_start.timestamp())
                .map_err(|err| {
                    HaresError::Dwelling(format!(
                        "external weather initial state is invalid: {err}"
                    ))
                })?;
        }

        let mut equipment_specs = resolve_equipment(
            &building,
            effective_zone.as_deref(),
            Some(&site_location),
            &inputs.defaults.store(),
            settings.patches.as_ref(),
            &mut equipment_warnings,
        )
        .map_err(|e| HaresError::Io(e.to_string()))?;
        normalize_resolved_one_zone_composition(&mut inputs, &mut equipment_specs)?;
        let building = inputs.hpxml.building();
        let hpxml_spec_count = equipment_specs.len();
        hares_input::apply_manifest_mini_split_systems(
            inputs.zone_manifest.as_deref(),
            &building,
            &mut equipment_specs,
            &inputs.defaults.store(),
            &mut equipment_warnings,
        )?;
        apply_manifest_equipment_bindings(
            inputs.zone_manifest.as_deref(),
            &building,
            &mut equipment_specs,
            hpxml_spec_count,
        )?;
        validate_multi_zone_equipment_bindings(&building, &equipment_specs)?;
        if inputs.zone_manifest.is_some() || building.is_multi_zone() {
            hares_input::hpxml::validate_zone_hvac_bindings(&building, &mut equipment_specs)
                .map_err(|err| HaresError::Io(err.to_string()))?;
        }
        let zone_manifest = inputs.zone_manifest.clone();

        Ok(Self {
            input_records: inputs.records().cloned(),
            inputs,
            settings,
            building,
            electrical_service,
            site_location,
            equipment_specs,
            zone_manifest,
            custom_equipment_factories: Vec::new(),
            equipment_warnings,
            local_start,
            init_chrono,
            time_res,
            dst_rule,
            blueprint_edited: false,
            #[cfg(feature = "experimental-scriptf")]
            experimental_interior_lwr_method: hares_envelope::InteriorLwrMethod::StarMesh,
        })
    }

    /// Build the builder from a config by parsing every input once: the
    /// config's validation, [`ParsedInputs::parse`] and
    /// [`DwellingBlueprintBuilder::new`], the one construction path.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the config is invalid or any input fails to
    /// parse.
    pub fn from_config(config: DwellingConfig) -> Result<Self, HaresError> {
        // The same validation the TOML path runs: a config built in Rust
        // code is checked exactly like one parsed from a file.
        config
            .settings
            .sim_config
            .validate()
            .map_err(|err| HaresError::Io(err.to_string()))?;

        let DwellingConfig {
            hpxml,
            schedule,
            weather,
            defaults,
            zone_manifest,
            settings,
        } = config;
        let generation = settings.schedule_generation()?;
        let manifest = match zone_manifest {
            Some(source) => Some(Arc::new(hares_input::parse_zone_manifest(
                &source,
                "the zone manifest",
            )?)),
            None => None,
        };
        let mut inputs = ParsedInputs::parse(
            &hpxml,
            schedule.as_ref(),
            &weather,
            &defaults,
            Some(generation),
        )?;
        if let Some(manifest) = manifest {
            inputs = inputs.with_zone_manifest(&manifest)?;
        }
        Self::new(inputs, settings)
    }

    /// Re-derive the generated schedule under the settings' current
    /// master seed: the same transform the constructor runs, for a build
    /// under another seed (`DwellingBlueprint::build_with_seed`).
    fn rediversify_schedule(&mut self) -> Result<(), HaresError> {
        self.inputs = diversify_generated_schedule(self.inputs.clone(), &self.settings)?;
        Ok(())
    }

    /// The composition-resolved stage table of the DX equipment named
    /// `name`, or `None` when no such equipment exists or it is not a DX
    /// unit the composition-time resolver owns.
    ///
    /// `name` matches the equipment's display name (its instance name when
    /// set, its canonical name otherwise), the same names
    /// [`equipment_names`](Self::equipment_names) reports.
    #[must_use]
    pub fn hvac_stage_table(&self, name: &str) -> Option<HvacStageTable> {
        hvac_stage_table_for(&self.equipment_specs, name)
    }

    /// The composition-resolved multi-head stage summary of the
    /// `Multi Head Mini Split` equipment named `name`, or `None` for any other
    /// class.
    #[must_use]
    pub fn multi_head_stage_table(
        &self,
        name: &str,
    ) -> Option<hares_equipment::MultiHeadStageTable> {
        multi_head_stage_table_for(&self.equipment_specs, name)
    }

    /// Return display names (instance_name if set, otherwise canonical name) of all
    /// equipment specs (excluding "Occupancy").
    pub fn equipment_names(&self) -> Vec<&str> {
        self.equipment_specs
            .iter()
            .filter(|s| s.name != "Occupancy")
            .map(|s| s.instance_name.as_deref().unwrap_or(&s.name))
            .collect()
    }

    /// Set (or clear, with `None`) the dwelling's operable-window
    /// natural-ventilation override on the builder's settings, before freeze.
    ///
    /// Unlike the equipment mutators this does not set `blueprint_edited`:
    /// the override travels in `overrides.json`, so a replay reproduces it
    /// without the equipment-mutation blocker.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] when the key is already present, the override
    /// map is not an object, or the config does not serialize.
    pub fn set_natural_ventilation(
        &mut self,
        config: Option<&hares_input::NaturalVentilationControlConfig>,
    ) -> Result<(), HaresError> {
        self.settings.set_natural_ventilation_override(config)
    }

    /// Remove equipment by name, returning the removed spec: the caller
    /// that re-adds it (the reorder probe) needs the whole spec.
    /// Returns an error naming the name when not found.
    pub fn remove_equipment(&mut self, name: &str) -> Result<EquipmentSpec, HaresError> {
        let pos = self
            .equipment_specs
            .iter()
            .position(|s| s.name == name || s.instance_name.as_deref() == Some(name))
            .ok_or_else(|| {
                HaresError::Dwelling(format!("equipment '{name}' not found in blueprint"))
            })?;
        self.blueprint_edited = true;
        Ok(self.equipment_specs.remove(pos))
    }

    /// Remove equipment whose declared end use matches any of the given
    /// end uses. The match reads the class's typed declaration
    /// (`hares_equipment::class_declared_surface`), never the name
    /// string: a spec whose name is not a registered class declares no
    /// end use and no end-use removal addresses it. Returns the count of
    /// removed equipment specs.
    pub fn remove_equipment_by_end_use(&mut self, end_uses: &[EndUse]) -> usize {
        let before = self.equipment_specs.len();
        self.equipment_specs.retain(|s| {
            s.name == "Occupancy"
                || !hares_equipment::class_declared_surface(&s.name)
                    .is_some_and(|surface| end_uses.contains(&surface.end_use))
        });
        if self.equipment_specs.len() != before {
            self.blueprint_edited = true;
        }
        before - self.equipment_specs.len()
    }

    /// Register a host-equipment factory: every assembly of this blueprint
    /// (build, validate, catalogue, and a seeded rebuild) invokes it for a
    /// fresh, uninitialized equipment, so no two dwellings alias one host
    /// object. Marks the blueprint edited: a run built from it is not the
    /// inputs' resolution a replay would rebuild.
    pub fn add_custom_equipment_factory(&mut self, factory: CustomEquipmentFactory) {
        self.custom_equipment_factories.push(factory);
        self.blueprint_edited = true;
    }

    /// Add an equipment spec.  Returns an error if an equipment with the same
    /// instance name (or canonical name, when instance name is absent) already
    /// exists in the blueprint.
    pub fn add_equipment_spec(&mut self, mut spec: EquipmentSpec) -> Result<(), HaresError> {
        let name = spec.instance_name.as_deref().unwrap_or(&spec.name);
        if self
            .equipment_specs
            .iter()
            .any(|s| s.instance_name.as_deref().unwrap_or(&s.name) == name)
        {
            return Err(HaresError::Dwelling(format!(
                "duplicate equipment name '{name}' — each equipment must have a unique name"
            )));
        }
        // The caller's spec-level overrides land from the dedicated
        // override field here, so the one config generation the assembly
        // builds from carries them; an override key no schema field reads
        // is an error naming the equipment and the field.
        super::conversions::apply_spec_bag_to_typed_config(&mut spec)?;
        // The composition-time defaults seam: a programmatic or Python DX
        // spec shares the shipped defaults store's rating lookup, curve
        // selection, and stage-table resolution instead of duplicating it.
        // A non-DX spec is a no-op. Warnings publish only with the spec, so
        // a failed resolution cannot leave a warning for equipment that
        // never joined the blueprint.
        let defaults = self.inputs.defaults.store();
        // The ZIP class row comes from the same store the DX resolution
        // reads: a programmatic spec without an explicit sidecar takes its
        // class's row, so a class-level override reaches an equipment added
        // through this seam exactly as it reaches an HPXML-resolved one. A
        // sidecar already on the typed config is that instance's explicit
        // row and keeps its existing precedence over the class default.
        if spec.zip_params.is_none()
            && spec
                .typed_config
                .as_ref()
                .is_none_or(|typed| typed.zip.is_none())
        {
            spec.zip_params = defaults.zip_params(&spec.name).cloned();
        }
        let mut resolution_warnings = Vec::new();
        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut resolution_warnings)
            .map_err(|err| HaresError::Equipment(err.to_string()))?;
        self.equipment_warnings.append(&mut resolution_warnings);
        self.blueprint_edited = true;
        self.equipment_specs.push(spec);
        Ok(())
    }

    /// Freeze the builder and build the dwelling: the mutator tests' sugar
    /// for `freeze()` followed by `DwellingBlueprint::build`.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the freeze or the build fails.
    pub fn build(self) -> Result<super::Dwelling, HaresError> {
        self.freeze()?.build()
    }

    /// Freeze the builder into the immutable, shared blueprint: the
    /// resampled weather and schedule, the weather averages and the rng
    /// are derived once, and every build of the blueprint shares them.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the resample or the weather averages fail.
    pub fn freeze(mut self) -> Result<Arc<DwellingBlueprint>, HaresError> {
        // Equipment mutators run after the builder's initial resolution and
        // validation. Revalidate the final roster so a later spec cannot
        // bypass multi-zone binding, load-fraction, or primary-system rules.
        validate_multi_zone_equipment_bindings(&self.building, &self.equipment_specs)?;
        if self.zone_manifest.is_some() || self.building.is_multi_zone() {
            hares_input::hpxml::validate_zone_hvac_bindings(
                &self.building,
                &mut self.equipment_specs,
            )
            .map_err(|err| HaresError::Io(err.to_string()))?;
        }
        let DwellingBlueprintBuilder {
            inputs,
            settings,
            building,
            electrical_service,
            site_location,
            equipment_specs,
            zone_manifest,
            custom_equipment_factories,
            equipment_warnings,
            local_start,
            init_chrono,
            time_res,
            dst_rule,
            input_records,
            blueprint_edited,
            #[cfg(feature = "experimental-scriptf")]
            experimental_interior_lwr_method,
        } = self;

        let mut inputs = inputs;
        if inputs.schedule.was_generated() {
            let skip_feb29 = inputs
                .weather
                .series()
                .is_some_and(|series| settings.sim_config.weather_year.skips_feb29(&series));
            let tail = generated_schedule_tail(
                dst_rule,
                local_start,
                settings.sim_config.duration,
                time_res,
                skip_feb29,
            );
            if tail > Duration::hours(1) {
                let generation = settings.schedule_generation()?;
                inputs = inputs.regenerate_generated_schedule_with_tail(generation, tail)?;
            }
        }

        let step_secs = super::conversions::duration_to_u32_secs(settings.sim_config.time_res)?;
        // The schedule file's four unavailable-period flag columns must
        // match the HPXML periods on the file's own resolution, before
        // any resample: HARES reads the columns and ignores nothing.
        hares_input::check_schedule_flag_columns(
            &inputs.schedule.schedule(),
            &building.unavailable_periods,
        )?;
        let resampled_weather = match &inputs.weather.external_config() {
            Some(_) => None,
            None => Some(inputs.weather.resampled_grid(
                step_secs,
                settings.sim_config.first_hour_interpolation,
                settings.sim_config.start_time.naive_local(),
                settings.sim_config.weather_year,
            )?),
        };
        let resampled_schedule = Arc::new(
            inputs
                .schedule
                .schedule()
                .resample(step_secs)
                .map_err(|err| HaresError::Io(format!("schedule resample failed: {err}")))?,
        );
        let (weather_avgs, daily_weather_history, design_conditions) =
            if let Some(external) = inputs.weather.external_config() {
                (
                    compute_external_weather_averages(external, &building)?,
                    super::solver_builder::DailyWeatherHistory::ExternalHarmonic,
                    None,
                )
            } else {
                let series = inputs.weather.series().ok_or_else(|| {
                    HaresError::Io("the weather handle carries no file series".to_string())
                })?;
                (
                    compute_weather_averages(&series, &building)?,
                    super::solver_builder::daily_weather_history(
                        &series,
                        &building,
                        settings.sim_config.weather_year,
                        settings.sim_config.start_time.naive_local().date(),
                    )?,
                    series.design_conditions,
                )
            };
        let rng = derive_dwelling_rng_scenario(
            settings.sim_config.master_seed,
            settings.sim_config.scenario_seed,
            settings.bldg_id,
        );

        Ok(Arc::new(DwellingBlueprint {
            inputs,
            settings,
            building,
            electrical_service,
            resampled_weather,
            resampled_schedule,
            weather_avgs,
            daily_weather_history,
            design_conditions,
            site_location,
            equipment_specs,
            zone_manifest,
            custom_equipment_factories,
            equipment_warnings,
            local_start,
            init_chrono,
            time_res,
            dst_rule,
            rng,
            blueprint_edited,
            #[cfg(feature = "experimental-scriptf")]
            experimental_interior_lwr_method,
            input_records,
        }))
    }
}

/// The site's UTC offset hours as a `FixedOffset`, the checked conversion
/// the blueprint reinterprets the naive start at: the offset is a physical
/// site input, so an offset the fixed-offset type cannot represent, or a
/// non-finite one (whose float→int cast would round to zero and silently
/// become UTC), is an error naming the value. The physical range
/// `[-14.0, 14.0]` hours matches `SiteLocationOverride::validate` and keeps
/// both standard time and any fixed-date daylight-saving shift well inside
/// chrono's `(-86_400, 86_400)` s representable `FixedOffset` range.
/// The fleet's alignment pre-pass runs the same conversion, so the pre-pass
/// and the built dwelling cannot disagree except through their inputs.
pub(crate) fn checked_offset(offset_hours: f64) -> Result<FixedOffset, HaresError> {
    if !hares_input::is_valid_utc_offset_h(offset_hours) {
        return Err(HaresError::Dwelling(format!(
            "site UTC offset {offset_hours} h is not a finite offset within \
             [{}, {}] h; the site's offset is a physical input and no UTC \
             fallback may stand in for it",
            hares_input::UTC_OFFSET_MIN_H,
            hares_input::UTC_OFFSET_MAX_H,
        )));
    }
    let secs = (offset_hours * 3600.0).round() as i32;
    // A FixedOffset has no gaps or repeated hours; a value in [-14, 14] h
    // rounds to [-50 400, 50 400] s, strictly inside +-86 400 s.
    Ok(FixedOffset::east_opt(secs).expect("valid site offset"))
}

/// The generated table's tail must cover the largest positive civil offset
/// the resolved rule can produce during the run. Fixed-date HPXML windows keep
/// the one-hour tail; an IANA rule is evaluated at each configured step so a
/// transition with a larger offset cannot wrap a final read to January.
///
/// The pure query is cached behind a bounded single-flight cache keyed on the
/// whole answer identity, so a fleet on one grid scans the run once rather
/// than once per dwelling.
type ScheduleTailKey = (DstRule, chrono::NaiveDateTime, i32, i64, i64, bool);
static SCHEDULE_TAIL_CACHE: OnceLock<
    hares_input::cache::BoundedSingleFlightCache<ScheduleTailKey, i64>,
> = OnceLock::new();
static SCHEDULE_TAIL_COMPUTATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn generated_schedule_tail(
    dst_rule: DstRule,
    local_start: DateTime<FixedOffset>,
    duration: Duration,
    time_res: std::time::Duration,
    skip_feb29: bool,
) -> Duration {
    let key: ScheduleTailKey = (
        dst_rule,
        local_start.naive_local(),
        local_start.offset().local_minus_utc(),
        duration.num_seconds(),
        time_res.as_secs() as i64,
        skip_feb29,
    );
    let cache = SCHEDULE_TAIL_CACHE.get_or_init(|| {
        hares_input::cache::BoundedSingleFlightCache::new(
            hares_input::cache::CacheConfig {
                max_entries: 16,
                max_bytes: None,
                prune_interval: 64,
            },
            |_| 0,
        )
    });
    let seconds = match cache.get_or_build(&key, || {
        let seconds =
            compute_generated_schedule_tail(dst_rule, local_start, duration, time_res, skip_feb29);
        SCHEDULE_TAIL_COMPUTATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok::<i64, std::convert::Infallible>(seconds)
    }) {
        Ok(seconds) => *seconds,
        Err(never) => match never {},
    };
    Duration::seconds(seconds)
}

fn compute_generated_schedule_tail(
    dst_rule: DstRule,
    local_start: DateTime<FixedOffset>,
    duration: Duration,
    time_res: std::time::Duration,
    skip_feb29: bool,
) -> i64 {
    const FIXED_DATE_TAIL_SECS: i64 = 3_600;
    if !matches!(dst_rule, DstRule::Iana(_)) {
        return FIXED_DATE_TAIL_SECS;
    }

    let step_secs = i64::try_from(time_res.as_secs())
        .expect("the validated simulation resolution fits chrono's seconds");
    debug_assert!(step_secs > 0);
    let calendar_steps = duration.num_seconds() / step_secs;
    let skipped_steps = if skip_feb29 {
        crate::clock::skipped_feb29_seconds(local_start, local_start + duration) / step_secs
    } else {
        0
    };
    let steps = calendar_steps.saturating_sub(skipped_steps);
    let last_step = steps.saturating_sub(1);
    let max_linear = local_start + Duration::seconds(step_secs.saturating_mul(last_step.max(0)));
    let feb29_midnights = if skip_feb29 {
        crate::clock::feb29_midnights(local_start, max_linear)
    } else {
        Vec::new()
    };
    let mut skipped_feb29_days = 0usize;
    let mut max_offset = FIXED_DATE_TAIL_SECS;
    for step in 0..steps {
        let linear = local_start + Duration::seconds(step_secs * step);
        let at = if skip_feb29 {
            while skipped_feb29_days < feb29_midnights.len()
                && feb29_midnights[skipped_feb29_days] <= linear
            {
                skipped_feb29_days += 1;
            }
            linear + Duration::days(skipped_feb29_days as i64)
        } else {
            linear
        };
        max_offset = max_offset.max(i64::from(dst_rule.offset_seconds_at(at)));
    }
    max_offset
}

/// Resolve the run's daylight-saving rule from the config, the home's HPXML
/// site and the weather header, by the locked precedence:
///
/// 1. an explicit `civil_timezone` supplies an IANA rule;
/// 2. `daylight_saving = "off"` disables daylight saving whatever the file
///    declares;
/// 3. a home declaring `<DSTObserved>true</DSTObserved>` gets a fixed-date
///    window from its HPXML extension dates, else a numeric EPW window, else
///    the US default;
/// 4. `<DSTObserved>false</DSTObserved>` or an absent declaration runs on
///    local standard time.
///
/// A `<DSTObserved>true</DSTObserved>` home that must fall back to a weather
/// header rule the parser could not resolve to a fixed window fails closed
/// rather than silently substituting the US dates.
fn resolve_dst_rule(
    config: &hares_input::SimulationConfig,
    site: &hares_input::hpxml::Site,
    weather_meta: &hares_input::WeatherMeta,
) -> Result<DstRule, HaresError> {
    if let Some(name) = &config.civil_timezone {
        let tz = name
            .parse::<chrono_tz::Tz>()
            .map_err(|_| HaresError::Io(format!("invalid civil timezone: {name}")))?;
        return Ok(DstRule::Iana(tz));
    }
    if config.daylight_saving == hares_input::DaylightSavingMode::Off {
        return Ok(DstRule::None);
    }
    match site.dst_observed {
        Some(true) => {
            let window = match site.dst_window {
                Some(window) => window,
                None => match &weather_meta.dst_dates {
                    WeatherDstDates::Fixed(window) => *window,
                    WeatherDstDates::Unsupported(rule) => {
                        return Err(HaresError::Io(format!(
                            "the home declares <DSTObserved>true</DSTObserved> without explicit \
                             DST dates, and the weather file's daylight-saving rule ({rule}) is \
                             not a fixed month/day window HARES can apply; supply the DST begin \
                             and end dates in the HPXML or set daylight_saving = \"off\""
                        )));
                    }
                    WeatherDstDates::Absent => DstWindow::US_DEFAULT,
                },
            };
            Ok(DstRule::FixedDateWindow(window))
        }
        Some(false) | None => Ok(DstRule::None),
    }
}

/// Reads a home's site UTC offset from its inputs the way the built
/// dwelling resolves it: the HPXML document's `Site` and the weather
/// file's header (the same read-only-header functions the full parsers
/// call, with no schedule, no defaults tree and no weather row read) and
/// the config's site-location override through `resolve_site_location`,
/// the offset hours converted with the blueprint's checked conversion.
/// The fleet's alignment pre-pass resolves every home's offset through
/// [`site_offset_cached_with_diagnostics`], the cached, diagnostics-returning
/// twin of this, before the first home runs.
///
/// # Errors
///
/// [`HaresError`] when the site or the weather header cannot be read, or
/// the resolved offset is not a finite offset within [-14, 14] h.
pub fn site_offset(config: &DwellingConfig) -> Result<FixedOffset, HaresError> {
    site_offset_from_inputs(
        &config.hpxml,
        &config.weather,
        &config.settings.sim_config.site_location,
    )
}

/// Resolve an external weather configuration's explicit site, failing closed
/// when a non-empty [`hares_input::SiteLocationOverride`] would otherwise be
/// silently ignored: external weather owns its site, so combining it with
/// `SimulationConfig.site_location` is a contradiction.
fn external_site_location(
    config: &hares_input::ExternalWeatherConfig,
    override_location: &hares_input::SiteLocationOverride,
) -> Result<SiteLocation, HaresError> {
    if !override_location.is_empty() {
        return Err(HaresError::Dwelling(
            "ExternalWeatherConfig owns its explicit SiteLocation and cannot be combined \
             with a non-empty SimulationConfig.site_location override"
                .to_string(),
        ));
    }
    Ok(config.site_location)
}

/// The site-offset resolution over one home's inputs directly: the same
/// read `site_offset` runs on a config's fields, for a caller that
/// resolves the offset before it has built the config (the ResStock
/// fleet's constructor, which sets every home's start from the offset
/// the config will then carry).
///
/// # Errors
///
/// [`HaresError`] when the site or the weather header cannot be read, or
/// the resolved offset is not a finite offset within [-14, 14] h.
pub fn site_offset_from_inputs(
    hpxml: &InputSource,
    weather: &WeatherInput,
    override_location: &hares_input::SiteLocationOverride,
) -> Result<FixedOffset, HaresError> {
    if let Some(config) = weather.external_config() {
        return checked_offset(external_site_location(config, override_location)?.utc_offset_h);
    }
    let site = hares_input::read_site_input(hpxml)
        .map_err(|err| HaresError::Io(format!("HPXML site read failed: {err}")))?;
    let weather_meta = hares_input::read_weather_meta_input(weather)
        .map_err(|err| HaresError::Io(format!("weather header read failed: {err}")))?;
    let resolution = resolve_offset_from_headers(&site, &weather_meta, override_location);
    hares_input::emit_site_diagnostics(&resolution.diagnostics);
    resolution.offset
}

/// One home's site-offset resolution for the fleet's alignment pre-pass:
/// the resolved offset (or the failure the home's own run repeats) and the
/// site-location diagnostics the resolution produced, in emission order.
///
/// The pre-pass resolves every home on a worker thread, where no tracing
/// event may be written, and emits each resolution's diagnostics serially
/// in entry order. A failed site or header read carries no diagnostics; a
/// resolved location carries at least its announce event, even when the
/// offset check then fails.
#[derive(Debug)]
#[must_use]
pub struct SiteOffsetResolution {
    /// The home's UTC offset, or the cause its run repeats.
    pub offset: Result<FixedOffset, HaresError>,
    /// The site-location diagnostics the resolution produced, in order.
    pub diagnostics: Vec<hares_input::SiteDiagnostic>,
}

/// The offset resolution from an already-read site and weather header: the
/// one body `site_offset_from_inputs` and
/// [`site_offset_cached_with_diagnostics`] share, so the fleet pre-pass and
/// the direct path cannot diverge.
fn resolve_offset_from_headers(
    site: &hares_input::hpxml::Site,
    weather_meta: &hares_input::WeatherMeta,
    override_location: &hares_input::SiteLocationOverride,
) -> SiteOffsetResolution {
    let (location, diagnostics) =
        hares_input::resolve_site_location_with_diagnostics(site, weather_meta, override_location);
    SiteOffsetResolution {
        offset: checked_offset(location.utc_offset_h),
        diagnostics,
    }
}

/// The site-offset resolution over a home's inputs through the pre-pass's
/// shared cache: the site and the weather header are read once per unique
/// source, and the resolution's diagnostics are returned typed rather than
/// emitted, so a worker thread writes no tracing event.
///
/// The returned resolution's `offset` is `Err` when the site or the weather
/// header cannot be read, or the resolved offset is not a finite offset
/// within [-14, 14] h.
pub fn site_offset_cached_with_diagnostics(
    cache: &hares_input::SiteMetaCache,
    hpxml: &InputSource,
    weather: &WeatherInput,
    override_location: &hares_input::SiteLocationOverride,
) -> SiteOffsetResolution {
    if let Some(config) = weather.external_config() {
        return SiteOffsetResolution {
            offset: external_site_location(config, override_location)
                .and_then(|site| checked_offset(site.utc_offset_h)),
            diagnostics: Vec::new(),
        };
    }
    let site = match cache.site(hpxml) {
        Ok(site) => site,
        Err(err) => {
            return SiteOffsetResolution {
                offset: Err(HaresError::Io(format!("HPXML site read failed: {err}"))),
                diagnostics: Vec::new(),
            };
        }
    };
    let weather_meta = match cache.weather_meta(weather) {
        Ok(weather_meta) => weather_meta,
        Err(err) => {
            return SiteOffsetResolution {
                offset: Err(HaresError::Io(format!("weather header read failed: {err}"))),
                diagnostics: Vec::new(),
            };
        }
    };
    resolve_offset_from_headers(&site, &weather_meta, override_location)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwelling::{DwellingConfig, DwellingSettings};
    use hares_input::{DefaultsSource, InputSource, SimulationConfig, WeatherInput};
    use hares_types::FuelType;
    use serde_json::{Map, Value, json};
    use std::path::PathBuf;

    /// The parity fixture every test here builds its blueprint over. It
    /// carries an ASHP; the tests add their own programmatic DX specs beside
    /// it under distinct instance names.
    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn fixture_home() -> PathBuf {
        fixture_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
    }

    fn builder() -> DwellingBlueprintBuilder {
        builder_at("2024-02-27T00:00:00-07:00", Duration::seconds(7200))
    }

    fn builder_at(start_time: &str, duration: Duration) -> DwellingBlueprintBuilder {
        let home = fixture_home();
        let mut sim_config = SimulationConfig::from_toml(
            "start_time = \"2024-02-27T00:00:00-07:00\"\nduration = 7200\ntime_res = 900\nwarmup = \"disabled\"\n",
        )
        .expect("the window's sim config parses");
        sim_config.start_time =
            DateTime::parse_from_rfc3339(start_time).expect("the window's start time parses");
        sim_config.duration = duration;
        DwellingBlueprintBuilder::from_config(DwellingConfig {
            hpxml: InputSource::Path(home.join("building.xml")),
            schedule: Some(InputSource::Path(home.join("schedule.csv"))),
            weather: WeatherInput::Path(fixture_root().join("data/examples/USA_CO_Denver.epw")),
            defaults: DefaultsSource::directory(fixture_root().join("python/hares/defaults")),
            settings: DwellingSettings::new(sim_config, None, 1, None),
            zone_manifest: None,
        })
        .expect("the blueprint builds")
    }

    fn natural_ventilation_control() -> hares_input::NaturalVentilationControlConfig {
        hares_input::NaturalVentilationOverride {
            mode: hares_input::NaturalVentilationMode::ForcedOpen,
            ..Default::default()
        }
        .resolve()
        .expect("the forced-open override resolves")
    }

    /// `DwellingBlueprintBuilder::set_natural_ventilation` inserts and clears
    /// the override without marking the blueprint edited: the override
    /// travels in `overrides.json`, so it is not an equipment mutation.
    #[test]
    fn set_natural_ventilation_inserts_and_clears_without_marking_edited() {
        let mut builder = builder();
        assert!(!builder.blueprint_edited);
        let control = natural_ventilation_control();
        builder
            .set_natural_ventilation(Some(&control))
            .expect("the override inserts");
        assert!(
            !builder.blueprint_edited,
            "the override is not an equipment mutation"
        );
        let overrides = builder
            .settings
            .overrides
            .as_ref()
            .expect("the override map exists");
        assert_eq!(
            overrides.get(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY),
            Some(&serde_json::to_value(&control).expect("the config serializes")),
        );
        builder
            .set_natural_ventilation(None)
            .expect("the override clears");
        assert!(
            builder.settings.overrides.is_none(),
            "clearing the only override returns the map to its canonical absent state"
        );
    }

    /// `DwellingSettings::with_natural_ventilation` inserts the override and
    /// fails closed when the key is already present.
    #[test]
    fn with_natural_ventilation_rejects_a_duplicate_key() {
        let settings = builder().settings;
        let control = natural_ventilation_control();
        let settings = settings
            .with_natural_ventilation(&control)
            .expect("the override inserts");
        let err = settings
            .with_natural_ventilation(&control)
            .expect_err("a duplicate key is rejected");
        assert!(err.to_string().contains("already set"), "{err}");
    }

    /// A rejected update leaves the builder's previously declared overrides
    /// intact so the caller can handle the error and continue editing.
    #[test]
    fn rejected_natural_ventilation_update_preserves_existing_overrides() {
        let mut builder = builder();
        let control = natural_ventilation_control();
        builder
            .set_natural_ventilation(Some(&control))
            .expect("the initial override inserts");
        let before = builder.settings.overrides.clone();
        let invalid = hares_input::NaturalVentilationControlConfig {
            schedule: Some(hares_types::ScheduleSourceConfig::Constant(0.5)),
            ..control
        };

        let err = builder
            .set_natural_ventilation(Some(&invalid))
            .expect_err("an unserializable schedule is rejected");
        assert!(err.to_string().contains("does not serialize"), "{err}");
        assert_eq!(builder.settings.overrides, before);
    }

    fn dx_spec(name: &str, instance: &str, params: Map<String, Value>) -> EquipmentSpec {
        EquipmentSpec {
            distribution_system_idref: None,
            name: name.to_string(),
            instance_name: Some(instance.to_string()),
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

    fn two_speed_params() -> Map<String, Value> {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("efficiency_seer".to_string(), json!(16.0));
        params.insert("number_of_speeds".to_string(), json!(2));
        params.insert("speed_control_mode".to_string(), json!("two_speed"));
        params
    }

    /// `two_speed_params` with a zero declared load fraction: the fixture home
    /// already serves its axis at 1.0, so an added inspection-only system
    /// declares a zero fraction to keep the `(zone, axis)` aggregate valid.
    fn two_speed_params_zero_fraction() -> Map<String, Value> {
        let mut params = two_speed_params();
        params.insert("fraction_load_served".to_string(), json!(0.0));
        params
    }

    /// Adding a programmatic DX spec resolves its defaults at composition
    /// time: the rating supplies a two-stage ladder and a typed curve set,
    /// which the pre-build stage table reports.
    #[test]
    fn add_equipment_spec_resolves_dx_defaults_and_exposes_hvac_stage_table() {
        let mut builder = builder();
        builder
            .add_equipment_spec(dx_spec(
                "Air Conditioner",
                "Programmatic AC",
                two_speed_params(),
            ))
            .expect("the programmatic DX spec adds");

        let table = builder
            .hvac_stage_table("Programmatic AC")
            .expect("the composition-resolved spec exposes a stage table");
        assert_eq!(
            table.stage_capacity_ratios.as_ref().map(Vec::len),
            Some(2),
            "the rating resolves a two-stage capacity ladder"
        );
        assert_eq!(
            table.stage_capacities_w.as_ref().map(Vec::len),
            Some(2),
            "a declared capacity fills the absolute ladder"
        );
        assert_eq!(table.stage_eirs.len(), 2, "the rating supplies stage EIRs");
        assert!(
            table.curves.is_some(),
            "the resolver emits the default curve family"
        );
        assert!(!table.autosize, "the capacity was declared, not deferred");
    }

    /// The stage table is `None` for a missing name and for a non-DX unit the
    /// composition-time resolver does not own.
    #[test]
    fn hvac_stage_table_returns_none_for_missing_and_non_dx_equipment() {
        let mut builder = builder();
        assert!(
            builder.hvac_stage_table("No Such Equipment").is_none(),
            "an unknown name has no stage table"
        );

        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("efficiency_afue".to_string(), json!(0.8));
        builder
            .add_equipment_spec(dx_spec("Gas Furnace", "Programmatic Furnace", params))
            .expect("the non-DX spec adds");
        assert!(
            builder.hvac_stage_table("Programmatic Furnace").is_none(),
            "a non-DX unit exposes no stage table"
        );
    }

    /// An explicit ZIP sidecar on a caller-supplied typed config is the
    /// instance's own configuration, not an absent sidecar to replace with
    /// the class row during composition.
    #[test]
    fn add_equipment_spec_preserves_the_typed_configs_explicit_zip() {
        let config: hares_equipment::GasFurnaceConfig = serde_json::from_value(json!({
            "capacity_w": 10_000.0,
            "afue": 0.9,
            "zone_id": 1,
            // The fixture home already serves heating at 1.0; the added system
            // declares a zero fraction so the aggregate stays valid.
            "fraction_load_served": 0.0
        }))
        .expect("the typed furnace config deserializes");
        let mut typed = hares_equipment::EquipmentConfig::from_typed(
            "Explicit ZIP Furnace".to_string(),
            "Gas Furnace".to_string(),
            config,
        )
        .expect("the typed furnace config builds");
        let explicit = hares_physics::zip::ZipLoad {
            zp: 0.25,
            ip: 0.5,
            pp: 0.25,
            ..hares_physics::zip::zip_defaults_for_class("Gas Furnace")
                .expect("the furnace class row")
        };
        typed.zip = Some(explicit);
        let mut spec = dx_spec("Gas Furnace", "Explicit ZIP Furnace", Map::new());
        spec.typed_config = Some(typed);
        let mut builder = builder();
        builder
            .add_equipment_spec(spec)
            .expect("the explicitly configured furnace adds");

        let dwelling = builder.build().expect("the dwelling builds");
        let actual = dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == "Explicit ZIP Furnace")
            .and_then(|equipment| equipment.resolved_zip())
            .expect("the furnace publishes its resolved ZIP");
        assert_eq!(
            actual.zip, explicit,
            "composition must preserve the typed config's instance ZIP"
        );
    }

    /// A malformed curve payload on a caller-supplied typed config is a
    /// composition error, not a later panic in the inspection surface.
    #[test]
    fn add_equipment_spec_rejects_malformed_typed_curves() {
        let mut builder = builder();
        let config: hares_equipment::CentralAirConditionerConfig = serde_json::from_value(json!({
            "capacity_w": 24_000.0,
            "eir": 0.3
        }))
        .expect("the base typed config deserializes");
        let mut typed = hares_equipment::EquipmentConfig::from_typed(
            "Invalid AC".to_string(),
            "Air Conditioner".to_string(),
            config,
        )
        .expect("the base typed config builds");
        let hares_equipment::ConfigPayload::Typed { data, .. } = &mut typed.payload else {
            unreachable!("from_typed produces a typed payload")
        };
        data.as_object_mut()
            .expect("the typed payload is an object")
            .insert("curves".to_string(), json!({"stages": "not an array"}));
        let mut spec = dx_spec("Air Conditioner", "Invalid AC", Map::new());
        spec.typed_config = Some(typed);

        let err = builder
            .add_equipment_spec(spec)
            .expect_err("malformed typed curves fail at composition");
        assert!(
            err.to_string().contains("curves"),
            "the rejection names the malformed field: {err}"
        );
    }

    /// An autosized DX spec defers only the absolute capacities: the
    /// pre-build table reports the ratios and EIRs with no absolute ladder,
    /// and flags the deferral.
    #[test]
    fn autosized_hvac_stage_table_reports_ratios_without_capacities_before_build() {
        let mut builder = builder();
        let mut params = two_speed_params();
        // Python permits a scalar capacity beside autosize=true. It is not
        // the resolved ladder: autosizing will overwrite it during build.
        params.insert("autosize_cooling".to_string(), json!(true));
        builder
            .add_equipment_spec(dx_spec("Air Conditioner", "Autosized AC", params))
            .expect("the autosized DX spec adds");

        let table = builder
            .hvac_stage_table("Autosized AC")
            .expect("the autosized spec exposes a stage table");
        assert!(table.autosize, "the capacity is deferred to autosizing");
        assert!(
            table.stage_capacities_w.is_none(),
            "an autosized capacity has no absolute ladder before the build"
        );
        assert_eq!(
            table.stage_capacity_ratios.as_ref().map(Vec::len),
            Some(2),
            "the capacity-independent ratios are ready before the build"
        );
        assert_eq!(table.stage_eirs.len(), 2, "the stage EIRs are ready too");
    }

    /// The frozen blueprint exposes the same composition-resolved table as
    /// the builder.
    #[test]
    fn frozen_blueprint_exposes_the_composition_resolved_hvac_stage_table() {
        let mut builder = builder();
        builder
            .add_equipment_spec(dx_spec(
                "Air Conditioner",
                "Programmatic AC",
                two_speed_params(),
            ))
            .expect("the programmatic DX spec adds");
        let blueprint = builder.freeze().expect("the blueprint freezes");

        let table = blueprint
            .hvac_stage_table("Programmatic AC")
            .expect("the frozen blueprint exposes the stage table");
        assert_eq!(table.stage_capacity_ratios.as_ref().map(Vec::len), Some(2));
        assert_eq!(table.stage_capacities_w.as_ref().map(Vec::len), Some(2));
        assert!(table.curves.is_some());
    }

    /// A built dwelling reports the post-autosize ladder: the deferred
    /// capacity is filled while the table still flags the deferral.
    #[test]
    fn built_dwelling_hvac_stage_table_reports_the_autosized_ladder() {
        let mut builder = builder();
        let mut params = two_speed_params_zero_fraction();
        params.insert("autosize_cooling".to_string(), json!(true));
        builder
            .add_equipment_spec(dx_spec("Air Conditioner", "Autosized AC", params))
            .expect("the autosized DX spec adds");
        let dwelling = builder.build().expect("the dwelling builds");

        let table = dwelling
            .hvac_stage_table("Autosized AC")
            .expect("the built dwelling exposes the stage table");
        assert!(table.autosize, "the table still reports the deferral");
        assert!(
            table
                .stage_capacities_w
                .as_ref()
                .is_some_and(|caps| caps.len() == 2),
            "autosizing fills the absolute ladder"
        );
        assert_eq!(table.stage_capacity_ratios.as_ref().map(Vec::len), Some(2));
        assert!(
            dwelling.hvac_stage_table("No Such Equipment").is_none(),
            "an unknown name has no stage table on the dwelling either"
        );
        // The fixture's own HPXML DX equipment is inspectable through the
        // same surface: the table is not limited to programmatic specs.
        dwelling
            .hvac_stage_table("ASHP Cooler")
            .expect("the fixture's HPXML cooler exposes a stage table");
    }

    /// A measured-EIR mini-split without a seasonal rating uses the same
    /// shipped fallback ratios as the equipment, before and after autosizing.
    #[test]
    fn autosized_mini_split_rating_miss_exposes_the_fallback_stage_table() {
        let expected_ratios =
            hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS.to_vec();
        let mut builder = builder();
        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("speed_control_mode".to_string(), json!("variable_speed"));
        params.insert("fraction_load_served".to_string(), json!(0.0));
        builder
            .add_equipment_spec(dx_spec("MSHP Cooler", "Autosized MSHP", params))
            .expect("the measured-EIR mini-split resolves without a seasonal rating");

        let table = builder
            .hvac_stage_table("Autosized MSHP")
            .expect("the autosized mini-split exposes a stage table");
        assert!(table.stage_capacities_w.is_none());
        assert_eq!(table.stage_capacity_ratios, Some(expected_ratios.clone()));

        let dwelling = builder
            .build()
            .expect("the mini-split autosizes and builds");
        let table = dwelling
            .hvac_stage_table("Autosized MSHP")
            .expect("the built mini-split exposes a stage table");
        assert_eq!(table.stage_capacity_ratios, Some(expected_ratios));
        assert_eq!(
            table.stage_capacities_w.as_ref().map(Vec::len),
            Some(4),
            "autosizing fills every fallback stage's absolute capacity"
        );
    }

    /// A typed standalone mini-split keeps its system type and electrical bus
    /// sidecar through composition and the autosize rebuild.
    #[test]
    fn typed_autosized_mini_split_preserves_runtime_configuration() {
        let config: hares_equipment::CentralAirConditionerConfig = serde_json::from_value(json!({
            "capacity_w": 24_000.0,
            "eir": 0.3,
            "system_type": "mini-split",
            // The fixture home already serves cooling at 1.0; the added system
            // declares a zero fraction so the aggregate stays valid.
            "fraction_load_served": 0.0
        }))
        .expect("the typed mini-split config deserializes");
        let mut spec = dx_spec("Air Conditioner", "Typed Autosized MSHP", Map::new());
        spec.parameters
            .insert("autosize_cooling".to_string(), json!(true));
        // The fixture home already serves cooling at 1.0; the added system
        // declares a zero fraction so the `(zone, axis)` aggregate stays valid.
        spec.parameters
            .insert("fraction_load_served".to_string(), json!(0.0));
        let mut typed = hares_equipment::EquipmentConfig::from_typed(
            "Typed Autosized MSHP".to_string(),
            "Air Conditioner".to_string(),
            config,
        )
        .expect("the typed mini-split config builds");
        typed.electrical_bus_id = hares_types::BusId(1);
        spec.typed_config = Some(typed);
        let expected_ratios =
            hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS.to_vec();
        let mut builder = builder();
        builder
            .add_equipment_spec(spec)
            .expect("the typed autosized mini-split resolves");
        assert_eq!(
            builder
                .hvac_stage_table("Typed Autosized MSHP")
                .expect("the pre-build mini-split has a stage table")
                .stage_capacity_ratios,
            Some(expected_ratios.clone())
        );

        let dwelling = builder
            .build()
            .expect("the typed mini-split autosizes and builds");
        let table = dwelling
            .hvac_stage_table("Typed Autosized MSHP")
            .expect("the built mini-split has a stage table");
        assert_eq!(table.stage_capacity_ratios, Some(expected_ratios));
        let capacities = table
            .stage_capacities_w
            .expect("autosizing fills the fallback ladder");
        assert_eq!(capacities.len(), 4);
        let rated_capacity = dwelling
            .resolved_model()
            .equipment
            .iter()
            .find(|equipment| equipment.name == "Typed Autosized MSHP")
            .and_then(|equipment| {
                equipment
                    .parameters
                    .iter()
                    .find(|parameter| parameter.name == "rated_capacity_w")
            })
            .expect("the assembled mini-split reports its top-stage capacity");
        assert_eq!(
            rated_capacity.value.to_bits(),
            capacities[capacities.len() - 1].to_bits(),
            "the runtime and inspection ladders end at the same capacity"
        );
        let assembled = dwelling
            .equipment()
            .iter()
            .find(|equipment| equipment.descriptor().name == "Typed Autosized MSHP")
            .expect("the assembled mini-split");
        assert_eq!(
            assembled.electrical_bus_id(),
            hares_types::BusId(1),
            "composition and autosizing must preserve the typed instance's bus"
        );
    }

    /// Autosized typed equipment assembled through the blueprint builder keeps
    /// caller-supplied scalar and nested typed fields across the autosize
    /// rebuild and reports the same behaviour from the built equipment.
    #[test]
    fn autosized_typed_equipment_preserves_scalar_and_nested_fields_through_assembly() {
        use hares_equipment::{CentralAirConditionerConfig, HeatPumpHeaterConfig};
        use hares_types::{
            HumidityAccumulator, OperatingMode, PortSlots, ThermalAccumulator, telemetry_keys as tk,
        };

        let mut builder = builder();
        builder.remove_equipment_by_end_use(&[EndUse::HVAC_HEATING, EndUse::HVAC_COOLING]);

        let ac_typed: CentralAirConditionerConfig = serde_json::from_value(json!({
            "zone_id": 1,
            "capacity_w": 12_000.0,
            "eir": 0.30,
            "number_of_speeds": 1,
            "airflow_m3_s_per_w": 4.5e-5,
            "fan_power_w": 0.0,
            "setpoint": {"heating_setpoint_c": 18.0, "cooling_setpoint_c": 24.0},
            "hysteresis_c": 1.0,
            "fraction_load_served": 1.0,
            "startup_cd": 0.12,
            "min_oat_compressor_cooling_c": 4.0,
            "duct": {"dse_cool": 0.82},
            "economizer": {
                "changeover_setpoint_c": 13.5,
                "damper": {
                    "minimum_oa_flow_m3_s": 0.04,
                    "design_oa_flow_m3_s": 0.35,
                    "max_oa_dew_point_c": 28.0,
                    "min_oa_temp_c": -15.0
                }
            }
        }))
        .expect("the typed AC config deserializes");
        let mut ac_spec = dx_spec("Air Conditioner", "Typed Autosized AC", Map::new());
        ac_spec
            .parameters
            .insert("autosize_cooling".to_string(), json!(true));
        ac_spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Typed Autosized AC".to_string(),
                "Air Conditioner".to_string(),
                ac_typed,
            )
            .expect("the typed AC config builds"),
        );
        builder
            .add_equipment_spec(ac_spec)
            .expect("the typed autosized AC resolves");

        let heater_typed: HeatPumpHeaterConfig = serde_json::from_value(json!({
            "zone_id": 1,
            "heating_capacity_w": 10_000.0,
            "heating_eir": 0.33,
            "backup_capacity_w": 5_000.0,
            "backup_eir": 1.0,
            "number_of_speeds": 1,
            "airflow_m3_s_per_w": 4.0e-5,
            "fan_power_w": 0.0,
            "setpoint": {"heating_setpoint_c": 21.0, "cooling_setpoint_c": 26.0},
            "hysteresis_c": 1.0,
            "fraction_heating_load_served": 1.0,
            "defrost_control": "Timed",
            "defrost_strategy": "Resistive",
            "defrost_power_w": 350.0,
            "resistive_defrost_capacity_w": 150.0,
            "defrost_time_fraction": 0.5,
            "duct": {"dse_heat": 0.85}
        }))
        .expect("the typed heater config deserializes");
        let mut heater_spec = dx_spec("ASHP Heater", "Typed Autosized Heater", Map::new());
        heater_spec
            .parameters
            .insert("heating_efficiency".to_string(), json!(1.0));
        heater_spec
            .parameters
            .insert("autosize_heating".to_string(), json!(true));
        heater_spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                "Typed Autosized Heater".to_string(),
                "ASHP Heater".to_string(),
                heater_typed,
            )
            .expect("the typed heater config builds"),
        );
        builder
            .add_equipment_spec(heater_spec)
            .expect("the typed autosized heater resolves");

        let mut dwelling = builder
            .build()
            .expect("the typed equipment autosizes and builds");

        let ac_index = dwelling
            .equipment
            .iter()
            .position(|eq| eq.descriptor().name == "Typed Autosized AC")
            .expect("the typed AC is assembled");
        let heater_index = dwelling
            .equipment
            .iter()
            .position(|eq| eq.descriptor().name == "Typed Autosized Heater")
            .expect("the typed heater is assembled");

        assert!(
            dwelling.equipment[ac_index]
                .telemetry()
                .contains_key(tk::ECONOMIZER_OA_DAMPER_POSITION),
            "the nested economizer config must survive assembly"
        );

        let base_env = dwelling.latest_env().clone();
        let make_env = |zone_temp_c: f64, outdoor_temp_c: f64| {
            let mut env = base_env.clone();
            env.weather.outdoor_temp_c = outdoor_temp_c;
            for zone in &mut env.zones {
                zone.temperature_c = zone_temp_c;
            }
            env
        };
        let cold_cooling_env = make_env(30.0, 2.0);
        let ac = &mut dwelling.equipment[ac_index];
        ac.prepare_control(&cold_cooling_env);
        assert!(
            !ac.preview_hvac_call(&cold_cooling_env),
            "the preserved min_oat_compressor_cooling_c of 4.0 C must lock out cooling at 2.0 C"
        );

        let warm_cooling_env = make_env(30.0, 20.0);
        ac.prepare_control(&warm_cooling_env);
        assert_eq!(ac.update_control(&warm_cooling_env), OperatingMode::Cooling);
        let mut ac_ports = PortSlots {
            thermal: base_env
                .zones
                .iter()
                .map(|zone| ThermalAccumulator::new(zone.id))
                .collect(),
            humidity: base_env
                .zones
                .iter()
                .map(|zone| HumidityAccumulator::new(zone.id))
                .collect(),
            ..PortSlots::default()
        };
        ac.step(
            &warm_cooling_env,
            std::time::Duration::from_secs(60),
            &mut ac_ports,
        )
        .expect("the assembled AC steps");
        let duct_loss_w = ac
            .telemetry()
            .get(tk::DUCT_LOSS_W)
            .expect("the AC publishes duct loss");
        assert!(
            duct_loss_w > 0.0,
            "the preserved duct.dse_cool of 0.82 must report duct loss, got {duct_loss_w} W"
        );

        let heating_env = make_env(16.0, 0.0);
        let heater = &mut dwelling.equipment[heater_index];
        heater.prepare_control(&heating_env);
        assert!(matches!(
            heater.update_control(&heating_env),
            OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
        ));
        let mut heater_ports = PortSlots {
            thermal: base_env
                .zones
                .iter()
                .map(|zone| ThermalAccumulator::new(zone.id))
                .collect(),
            ..PortSlots::default()
        };
        heater
            .step(
                &heating_env,
                std::time::Duration::from_secs(900),
                &mut heater_ports,
            )
            .expect("the assembled heater steps");
        let defrost_extra = heater
            .telemetry()
            .get(tk::DEFROST_EXTRA_POWER_W)
            .expect("the heater publishes defrost extra power");
        assert!(
            (defrost_extra - 250.0).abs() < 1e-6,
            "the preserved Timed/Resistive defrost draw (350 W plus 150 W at a 0.5 time fraction) must be 250 W, got {defrost_extra} W"
        );
        let duct_loss_w = heater
            .telemetry()
            .get(tk::DUCT_LOSS_W)
            .expect("the heater publishes duct loss");
        assert!(
            duct_loss_w > 0.0,
            "the preserved duct.dse_heat of 0.85 must report duct loss, got {duct_loss_w} W"
        );
    }

    /// Resolution warnings from a programmatic DX spec reach the same
    /// caller-visible construction log as warnings from HPXML resolution.
    #[test]
    fn add_equipment_spec_collects_dx_resolution_warnings() {
        let mut builder = builder();
        builder
            .add_equipment_spec(dx_spec(
                "MSHP Cooler",
                "Programmatic MSHP",
                two_speed_params_zero_fraction(),
            ))
            .expect("the downsampled mini-split resolves with a warning");
        builder
            .add_equipment_spec(dx_spec(
                "MSHP Cooler",
                "Programmatic MSHP",
                two_speed_params(),
            ))
            .expect_err("a duplicate name is rejected");
        let mut dwelling = builder.build().expect("the dwelling builds");

        let warnings: Vec<_> = dwelling
            .take_warnings()
            .into_iter()
            .filter(|warning| warning.message.contains("equipment 'MSHP Cooler'"))
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "the programmatic resolver contributes one consolidated warning: {warnings:?}"
        );
        assert!(
            warnings[0].message.contains("downsampled")
                && warnings[0].message.contains("ASHP Cooler Double_1..2"),
            "the warning retains the resolver's cause and curve fallback: {}",
            warnings[0]
        );
    }

    /// Removing a built DX unit also removes its inspection entry: the
    /// post-build surface follows the live roster rather than reporting a
    /// stage table for equipment that is no longer present.
    #[test]
    fn removing_dx_equipment_removes_its_hvac_stage_table() {
        let mut builder = builder();
        builder
            .add_equipment_spec(dx_spec(
                "Air Conditioner",
                "Programmatic AC",
                two_speed_params_zero_fraction(),
            ))
            .expect("the programmatic DX spec adds");
        let mut dwelling = builder.build().expect("the dwelling builds");
        assert!(dwelling.hvac_stage_table("Programmatic AC").is_some());

        dwelling
            .remove_equipment("Programmatic AC")
            .expect("the DX unit removes from the live roster");
        assert!(
            dwelling.hvac_stage_table("Programmatic AC").is_none(),
            "a removed unit has no stage table"
        );
    }

    /// Replacing a DX unit with a detached spec-backed unit under the same
    /// display name restores the donor's inspection table rather than
    /// serving the evicted unit's table or dropping the donor's metadata.
    #[test]
    fn replacing_dx_equipment_restores_the_donor_hvac_stage_table() {
        let mut builder = builder();
        builder
            .add_equipment_spec(dx_spec(
                "Air Conditioner",
                "Programmatic AC",
                two_speed_params_zero_fraction(),
            ))
            .expect("the programmatic DX spec adds");
        let mut dwelling = builder.build().expect("the dwelling builds");
        let mut replacement = dwelling
            .remove_equipment("ASHP Cooler")
            .expect("the fixture cooler leaves before its name is reused");
        replacement.rename("Programmatic AC".to_string());

        dwelling
            .replace_equipment("Programmatic AC", replacement)
            .expect("the trait-object replacement accepts the reused name");
        assert!(
            dwelling.hvac_stage_table("Programmatic AC").is_some(),
            "the detached donor's stage table is restored with the replacement"
        );
        assert!(
            dwelling.hvac_stage_table("ASHP Cooler").is_none(),
            "the removed fixture unit has no stale table either"
        );
    }

    /// A dwelling built from a custom multi-stage curve set (with per-stage
    /// bounds) checkpoints and restores into a continuation that matches the
    /// uninterrupted run, with the rebuilt stage table matching too. The
    /// checkpoint version and schema are untouched: the stage table lives on
    /// the dwelling, not in `DwellingCheckpoint`.
    #[test]
    fn custom_curve_dwelling_checkpoint_round_trips() {
        let custom_curves = json!({
            "stages": [
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.6, "ff_max": 1.2}
                },
                {
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "bounds": {"ff_min": 0.7, "ff_max": 1.3}
                }
            ],
            "bounds": {"x1_min_c": 10.0, "x1_max_c": 30.0, "x2_min_c": 20.0, "x2_max_c": 50.0}
        });
        let build = || {
            let mut builder = builder_at("2024-06-01T12:00:00-07:00", Duration::days(1));
            // Start the only cooler against a setpoint below the initial zone
            // so the checkpoint captures active custom-curve state.
            builder.settings.overrides = Some(json!({
                "Air Conditioner": {"setpoint": {"cooling_setpoint_c": 15.0}}
            }));
            builder
                .remove_equipment("ASHP Cooler")
                .expect("the fixture's stock cooler leaves the custom AC as the only cooler");
            let mut params = two_speed_params();
            params.insert("curves".to_string(), custom_curves.clone());
            builder
                .add_equipment_spec(dx_spec("Air Conditioner", "Custom Curve AC", params))
                .expect("the custom-curve DX spec adds");
            builder.build().expect("the custom-curve dwelling builds")
        };

        let custom_ac_running = |dwelling: &crate::Dwelling| {
            dwelling.equipment().iter().any(|equipment| {
                equipment.descriptor().name == "Custom Curve AC"
                    && equipment
                        .nominal_electric_draw_w()
                        .is_some_and(|power| power > 0.0)
            })
        };
        let mut continuous = build();
        for _ in 0..96 {
            continuous.step().expect("the continuous run steps");
            if custom_ac_running(&continuous) {
                break;
            }
        }
        assert!(
            custom_ac_running(&continuous),
            "the custom-curve AC must operate before the checkpoint: zones={:?}, equipment={:?}",
            continuous.latest_env().zones,
            continuous
                .equipment()
                .iter()
                .find(|equipment| equipment.descriptor().name == "Custom Curve AC")
                .map(|equipment| equipment.telemetry())
        );
        let checkpoint = continuous.save_checkpoint().expect("the run checkpoints");

        let mut restored = build();
        restored
            .load_checkpoint(checkpoint)
            .expect("the checkpoint restores into a fresh build");
        let restored_steps: Vec<_> = (0..3)
            .map(|_| restored.step().expect("the restored run steps"))
            .collect();
        let continuous_steps: Vec<_> = (0..3)
            .map(|_| continuous.step().expect("the continuous run steps on"))
            .collect();

        assert_eq!(
            restored_steps, continuous_steps,
            "the custom-curve run continues bit-identically after checkpoint restore"
        );
        assert_eq!(
            restored.hvac_stage_table("Custom Curve AC"),
            continuous.hvac_stage_table("Custom Curve AC"),
            "the rebuilt stage table matches the continuous run's"
        );
    }

    /// Registering a host-equipment factory marks the blueprint edited, and
    /// the factory list survives `refrozen()` (the seeded rebuild path), so a
    /// seeded build still assembles the host equipment.
    #[test]
    fn custom_equipment_factories_survive_refrozen() {
        use crate::dwelling::testing::TestEquipment;
        use hares_types::ControlCapabilities;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut builder = builder();
        let invocations = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&invocations);
        builder.add_custom_equipment_factory(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TestEquipment::new(
                "Host Equipment",
                ControlCapabilities::empty(),
            )) as Box<dyn Equipment>)
        }));
        let blueprint = builder.freeze().expect("the blueprint freezes");
        assert!(
            blueprint.blueprint_edited,
            "registering a factory marks the blueprint edited"
        );

        let refrozen = blueprint.refrozen(7).expect("the blueprint refreezes");
        assert!(
            refrozen.blueprint_edited,
            "the edited marker survives the seeded rebuild"
        );
        let dwelling = refrozen.build().expect("the refrozen blueprint builds");
        assert!(
            dwelling
                .equipment()
                .iter()
                .any(|eq| eq.descriptor().name == "Host Equipment"),
            "the refrozen assembly invokes the factory"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            1,
            "the refrozen assembly invokes the factory exactly once"
        );
    }

    /// Every ResStock 2025.1 home resolves its HPXML service panel through
    /// the real blueprint builder, yielding the corpus's exact ampacity
    /// histogram with no fabricated busbar rating.
    #[test]
    fn blueprint_resolves_the_resstock_panel_ampacity_histogram() {
        use hares_input::{
            ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedSchedule, ParsedWeather,
        };
        use std::collections::BTreeMap;

        let resstock = fixture_root().join("tests/fixtures/resstock/2025.1");
        fn collect_homes(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
                .expect("fixture directory reads")
                .map(|entry| entry.expect("fixture entry reads").path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    collect_homes(&path, out);
                } else if path.file_name().and_then(|name| name.to_str()) == Some("home.xml") {
                    out.push(path);
                }
            }
        }
        let mut homes = Vec::new();
        collect_homes(&resstock, &mut homes);
        assert_eq!(homes.len(), 20, "the ResStock 2025.1 corpus size is pinned");

        let defaults = Arc::new(
            ParsedDefaults::parse(&DefaultsSource::directory(
                fixture_root().join("python/hares/defaults"),
            ))
            .expect("the defaults tree parses"),
        );
        let weather = Arc::new(
            ParsedWeather::parse(&WeatherInput::Path(
                resstock.join("weather/G0600770_2018.csv"),
            ))
            .expect("the shared weather parses"),
        );
        let schedule = Arc::new(
            ParsedSchedule::parse(
                &InputSource::Path(resstock.join("bldg0000007/in.schedules.csv")),
                Some(weather.meta()),
            )
            .expect("the shared schedule parses"),
        );
        let sim_config = SimulationConfig::from_toml(
            "start_time = \"2018-01-01T00:00:00-08:00\"\nduration = 600\n\
             time_res = 60\nwarmup = \"disabled\"\n",
        )
        .expect("the sim config parses");

        let mut histogram: BTreeMap<u32, usize> = BTreeMap::new();
        for home in &homes {
            let parsed = ParsedHpxml::parse(&InputSource::Path(home.clone()))
                .unwrap_or_else(|err| panic!("{} parses: {err}", home.display()));
            let expected_rating = parsed.building().electric_panels[0]
                .max_current_rating_a
                .unwrap_or_else(|| panic!("{} declares a panel rating", home.display()));
            let inputs = ParsedInputs::from_handles(
                Arc::new(parsed),
                Some(Arc::clone(&schedule)),
                Arc::clone(&weather),
                Arc::clone(&defaults),
                None,
            )
            .expect("the parsed handles assemble");
            let builder = DwellingBlueprintBuilder::new(
                inputs,
                DwellingSettings::new(sim_config.clone(), None, 1, None),
            )
            .unwrap_or_else(|err| panic!("{} builds its blueprint: {err}", home.display()));
            let service = builder.electrical_service;
            assert_eq!(
                service.main_breaker_a,
                Some(expected_rating),
                "{} resolves its panel rating",
                home.display()
            );
            assert_eq!(service.busbar_rating_a, None, "{}", home.display());
            assert_eq!(
                service.phase,
                ServicePhase::SplitPhase,
                "{}",
                home.display()
            );
            assert_eq!(service.line_to_neutral_v, 120.0, "{}", home.display());
            assert_eq!(service.line_to_line_v, Some(240.0), "{}", home.display());
            *histogram.entry(expected_rating).or_default() += 1;
        }
        assert_eq!(
            histogram,
            BTreeMap::from([(100, 10), (125, 4), (200, 5), (300, 1)])
        );
    }
    #[test]
    fn numeric_hvac_binding_to_auxiliary_zone_fails_closed_with_one_indoor_zone() {
        let mut building = (*builder().building).clone();
        let mut garage = building.zones[0].clone();
        garage.key = hares_types::ZoneKey::from("parking");
        garage.kind = hares_types::SpaceKind::Garage;
        garage.conditioning = hares_types::Conditioning::Unconditioned;
        building.zones.push(garage);
        assert!(!building.is_multi_zone());
        let garage_id = building.zones.len();
        let mut spec = dx_spec("Gas Furnace", "Auxiliary furnace", Map::new());
        spec.parameters
            .insert("zone_id".to_string(), json!(garage_id));

        let err = validate_multi_zone_equipment_bindings(&building, &[spec])
            .expect_err("a numeric binding to the garage must fail closed");
        assert!(
            err.to_string().contains("non-indoor zone 'parking'"),
            "the error names the auxiliary target: {err}"
        );
    }

    #[test]
    fn exterior_and_outdoor_loads_stay_out_of_floor_area_apportionment() {
        let load_params = || {
            let mut params = Map::new();
            params.insert("annual_electric_j".to_string(), json!(1000.0));
            params
        };
        assert!(spec_allows_zone_apportionment(&dx_spec(
            "TV",
            "TV1",
            load_params()
        )));
        assert!(!spec_allows_zone_apportionment(&dx_spec(
            "Exterior Lighting",
            "ExtLight1",
            load_params()
        )));
        assert!(!spec_allows_zone_apportionment(&dx_spec(
            "Outdoor Plug Load",
            "OutdoorPlug1",
            load_params()
        )));
    }

    /// The cached IANA tail equals a direct scan of the full run's civil
    /// offsets, covers a two-hour zone transition, and repeated identical
    /// queries are served by the single-flight cache rather than rescanning.
    #[test]
    fn generated_schedule_tail_matches_the_full_iana_scan_and_caches() {
        use std::sync::atomic::Ordering;

        let rule_denver = DstRule::Iana("America/Denver".parse().expect("zone"));
        let rule_troll = DstRule::Iana("Antarctica/Troll".parse().expect("zone"));
        let start = DateTime::parse_from_rfc3339("2024-03-31T00:00:00+00:00").expect("start");
        let time_res = std::time::Duration::from_secs(900);
        let scan = |rule: DstRule, duration: Duration| {
            let step_secs = 900i64;
            let steps = duration.num_seconds() / step_secs;
            let mut max_offset = 3_600i64;
            for step in 0..steps {
                let at = start + Duration::seconds(step_secs * step);
                max_offset = max_offset.max(i64::from(rule.offset_seconds_at(at)));
            }
            Duration::seconds(max_offset)
        };
        for (rule, duration) in [
            (rule_denver, Duration::days(365)),
            (rule_troll, Duration::hours(24)),
        ] {
            let expected = scan(rule, duration);
            let before = SCHEDULE_TAIL_COMPUTATIONS.load(Ordering::Relaxed);
            let first = generated_schedule_tail(rule, start, duration, time_res, false);
            for _ in 0..1_000 {
                assert_eq!(
                    generated_schedule_tail(rule, start, duration, time_res, false),
                    first
                );
            }
            let after = SCHEDULE_TAIL_COMPUTATIONS.load(Ordering::Relaxed);
            assert_eq!(
                first, expected,
                "the cached tail must equal the full-run maximum offset"
            );
            assert!(
                after - before < 100,
                "repeated identical queries must hit the cache: {} computations for 1001 calls",
                after - before
            );
        }
        assert_eq!(
            generated_schedule_tail(rule_troll, start, Duration::hours(24), time_res, false,),
            Duration::seconds(7_200),
            "the two-hour zone transition extends the tail"
        );
    }

    /// A typical-year run that skips Feb 29 scans exactly its simulated
    /// steps. The skipped day shortens the step count; it does not add an
    /// extra civil day whose transition could inflate the schedule tail.
    #[test]
    fn generated_schedule_tail_stops_at_the_last_simulated_step_after_feb29_skip() {
        let rule = DstRule::Iana("Antarctica/Troll".parse().expect("zone"));
        let start = DateTime::parse_from_rfc3339("2024-02-28T00:00:00+00:00").expect("start");
        let duration = Duration::days(32);
        let time_res = std::time::Duration::from_secs(900);
        let mut clock = crate::SimClock::new(start, Duration::milliseconds(900), duration);
        clock.skip_feb29 = true;
        let mut expected = 3_600;
        for _ in 0..clock.total_steps() {
            expected = expected.max(i64::from(rule.offset_seconds_at(clock.current_time())));
            clock.next();
        }
        assert_eq!(
            expected, 3_600,
            "Troll's two-hour transition must fall just beyond the run"
        );
        assert_eq!(
            generated_schedule_tail(rule, start, duration, time_res, true),
            Duration::seconds(expected),
            "the scan must not continue through March 31 after the skipped day"
        );
    }

    #[test]
    fn blueprint_shared_memory_estimator_includes_inputs_and_resampled_handles() {
        let blueprint = builder().freeze().expect("the blueprint freezes");
        let inputs = blueprint.inputs().estimated_memory_bytes();
        let total = blueprint.estimated_shared_memory_bytes();
        assert!(inputs > 0);
        assert!(total > inputs);
        assert!(blueprint.resampled_schedule().estimated_memory_bytes() > 0);
        if let Some(weather) = blueprint.resampled_weather() {
            assert!(weather.estimated_memory_bytes() > 0);
        }
    }

    #[test]
    fn blueprint_shared_memory_estimator_counts_cloned_input_record_paths() {
        let blueprint = builder().freeze().expect("the blueprint freezes");
        let records = blueprint
            .input_records()
            .expect("config inputs carry records");
        let cloned_path_bytes = [&records.hpxml, &records.weather]
            .into_iter()
            .chain(records.schedule.as_ref())
            .map(|record| match &record.source {
                hares_input::InputRecordSource::Path(path) => path.as_os_str().len(),
                _ => 0,
            })
            .sum::<usize>();
        assert!(cloned_path_bytes > 0);
        let without_cloned_records = blueprint
            .inputs()
            .estimated_memory_bytes()
            .saturating_add(
                blueprint
                    .resampled_weather()
                    .map_or(0, |weather| weather.estimated_memory_bytes()),
            )
            .saturating_add(blueprint.resampled_schedule().estimated_memory_bytes())
            .saturating_add(
                blueprint
                    .zone_manifest()
                    .map_or(0, |manifest| manifest.estimated_memory_bytes()),
            );

        assert!(
            blueprint.estimated_shared_memory_bytes() >= without_cloned_records + cloned_path_bytes,
            "the blueprint's separately cloned record paths must be counted"
        );
    }
}
