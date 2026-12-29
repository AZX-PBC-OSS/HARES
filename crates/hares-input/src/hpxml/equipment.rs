//! HPXML equipment resolution into canonical OCHRE-style equipment specs.

use serde_json::{Map, Value, json};

use hares_equipment::ConfigPayload;
use hares_equipment::{EquipmentConfig, EquipmentTypedConfig};
use hares_types::BusId;
use hares_types::FuelType;
use hares_types::Warning;

use super::HpxmlError;
use super::data_patches::HpxmlDataPatches;

use super::building::Building;

use crate::defaults::{DefaultsStore, ZipLoad};

use super::resolve_der::{resolve_batteries, resolve_ev, resolve_generators, resolve_pv};
use super::resolve_hvac::resolve_hvac;
use super::resolve_loads::{
    default_gain_fractions, default_radiant_share, default_visible_share, resolve_scheduled_loads,
    resolve_ventilation,
};
use super::resolve_water_heater::resolve_water_heaters;

#[derive(Debug, Clone, PartialEq)]
pub struct EquipmentSpec {
    /// Equipment class name — identifies the equipment type for defaults lookup
    /// and registry instantiation.
    pub name: String,
    /// Per-instance display name. When `None`, `name` is used for display.
    pub instance_name: Option<String>,
    pub fuel_type: FuelType,
    pub parameters: Map<String, Value>,
    /// The caller's config overrides for a typed payload, apart from the
    /// bag: the bag mixes the resolver's machinery keys (autosize flags,
    /// duct inputs, schedule column indexes) with the serialized payload,
    /// and a key either channel may write cannot be diagnosed as a typo.
    /// Every key here must be a field the payload's schema reads (the
    /// reserved `equipment_id` aside); an unknown key is an error naming
    /// the equipment and the field when the spec is added to a blueprint
    /// or built. A raw spec (no typed config) keeps its config in
    /// `parameters` and carries no overrides.
    pub typed_overrides: Map<String, Value>,
    pub zip_params: Option<ZipLoad>,
    /// Typed config, populated for equipment types that have been migrated.
    /// When present, consumers should prefer this over raw `parameters`.
    pub typed_config: Option<hares_equipment::EquipmentConfig>,
    /// HPXML SystemIdentifier/@id from the source element, for cross-referencing.
    pub system_id: Option<String>,
    /// Canonical zone key this equipment instance serves. Retained alongside
    /// `system_id` so a multi-head system keeps both its condenser group and
    /// its served zone.
    pub zone_key: Option<hares_types::ZoneKey>,
    /// Ordered head-zone bindings of a `Multi Head Mini Split` composite.
    /// Empty for every other equipment class.
    pub head_zone_keys: Vec<hares_types::ZoneKey>,
    /// HPXML `DistributionSystem/@idref` the system references, for pairing
    /// furnace and central air-conditioner air handlers that share one
    /// distribution system.
    pub distribution_system_idref: Option<String>,
    /// HPXML RelatedHVACSystem/@idref from WaterHeatingSystem elements.
    pub related_hvac_idref: Option<String>,
    /// HPXML `<PrimarySystems>` designation: `"heating"` or `"cooling"` for the
    /// equipment designated as primary by `<PrimaryHeatingSystem>` or
    /// `<PrimaryCoolingSystem>`. `None` for non-primary equipment and for
    /// equipment types that do not participate in the primary-system mechanism
    /// (water heaters, PV, etc.).
    pub primary_role: Option<String>,
    /// The HPXML source-sequence rank this spec carries on its conditioning
    /// axis, when the resolver assigned one: the zero-based position of its
    /// HPXML system in OpenStudio-HPXML's `get_hpxml_hvac_systems` equipment order (see
    /// [`resolve_hvac`](super::resolve_hvac)). `None` for programmatic and
    /// non-HVAC equipment. Downstream sequential allocation orders a zone's
    /// systems by this rank so a multi-system dwelling dispatches in the
    /// source's precedence order.
    pub hvac_sequence_rank: Option<u32>,
    /// Distinct cooling-axis HPXML source-sequence rank for a dual-axis
    /// heating-system-backed `Ideal HVAC` spec whose heating rank sits in
    /// [`Self::hvac_sequence_rank`]. `None` for single-axis, programmatic,
    /// and non-HVAC specs.
    pub hvac_cooling_sequence_rank: Option<u32>,
    /// Whether this heating spec is a heat pump's separate HPXML backup
    /// (`<BackupSystem idref=...>`). The resolver sets it for the named
    /// heating system; the sequential-allocation planner excludes such a
    /// spec from its zone's non-backup aggregate. `false` for programmatic
    /// and non-HVAC equipment.
    pub hvac_is_backup: bool,
    /// Where the heating side's thermostat setpoints resolved from, set by
    /// the schedule resolution for every heating spec and `None` for every
    /// other (and for a heating spec whose config cannot carry the active
    /// source).
    pub heating_setpoint_source: Option<crate::setpoint_source::SetpointSource>,
    /// Where the cooling side's thermostat setpoints resolved from, set by
    /// the schedule resolution for every cooling spec and `None` for every
    /// other (and for a cooling spec whose config cannot carry the active
    /// source).
    pub cooling_setpoint_source: Option<crate::setpoint_source::SetpointSource>,
    /// The electrical bus this equipment is wired to, when a caller (a
    /// programmatic builder or a test) sets it directly. `None` leaves the
    /// equipment on [`BusId::MAIN`]; the reserved `"electrical_bus_id"`
    /// override key takes precedence over this field.
    pub electrical_bus_id: Option<BusId>,
}

impl EquipmentSpec {
    /// The name that identifies this equipment to a caller: its instance
    /// name when one is set, else its class name. Diagnostics and the
    /// `EquipmentConfig` display name read this.
    #[must_use]
    pub fn effective_instance_name(&self) -> &str {
        self.instance_name.as_deref().unwrap_or(&self.name)
    }

    /// The instance-qualified override key that reaches this equipment
    /// alone, when it has one: the instance name when it differs from the
    /// class name. A single-instance spec (`instance_name: None`, or an
    /// instance name equal to the class name) has no distinct key, so it
    /// never applies a duplicate instance layer.
    #[must_use]
    pub fn distinct_instance_name(&self) -> Option<&str> {
        self.instance_name
            .as_deref()
            .filter(|instance| *instance != self.name.as_str())
    }
}

/// The equipment the HPXML building describes, before any override: the
/// dwelling applies overrides, checked against what each equipment reads,
/// when it builds the equipment configs.
pub fn resolve_equipment(
    building: &Building,
    climate_zone_iecc: Option<&str>,
    site: Option<&crate::SiteLocation>,
    defaults: &DefaultsStore,
    data_patches: Option<&HpxmlDataPatches>,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<Vec<EquipmentSpec>, HpxmlError> {
    let mut specs = Vec::new();
    let details = &building.details_xml;

    resolve_hvac(building, site, defaults, &mut specs, warnings)?;
    resolve_water_heaters(
        building,
        climate_zone_iecc,
        defaults,
        &mut specs,
        data_patches,
        warnings,
    )?;
    resolve_pv(details, defaults, &mut specs, warnings)?;
    resolve_batteries(details, defaults, &mut specs)?;
    resolve_ev(details, defaults, &mut specs, warnings)?;
    resolve_generators(details, defaults, &mut specs)?;
    resolve_scheduled_loads(building, defaults, &mut specs, warnings)?;
    resolve_ventilation(building, details, defaults, &mut specs, warnings)?;

    resolve_loop_wiring(&mut specs)?;
    assign_instance_names(&mut specs);
    Ok(specs)
}

pub fn nested_update(base: &mut Map<String, Value>, overrides: &Map<String, Value>) {
    for (key, override_value) in overrides {
        nested_insert(base, key, override_value);
    }
}

/// The keys of internally tagged enums: a change in one switches the
/// variant, so the lower variant's sibling fields must not survive the
/// merge.
const INTERNAL_ENUM_TAG_KEYS: [&str; 3] = ["model", "kind", "type"];

/// The known externally tagged enum object fields: their single key is the
/// variant, so a different key replaces the variant whole.
const EXTERNAL_ENUM_OBJECT_KEYS: [&str; 2] = ["bms_mode", "base_mode"];

/// Whether merging `over` over `base` switches a tagged enum variant and so
/// must replace the object wholesale instead of deep-merging it. Covers the
/// internal tags (`model`, `kind`, `type`) and the externally tagged object
/// fields (`bms_mode`, `base_mode`). A malformed override object (zero or
/// multiple keys) replaces the lower value so it cannot disappear into that
/// variant; a malformed multi-key lower object is never collapsed.
fn tagged_variant_changed(key: &str, base: &Map<String, Value>, over: &Map<String, Value>) -> bool {
    if INTERNAL_ENUM_TAG_KEYS.iter().any(|tag| {
        matches!(
            (base.get(*tag), over.get(*tag)),
            (Some(Value::String(a)), Some(Value::String(b))) if a != b
        )
    }) {
        return true;
    }
    if EXTERNAL_ENUM_OBJECT_KEYS.contains(&key) {
        if over.len() != 1 {
            return true;
        }
        if base.len() == 1 {
            return base.keys().next() != over.keys().next();
        }
    }
    false
}

/// Sets `key` to `value` in `base`, merging an object into an object
/// already there key by key. A tagged enum variant change replaces the
/// object wholesale so stale lower-variant fields cannot survive.
pub fn nested_insert(base: &mut Map<String, Value>, key: &str, value: &Value) {
    match (base.get_mut(key), value) {
        (Some(Value::Object(base_obj)), Value::Object(override_obj))
            if !tagged_variant_changed(key, base_obj, override_obj) =>
        {
            nested_update(base_obj, override_obj);
        }
        _ => {
            base.insert(key.to_string(), value.clone());
        }
    }
}

/// The two spellings of the override that reaches every equipment.
pub const WILDCARD_OVERRIDE_KEYS: [&str; 2] = ["all", "*"];

/// The wildcard override: its spelling and its parameters.
pub type WildcardOverride<'a> = (&'static str, &'a Map<String, Value>);

/// One named override layer: its source key and its parameters.
pub type NamedOverride<'a> = (&'a str, &'a Map<String, Value>);

/// The override layers that reach one equipment, lowest first: the
/// wildcard that reaches every equipment, the equipment class's entry,
/// and the instance-qualified entry that reaches one unit.
#[derive(Clone, Copy, Debug, Default)]
pub struct OverrideLayers<'a> {
    pub wildcard: Option<WildcardOverride<'a>>,
    pub class: Option<NamedOverride<'a>>,
    pub instance: Option<NamedOverride<'a>>,
}

impl<'a> OverrideLayers<'a> {
    /// The named layers that target one equipment, ascending: class then
    /// instance. The wildcard, which reaches every equipment, is excluded.
    pub fn targeted(self) -> impl Iterator<Item = NamedOverride<'a>> {
        [self.class, self.instance].into_iter().flatten()
    }

    /// Every layer, lowest precedence first: wildcard, class, instance.
    pub fn all_ascending(self) -> impl Iterator<Item = NamedOverride<'a>> {
        self.wildcard.into_iter().chain(self.targeted())
    }

    /// Every layer, highest precedence first: instance, class, wildcard.
    pub fn all_descending(self) -> impl Iterator<Item = NamedOverride<'a>> {
        [self.instance, self.class]
            .into_iter()
            .flatten()
            .chain(self.wildcard)
    }
}

/// The wildcard of an override map: `all` or `*`, its one spelling.
///
/// # Errors
///
/// Both spellings, or a wildcard that is not an object of parameters.
pub fn wildcard_override(
    root: &Map<String, Value>,
) -> Result<Option<WildcardOverride<'_>>, hares_types::HaresError> {
    let mut found = None;
    for spelling in WILDCARD_OVERRIDE_KEYS {
        let Some(value) = root.get(spelling) else {
            continue;
        };
        if found.is_some() {
            return Err(hares_types::HaresError::Equipment(
                "equipment overrides give both 'all' and '*', two spellings of the \
                 override every equipment takes; give one"
                    .to_string(),
            ));
        }
        found = Some((spelling, override_object(spelling, value)?));
    }
    Ok(found)
}

/// Resolve the wildcard, class and instance layers of `root` that reach
/// one equipment, borrowing every source key from `root`.
fn resolve_override_layers<'a>(
    root: &'a Map<String, Value>,
    class_name: &str,
    instance_name: Option<&str>,
) -> Result<OverrideLayers<'a>, hares_types::HaresError> {
    let lookup = |key: &str| -> Result<Option<NamedOverride<'a>>, hares_types::HaresError> {
        root.get_key_value(key)
            .map(|(k, value)| Ok((k.as_str(), override_object(k.as_str(), value)?)))
            .transpose()
    };
    Ok(OverrideLayers {
        wildcard: wildcard_override(root)?,
        class: lookup(class_name)?,
        instance: instance_name.map(lookup).transpose()?.flatten(),
    })
}

/// The override layers of `root` that reach the equipment class `name`.
/// Source-compatible with the class-only layering: no instance layer is
/// resolved.
///
/// # Errors
///
/// As [`wildcard_override`], or an equipment entry that is not an object of
/// parameters.
pub fn override_layers<'a>(
    root: &'a Map<String, Value>,
    name: &str,
) -> Result<OverrideLayers<'a>, hares_types::HaresError> {
    resolve_override_layers(root, name, None)
}

/// The override layers of `root` that reach `spec`: the wildcard, its
/// class entry, and its instance-qualified entry when it has a distinct
/// instance name.
///
/// # Errors
///
/// As [`wildcard_override`], or an equipment entry that is not an object of
/// parameters.
pub fn override_layers_for_spec<'a>(
    root: &'a Map<String, Value>,
    spec: &EquipmentSpec,
) -> Result<OverrideLayers<'a>, hares_types::HaresError> {
    resolve_override_layers(root, &spec.name, spec.distinct_instance_name())
}

fn override_object<'a>(
    source: &str,
    value: &'a Value,
) -> Result<&'a Map<String, Value>, hares_types::HaresError> {
    value.as_object().ok_or_else(|| {
        hares_types::HaresError::Equipment(format!(
            "the '{source}' equipment override must be an object of parameters, got: {value}"
        ))
    })
}

pub(crate) fn build_spec(
    name: String,
    fuel_type: FuelType,
    mut parameters: Map<String, Value>,
    defaults: &DefaultsStore,
) -> EquipmentSpec {
    parameters.insert(
        "fuel_type".to_string(),
        Value::String(fuel_type_label(fuel_type)),
    );

    // Inject OCHRE-compatible default gain fractions when HPXML did not provide them.
    if !parameters.contains_key("sensible_gain_fraction")
        && let Some((sensible, latent)) = default_gain_fractions(&name, fuel_type)
    {
        parameters.insert("sensible_gain_fraction".to_string(), json!(sensible));
        if !parameters.contains_key("latent_gain_fraction") {
            parameters.insert("latent_gain_fraction".to_string(), json!(latent));
        }
    }
    // The radiant and visible parts are shares of the sensible fraction; the
    // load resolves them against its final sensible fraction, after every
    // override, so an overridden sensible fraction keeps the split.
    for (key, share) in [
        ("radiant_share_of_sensible", default_radiant_share(&name)),
        ("visible_share_of_sensible", default_visible_share(&name)),
    ] {
        if let Some(share) = share
            && !parameters.contains_key(key)
        {
            parameters.insert(key.to_string(), json!(share));
        }
    }

    let zip_params = defaults.zip_params(&name).cloned();

    EquipmentSpec {
        name,
        instance_name: None,
        fuel_type,
        parameters,
        typed_overrides: Map::new(),
        zip_params,
        typed_config: None,
        system_id: None,
        zone_key: None,
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        head_zone_keys: Vec::new(),
    }
}

pub fn build_typed_spec<T>(
    name: String,
    fuel_type: FuelType,
    config: T,
    defaults: &DefaultsStore,
) -> Result<EquipmentSpec, HpxmlError>
where
    T: EquipmentTypedConfig,
{
    let parameters = serde_json::to_value(&config)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_else(|| {
            tracing::warn!(
                equipment = %name,
                "serialization of typed config produced non-object or failed; using empty parameters"
            );
            serde_json::Map::new()
        });
    let typed_config = EquipmentConfig::from_typed(name.clone(), name.clone(), config)?;
    Ok(EquipmentSpec {
        name: name.clone(),
        instance_name: None,
        fuel_type,
        parameters,
        zip_params: defaults.zip_params(&name).cloned(),
        typed_overrides: serde_json::Map::new(),
        typed_config: Some(typed_config),
        system_id: None,
        zone_key: None,
        distribution_system_idref: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        head_zone_keys: Vec::new(),
    })
}

pub(crate) fn fuel_type_label(fuel_type: FuelType) -> String {
    match fuel_type {
        FuelType::Electric => "electricity",
        FuelType::Gas => "natural gas",
        FuelType::Propane => "propane",
        FuelType::Oil => "fuel oil",
        FuelType::Wood => "wood",
        FuelType::Coal => "coal",
        FuelType::WoodPellet => "wood pellets",
        FuelType::None => "none",
    }
    .to_string()
}

/// Post-resolution wiring pass: assigns consistent fluid loop IDs across
/// cross-referenced equipment (boiler + indirect tank) based on HPXML
/// `RelatedHVACSystem` idrefs.
///
/// Without this pass, both boiler and indirect tank default to `LoopId(1)`
/// independently — the cross-reference is parsed but never applied.
///
/// A tank's wiring target that is not a resolved boiler spec is a resolve
/// error naming the tank and the idref it named: an idref that matches no
/// resolved system id, or one that resolves to an equipment class that
/// cannot host the tank's fluid loop (a water heater, a furnace), would
/// otherwise leave the tank silently unwired. The not-a-boiler arm in
/// `set_boiler_loop_id` stays reachable for direct callers and as defense
/// in depth; this path validates before dispatch.
fn resolve_loop_wiring(specs: &mut [EquipmentSpec]) -> Result<(), HpxmlError> {
    let mut next_loop_id: u16 = 1;

    // Build a lookup: HPXML SystemIdentifier/id → index for every resolved
    // spec, so a tank's wiring target that is missing or not a boiler is
    // diagnosed instead of skipped.
    let system_indices: Vec<(String, usize)> = specs
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.system_id.clone().map(|id| (id, i)))
        .collect();

    // Collect wiring jobs to avoid borrow-checker friction.
    let mut wiring_jobs: Vec<(usize, usize, u16)> = Vec::new();
    for (tank_idx, tank_spec) in specs.iter().enumerate() {
        if tank_spec.name != "Indirect Tank" {
            continue;
        }
        let Some(ref related_hvac_idref) = tank_spec.related_hvac_idref else {
            continue;
        };
        let tank_display = tank_spec
            .instance_name
            .clone()
            .unwrap_or_else(|| tank_spec.name.clone());
        let Some(&(_, boiler_idx)) = system_indices
            .iter()
            .find(|(id, _)| id == related_hvac_idref)
        else {
            return Err(HpxmlError::Equipment(hares_types::HaresError::Equipment(
                format!(
                    "loop wiring for indirect tank '{tank_display}': its \
                     RelatedHVACSystem idref '{related_hvac_idref}' matches no \
                     resolved equipment system id, so the tank's fluid loop \
                     cannot be wired"
                ),
            )));
        };
        if !matches!(
            specs[boiler_idx].name.as_str(),
            "Gas Boiler" | "Electric Boiler"
        ) {
            let target_display = specs[boiler_idx]
                .instance_name
                .clone()
                .unwrap_or_else(|| specs[boiler_idx].name.clone());
            return Err(HpxmlError::Equipment(hares_types::HaresError::Equipment(
                format!(
                    "loop wiring for indirect tank '{tank_display}': its \
                     RelatedHVACSystem idref '{related_hvac_idref}' resolves to \
                     '{target_display}', which is not a boiler, so the tank's \
                     fluid loop cannot be wired to it"
                ),
            )));
        }
        let loop_id = next_loop_id;
        next_loop_id += 1;
        wiring_jobs.push((tank_idx, boiler_idx, loop_id));
    }

    // Apply wiring jobs.
    for (tank_idx, boiler_idx, loop_id) in wiring_jobs {
        set_boiler_loop_id(specs, boiler_idx, loop_id)?;
        set_indirect_tank_boiler_loop_id(specs, tank_idx, loop_id)?;
    }
    Ok(())
}

fn set_boiler_loop_id(
    specs: &mut [EquipmentSpec],
    idx: usize,
    loop_id: u16,
) -> Result<(), HpxmlError> {
    use hares_equipment::{ElectricBoilerConfig, GasBoilerConfig};

    let display = specs[idx]
        .instance_name
        .clone()
        .unwrap_or_else(|| specs[idx].name.clone());
    match specs[idx].name.as_str() {
        "Gas Boiler" => {
            set_spec_loop_id::<GasBoilerConfig>(&mut specs[idx], loop_id, &display, |typed, id| {
                typed.loop_id = Some(id)
            })
        }
        "Electric Boiler" => set_spec_loop_id::<ElectricBoilerConfig>(
            &mut specs[idx],
            loop_id,
            &display,
            |typed, id| typed.loop_id = Some(id),
        ),
        other => Err(HpxmlError::Equipment(hares_types::HaresError::Equipment(
            format!(
                "loop wiring for '{display}': the wiring target is a '{other}', \
                 which is not a boiler, so it cannot take the fluid loop id \
                 {loop_id} of the indirect tank wired to it"
            ),
        ))),
    }
}

/// Write the wired fluid loop id onto one boiler spec: into its raw
/// `parameters` (the channel the post-autosize typed-config rebuild reads)
/// and into its typed config when one is present. A boiler whose typed
/// config is `None` is pending autosizing by design; its id lives in the
/// parameters alone until the rebuild materializes it.
fn set_spec_loop_id<T: hares_equipment::EquipmentTypedConfig>(
    spec: &mut EquipmentSpec,
    loop_id: u16,
    display: &str,
    set: impl FnOnce(&mut T, u16),
) -> Result<(), HpxmlError> {
    let expected_type = T::equipment_type_name();
    let mut typed = match spec.typed_config.as_ref() {
        None => {
            spec.parameters
                .insert("loop_id".to_string(), serde_json::json!(loop_id));
            return Ok(());
        }
        Some(cfg) => cfg.typed::<T>().map_err(|err| {
            hares_types::HaresError::Equipment(format!(
                "loop wiring for '{display}': its typed config does not \
                 deserialize as {expected_type}, so the fluid loop id \
                 {loop_id} cannot be applied ({err})"
            ))
        })?,
    };
    set(&mut typed, loop_id);
    spec.parameters
        .insert("loop_id".to_string(), serde_json::json!(loop_id));
    let cfg = spec
        .typed_config
        .as_mut()
        .expect("typed config checked present above");
    // Replace only the payload so controller metadata and every other
    // instance sidecar survive the loop-id rewrite.
    let rebuilt = EquipmentConfig::from_typed(cfg.name.clone(), cfg.ochre_class.clone(), typed)?;
    cfg.payload = rebuilt.payload;
    Ok(())
}

fn set_indirect_tank_boiler_loop_id(
    specs: &mut [EquipmentSpec],
    idx: usize,
    loop_id: u16,
) -> Result<(), HpxmlError> {
    use hares_equipment::IndirectTankConfig;

    let display = specs[idx]
        .instance_name
        .clone()
        .unwrap_or_else(|| specs[idx].name.clone());
    let expected_type = IndirectTankConfig::equipment_type_name();
    let mut typed = match specs[idx].typed_config.as_ref() {
        None => {
            specs[idx]
                .parameters
                .insert("boiler_loop_id".to_string(), serde_json::json!(loop_id));
            return Ok(());
        }
        Some(cfg) => cfg.typed::<IndirectTankConfig>().map_err(|err| {
            hares_types::HaresError::Equipment(format!(
                "loop wiring for '{display}': its typed config does not \
                 deserialize as {expected_type}, so the shared fluid loop id \
                 {loop_id} cannot be applied ({err})"
            ))
        })?,
    };
    typed.boiler_loop_id = Some(loop_id);
    specs[idx]
        .parameters
        .insert("boiler_loop_id".to_string(), serde_json::json!(loop_id));
    let cfg = specs[idx]
        .typed_config
        .as_mut()
        .expect("typed config checked present above");
    // Replace only the payload so every instance sidecar survives the
    // boiler-loop-id rewrite.
    let rebuilt = EquipmentConfig::from_typed(cfg.name.clone(), cfg.ochre_class.clone(), typed)?;
    cfg.payload = rebuilt.payload;
    Ok(())
}

pub fn canonical_instance_namer(name: &str, count: usize) -> String {
    format!("{name} #{count}")
}

/// Config key for the dwelling-assigned equipment id — the same key every
/// equipment constructor reads through `hares_equipment::config`'s readers,
/// so the injection flows through the channel constructors already trust
/// instead of adding a second identity carrier.
use hares_equipment::config::KEY_EQUIPMENT_ID;

/// A spec's explicitly-configured `equipment_id`, classified — the pass's
/// counterpart of the tri-state reader in `hares_equipment::config`, and
/// the classifier the dwelling's entrance rejection re-uses to diagnose
/// *why* an unassigned id reached the door.
///
/// - `Absent` — the key is missing on both channels: the pass assigns the
///   next id.
/// - `Valid(id)` — a clean `u32`-shaped value: preserved, and the counter
///   advances past it.
/// - `Malformed(value)` — present but not `u32`-shaped (negative,
///   fractional, non-numeric, out of range), carrying the received value:
///   **left untouched** by the pass so the dwelling's assembly validation
///   rejects the build loudly (the constructor's reader maps it to the
///   unassigned sentinel, and the entrance rejects id 0, naming the
///   received value) — never silently overwritten with an assigned id,
///   the constitution's loud-errors rule for unrecognised values.
///
/// Reads the raw `parameters` channel first, then the typed payload's JSON
/// object (where `#[serde(flatten)]`-ed heat-pump configs expose
/// `common.equipment_id` at the top level).
pub enum ExplicitEquipmentId {
    Absent,
    Valid(u32),
    Malformed(serde_json::Value),
}

/// Classify a spec's explicitly-configured `equipment_id`, if any, from
/// either config channel. See [`ExplicitEquipmentId`] for the contract.
pub fn explicit_equipment_id(spec: &EquipmentSpec) -> ExplicitEquipmentId {
    let json_as_u32 = |v: &Value| v.as_u64().and_then(|raw| u32::try_from(raw).ok());
    let classify = |v: &Value| match v {
        // `null` is how a typed config serializes `Option<u32>::None` (the
        // unset field), and how it lands in the spec's parameters mirror —
        // absent, not malformed: classifying it as malformed would leave
        // every unset typed spec unassigned.
        Value::Null => ExplicitEquipmentId::Absent,
        other => match json_as_u32(other) {
            Some(id) => ExplicitEquipmentId::Valid(id),
            None => ExplicitEquipmentId::Malformed(other.clone()),
        },
    };
    if let Some(value) = spec.parameters.get(KEY_EQUIPMENT_ID) {
        return classify(value);
    }
    let Some(cfg) = &spec.typed_config else {
        return ExplicitEquipmentId::Absent;
    };
    let ConfigPayload::Typed { data, .. } = &cfg.payload else {
        return ExplicitEquipmentId::Absent;
    };
    match data.get(KEY_EQUIPMENT_ID) {
        Some(value) => classify(value),
        None => ExplicitEquipmentId::Absent,
    }
}

/// Write `id` into both of a spec's config channels: the raw `parameters`
/// map (the base for raw-equipment config derivation) and, for typed specs,
/// the typed payload's JSON object (the base for typed derivation and the
/// channel every constructor reads through
/// `hares_equipment::config::equipment_id_from_config`).
///
/// Dwelling entrances own equipment identity assignment; this is the public
/// channel write for the live roster entrance, while assembly calls it
/// through [`assign_equipment_ids`].
pub fn set_spec_equipment_id(spec: &mut EquipmentSpec, id: u32) {
    spec.parameters
        .insert(KEY_EQUIPMENT_ID.to_string(), json!(id));
    if let Some(cfg) = &mut spec.typed_config
        && let hares_equipment::ConfigPayload::Typed { data, .. } = &mut cfg.payload
        && let Some(obj) = data.as_object_mut()
    {
        // A typed payload whose data is not an object cannot deserialize
        // into its typed struct anyway; leaving the id unwritten there means
        // construction stamps the unassigned sentinel and assembly
        // validation rejects the build — loud, not silent.
        obj.insert(KEY_EQUIPMENT_ID.to_string(), json!(id));
    }
}

/// Assign each spec a unique dwelling equipment id through the config
/// channel its constructor already reads, starting from 1.
///
/// Called from dwelling assembly only — not at parse time — because
/// blueprint callers can add specs after parsing (`add_equipment_spec`) and
/// the set of equipment that will be instantiated is only known once the
/// assembly begins. Specs that already carry an explicit id keep it, and
/// the counter advances past every explicit id so a later auto-assignment
/// can never collide with one. A *malformed* present id (negative,
/// fractional, non-numeric) is left untouched — the constructor's reader
/// maps it to the unassigned sentinel and assembly validation rejects the
/// build loudly, never a silent substitution. Ids are sparse wherever a
/// spec carries an explicit id above the counter; the invariants are
/// uniqueness, non-zero, and determinism from spec order — never
/// contiguity.
pub fn assign_equipment_ids(specs: &mut [EquipmentSpec]) {
    let mut next_id: u32 = 1;
    for spec in specs.iter_mut() {
        match explicit_equipment_id(spec) {
            ExplicitEquipmentId::Valid(existing) => {
                next_id = next_id.max(existing.saturating_add(1));
            }
            ExplicitEquipmentId::Absent => {
                set_spec_equipment_id(spec, next_id);
                next_id = next_id.saturating_add(1);
            }
            // Left untouched: the constructor's reader maps a malformed
            // value to the unassigned sentinel and assembly validation
            // rejects the build loudly, naming the received value — the
            // documented contract. Assigning here would silently substitute
            // a valid id for a config error.
            ExplicitEquipmentId::Malformed(_) => {}
        }
    }
}

pub fn assign_instance_names(specs: &mut [EquipmentSpec]) {
    use std::collections::HashMap;

    let mut counts: HashMap<String, usize> = HashMap::new();
    for spec in specs.iter() {
        *counts.entry(spec.name.clone()).or_insert(0) += 1;
    }

    let mut indices: HashMap<String, usize> = HashMap::new();
    for spec in specs.iter_mut() {
        let total = counts.get(&spec.name).copied().unwrap_or(1);
        if total > 1 {
            let idx = indices.entry(spec.name.clone()).or_insert(0);
            *idx += 1;
            let new_name = canonical_instance_namer(&spec.name, *idx);
            spec.instance_name = Some(new_name.clone());
            if let Some(ref mut typed) = spec.typed_config {
                typed.name = new_name;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use hares_physics::units as conv;
    use hares_types::{FuelType, ScheduleSourceConfig};

    use super::{
        EquipmentSpec, HpxmlError, nested_insert, nested_update, override_layers,
        override_layers_for_spec, resolve_equipment,
    };
    use crate::defaults::DefaultsStore;
    use crate::hpxml::building::parse_building;
    use hares_types::Warning;

    /// The layers reaching one equipment are the wildcard, under either
    /// spelling, and its class entry; both spellings, or a layer that is not
    /// an object, are errors.
    #[test]
    fn override_layers_resolve_one_wildcard() {
        let root = |value: Value| value.as_object().cloned().expect("object");
        for spelling in ["all", "*"] {
            let overrides = root(json!({ spelling: { "a": 1 }, "Range": { "b": 2 } }));
            let layers = override_layers(&overrides, "Range").expect("valid");
            let (source, wildcard) = layers.wildcard.expect("a wildcard");
            assert_eq!(source, spelling);
            assert_eq!(wildcard.get("a"), Some(&json!(1)));
            assert_eq!(layers.class.and_then(|(_, c)| c.get("b")), Some(&json!(2)));
            assert!(layers.instance.is_none());
            assert!(
                override_layers(&overrides, "Dryer")
                    .expect("valid")
                    .class
                    .is_none()
            );
        }
        for (overrides, needle) in [
            (json!({ "all": {}, "*": {} }), "both 'all' and '*'"),
            (
                json!({ "all": 3 }),
                "'all' equipment override must be an object",
            ),
            (
                json!({ "Range": [1] }),
                "'Range' equipment override must be an object",
            ),
        ] {
            let err = override_layers(&root(overrides), "Range").expect_err(needle);
            assert!(err.to_string().contains(needle), "{err}");
        }
    }

    /// The three tiers resolve to their own source keys and maps, the
    /// iterators order them by precedence, a single-instance spec never
    /// applies a duplicate instance layer, the legacy signature stays
    /// class-only, and a malformed instance entry names its key.
    #[test]
    fn override_layers_for_spec_resolves_named_layers() {
        let root = json!({
            "all": { "a": 1 },
            "PV": { "b": 2 },
            "PV #2": { "c": 3 },
        })
        .as_object()
        .cloned()
        .expect("object");

        let mut spec = make_spec("PV");
        spec.instance_name = Some("PV #2".to_string());
        let layers = override_layers_for_spec(&root, &spec).expect("valid");
        assert_eq!(layers.wildcard.expect("wildcard").0, "all");
        assert_eq!(layers.class.expect("class").0, "PV");
        assert_eq!(layers.instance.expect("instance").0, "PV #2");
        assert_eq!(spec.effective_instance_name(), "PV #2");
        assert_eq!(spec.distinct_instance_name(), Some("PV #2"));

        let targeted: Vec<&str> = layers.targeted().map(|(source, _)| source).collect();
        assert_eq!(
            targeted,
            vec!["PV", "PV #2"],
            "targeted layers ascend class then instance"
        );
        let ascending: Vec<&str> = layers.all_ascending().map(|(source, _)| source).collect();
        assert_eq!(ascending, vec!["all", "PV", "PV #2"]);
        let descending: Vec<&str> = layers.all_descending().map(|(source, _)| source).collect();
        assert_eq!(descending, vec!["PV #2", "PV", "all"]);

        // A spec without a distinct instance name resolves no instance
        // layer: `None`, or an instance name equal to the class name.
        let bare = make_spec("PV");
        assert_eq!(bare.effective_instance_name(), "PV");
        assert_eq!(bare.distinct_instance_name(), None);
        assert!(
            override_layers_for_spec(&root, &bare)
                .expect("valid")
                .instance
                .is_none()
        );
        let mut same = make_spec("PV");
        same.instance_name = Some("PV".to_string());
        assert_eq!(same.distinct_instance_name(), None);
        assert!(
            override_layers_for_spec(&root, &same)
                .expect("valid")
                .instance
                .is_none()
        );

        // The legacy signature is class-only.
        let legacy = override_layers(&root, "PV").expect("valid");
        assert!(legacy.instance.is_none());
        assert_eq!(legacy.class.expect("class").0, "PV");

        // A malformed instance entry fails naming its exact key.
        let malformed = json!({ "PV #2": [1] })
            .as_object()
            .cloned()
            .expect("object");
        let err = override_layers_for_spec(&malformed, &spec).expect_err("malformed instance");
        assert!(
            err.to_string().contains("'PV #2'"),
            "the error names the instance key: {err}"
        );
    }

    /// Deep merge preserves plain sibling keys, same-tag and tag-omitted
    /// patches merge normally, and a tagged variant change replaces the
    /// object wholesale so stale lower-variant fields cannot survive.
    #[test]
    fn nested_insert_merges_plain_objects_and_replaces_changed_tags() {
        fn merged(base: Value, patch: Value) -> Value {
            let mut object = base.as_object().cloned().expect("object");
            for (key, value) in patch.as_object().expect("patch object") {
                nested_insert(&mut object, key, value);
            }
            Value::Object(object)
        }

        let cases: &[(&str, Value, Value, Value)] = &[
            (
                "plain sibling preserved",
                json!({"zip": {"zp": 1.0, "ip": 2.0}}),
                json!({"zip": {"pf": 0.9}}),
                json!({"zip": {"zp": 1.0, "ip": 2.0, "pf": 0.9}}),
            ),
            (
                "same internal tag merges",
                json!({"shading": {"model": "fixed", "annual_fraction": 0.1}}),
                json!({"shading": {"model": "fixed", "annual_fraction": 0.4}}),
                json!({"shading": {"model": "fixed", "annual_fraction": 0.4}}),
            ),
            (
                "omitted internal tag merges",
                json!({"shading": {"model": "fixed", "annual_fraction": 0.1}}),
                json!({"shading": {"annual_fraction": 0.4}}),
                json!({"shading": {"model": "fixed", "annual_fraction": 0.4}}),
            ),
            (
                "changed model replaces whole",
                json!({"iam": {"model": "sapm", "b": 0.05}}),
                json!({"iam": {"model": "pvwatts", "a": 0.1}}),
                json!({"iam": {"model": "pvwatts", "a": 0.1}}),
            ),
            (
                "changed kind replaces whole",
                json!({"source": {"kind": "daily_profile", "weekday": [1.0]}}),
                json!({"source": {"kind": "constant", "value": 2.0}}),
                json!({"source": {"kind": "constant", "value": 2.0}}),
            ),
            (
                "changed type replaces whole",
                json!({"curve": {"type": "cubic", "coeffs": [1.0]}}),
                json!({"curve": {"type": "linear", "slope": 2.0}}),
                json!({"curve": {"type": "linear", "slope": 2.0}}),
            ),
            (
                "changed direct bms_mode replaces whole",
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.1}}}),
                json!({"bms_mode": {"BackupReserve": {"reserve_soc": 0.2}}}),
                json!({"bms_mode": {"BackupReserve": {"reserve_soc": 0.2}}}),
            ),
            (
                "same bms_mode variant patches",
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.1, "max_soc": 0.9}}}),
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.3}}}),
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.3, "max_soc": 0.9}}}),
            ),
            (
                "changed nested base_mode replaces it whole",
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"SelfConsumption": {"min_soc": 0.1}}, "dr_discharge_rate": 0.8}}}),
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"BackupReserve": {"reserve_soc": 0.2}}}}}),
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"BackupReserve": {"reserve_soc": 0.2}}, "dr_discharge_rate": 0.8}}}),
            ),
            (
                "same nested base_mode variant patches",
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"SelfConsumption": {"min_soc": 0.1, "max_soc": 0.9}}}}}),
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"SelfConsumption": {"min_soc": 0.3}}}}}),
                json!({"bms_mode": {"DemandResponse": {"base_mode": {"SelfConsumption": {"min_soc": 0.3, "max_soc": 0.9}}}}}),
            ),
            (
                "malformed multi-key external object is not collapsed",
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.1}}}),
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.2}, "BackupReserve": {"reserve_soc": 0.3}}}),
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.2}, "BackupReserve": {"reserve_soc": 0.3}}}),
            ),
            (
                "empty external object does not disappear into the lower variant",
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.1}}}),
                json!({"bms_mode": {}}),
                json!({"bms_mode": {}}),
            ),
        ];

        for (name, base, patch, expected) in cases {
            assert_eq!(&merged(base.clone(), patch.clone()), expected, "{name}");
        }
    }

    #[test]
    fn nested_update_merges_objects_without_clobbering_siblings() {
        let mut base = Map::new();
        base.insert(
            "a".to_string(),
            json!({"b": 1, "c": 2, "deep": {"x": 3, "y": 4}}),
        );
        base.insert("z".to_string(), json!(10));

        let mut over = Map::new();
        over.insert("a".to_string(), json!({"b": 99, "deep": {"x": 42}}));
        over.insert("z".to_string(), json!(15));

        nested_update(&mut base, &over);

        assert_eq!(
            base.get("a")
                .and_then(Value::as_object)
                .and_then(|o| o.get("c")),
            Some(&json!(2))
        );
        assert_eq!(
            base.get("a")
                .and_then(Value::as_object)
                .and_then(|o| o.get("b")),
            Some(&json!(99))
        );
        assert_eq!(
            base.get("a")
                .and_then(Value::as_object)
                .and_then(|o| o.get("deep"))
                .and_then(Value::as_object)
                .and_then(|o| o.get("y")),
            Some(&json!(4))
        );
        assert_eq!(base.get("z"), Some(&json!(15)));
    }

    #[test]
    fn heat_pump_air_to_air_splits_to_ashp_heater_and_cooler() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <HeatingCapacity>24000</HeatingCapacity>
            <CoolingCapacity>24000</CoolingCapacity>
          </HeatPump>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

        let building = parse_building(xml).expect("building should parse");
        let resolved = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        assert!(resolved.iter().any(|s| s.name == "ASHP Heater"));
        assert!(resolved.iter().any(|s| s.name == "ASHP Cooler"));
    }

    #[test]
    fn heat_pump_mini_split_splits_to_mshp_heater_and_cooler() {
        let xml = r#"
            <HPXML xmlns="http://hpxmlonline.com/2019/10" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatPump>
            <HeatPumpType>mini-split</HeatPumpType>
            <HeatingCapacity>24000</HeatingCapacity>
            <CoolingCapacity>24000</CoolingCapacity>
          </HeatPump>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>
"#;

        let building = parse_building(xml).expect("building should parse");
        let resolved = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        assert!(resolved.iter().any(|s| s.name == "MSHP Heater"));
        assert!(resolved.iter().any(|s| s.name == "MSHP Cooler"));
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

    fn minimal_hvac_xml(hvac_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems><HVAC>{hvac_inner}</HVAC></Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    #[test]
    fn heat_pump_variable_speed_sets_number_of_speeds_four() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>air-to-air</HeatPumpType>
          <CompressorType>variable speed</CompressorType>
          <CoolingCapacity>24000</CoolingCapacity>
          <HeatingCapacity>24000</HeatingCapacity>
          <SEER>22</SEER>
          <HSPF>10</HSPF>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler");
        assert_eq!(cooler.parameters.get("number_of_speeds"), Some(&json!(4)));
    }

    #[test]
    fn heat_pump_single_stage_sets_number_of_speeds_one() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>air-to-air</HeatPumpType>
          <CompressorType>single stage</CompressorType>
          <CoolingCapacity>24000</CoolingCapacity>
          <HeatingCapacity>24000</HeatingCapacity>
          <SEER>14</SEER>
          <HSPF>8</HSPF>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler");
        assert_eq!(cooler.parameters.get("number_of_speeds"), Some(&json!(1)));
    }

    #[test]
    fn heat_pump_two_stage_sets_number_of_speeds_two() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>air-to-air</HeatPumpType>
          <CompressorType>two stage</CompressorType>
          <CoolingCapacity>24000</CoolingCapacity>
          <HeatingCapacity>24000</HeatingCapacity>
          <SEER>16</SEER>
          <HSPF>9</HSPF>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler");
        assert_eq!(cooler.parameters.get("number_of_speeds"), Some(&json!(2)));
        let heater = specs
            .iter()
            .find(|s| s.name == "ASHP Heater")
            .expect("ASHP Heater");
        assert_eq!(heater.parameters.get("number_of_speeds"), Some(&json!(2)));
    }

    #[test]
    fn cooling_system_seer_fallback_sets_two_speeds_at_seer_18() {
        let xml = minimal_hvac_xml(
            r#"<CoolingSystem>
          <CoolingSystemType>central air conditioner</CoolingSystemType>
          <CoolingCapacity>24000</CoolingCapacity>
          <SEER>18</SEER>
        </CoolingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let ac = specs
            .iter()
            .find(|s| s.name == "Air Conditioner")
            .expect("Air Conditioner");
        assert_eq!(ac.parameters.get("number_of_speeds"), Some(&json!(2)));
    }

    #[test]
    fn cooling_system_seer_fallback_sets_four_speeds_above_21() {
        let xml = minimal_hvac_xml(
            r#"<CoolingSystem>
          <CoolingSystemType>central air conditioner</CoolingSystemType>
          <CoolingCapacity>24000</CoolingCapacity>
          <SEER>22</SEER>
        </CoolingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let ac = specs
            .iter()
            .find(|s| s.name == "Air Conditioner")
            .expect("Air Conditioner");
        assert_eq!(ac.parameters.get("number_of_speeds"), Some(&json!(4)));
    }

    #[test]
    fn cooling_system_seer_fallback_sets_one_speed_at_or_below_15() {
        let xml = minimal_hvac_xml(
            r#"<CoolingSystem>
          <CoolingSystemType>central air conditioner</CoolingSystemType>
          <CoolingCapacity>24000</CoolingCapacity>
          <SEER>14</SEER>
        </CoolingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let ac = specs
            .iter()
            .find(|s| s.name == "Air Conditioner")
            .expect("Air Conditioner");
        assert_eq!(ac.parameters.get("number_of_speeds"), Some(&json!(1)));
    }

    #[test]
    fn multispeed_rows_inject_stage_capacities_and_eir_for_ashp_cooler() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>air-to-air</HeatPumpType>
          <CompressorType>variable speed</CompressorType>
          <CoolingCapacity>24000</CoolingCapacity>
          <HeatingCapacity>24000</HeatingCapacity>
          <SEER>22</SEER>
          <HSPF>10</HSPF>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &repo_defaults(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler");

        for idx in 0..4 {
            assert!(
                cooler
                    .parameters
                    .contains_key(&format!("cooling_capacity_w_stage_{idx}")),
                "missing stage capacity key for stage {idx}"
            );
            assert!(
                cooler
                    .parameters
                    .contains_key(&format!("cooling_eir_stage_{idx}")),
                "missing stage EIR key for stage {idx}"
            );
        }
    }

    fn minimal_wh_xml(systems_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>{systems_inner}</Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    /// Round-trip: HPXML with EF=0.92 electric 50-gal → ua_w_per_k ≈ 1.1636 W/K.
    #[test]
    fn electric_wh_ef_produces_ua_w_per_k_in_params() {
        let xml = minimal_wh_xml(
            r#"<WaterHeating>
          <WaterHeatingSystem>
            <FuelType>electricity</FuelType>
            <WaterHeaterType>storage water heater</WaterHeaterType>
            <TankVolume>50</TankVolume>
            <EnergyFactor>0.92</EnergyFactor>
          </WaterHeatingSystem>
        </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let wh = specs
            .iter()
            .find(|s| s.name == "Electric Resistance Water Heater")
            .expect("WH spec must be present");

        let ua = wh
            .parameters
            .get("ua_w_per_k")
            .and_then(Value::as_f64)
            .expect("ua_w_per_k must be present in params");

        // Expected: ~1.1636 W/K (verified against OCHRE output)
        assert!(
            (ua - 1.163_568).abs() < 0.01,
            "ua_w_per_k={ua:.4}, expected≈1.1636"
        );
    }

    /// Round-trip: HPXML with EF=0.59 gas 50-gal, 40 kBtu/hr → ua_w_per_k ≈ 4.646 W/K.
    #[test]
    fn gas_wh_ef_produces_ua_w_per_k_in_params() {
        let xml = minimal_wh_xml(
            r#"<WaterHeating>
          <WaterHeatingSystem>
            <FuelType>natural gas</FuelType>
            <WaterHeaterType>storage water heater</WaterHeaterType>
            <TankVolume>50</TankVolume>
            <EnergyFactor>0.59</EnergyFactor>
            <RecoveryEfficiency>0.78</RecoveryEfficiency>
            <HeatingCapacity>40000</HeatingCapacity>
          </WaterHeatingSystem>
        </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let wh = specs
            .iter()
            .find(|s| s.name == "Gas Water Heater")
            .expect("WH spec must be present");

        let ua = wh
            .parameters
            .get("ua_w_per_k")
            .and_then(Value::as_f64)
            .expect("ua_w_per_k must be present for gas WH with EF and HeatingCapacity");

        // Expected: ~4.646 W/K (verified against OCHRE output)
        assert!(
            (ua - 4.646_228).abs() < 0.01,
            "ua_w_per_k={ua:.4}, expected≈4.646"
        );
    }

    /// Round-trip: HPXML HPWH with UEF=3.45, 50-gal → ua_w_per_k from volume bin.
    #[test]
    fn hpwh_uef_produces_ua_w_per_k_from_volume_bin() {
        let xml = minimal_wh_xml(
            r#"<WaterHeating>
          <WaterHeatingSystem>
            <FuelType>electricity</FuelType>
            <WaterHeaterType>heat pump water heater</WaterHeaterType>
            <TankVolume>50</TankVolume>
            <HotWaterTemperature>125</HotWaterTemperature>
            <UniformEnergyFactor>3.45</UniformEnergyFactor>
          </WaterHeatingSystem>
        </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let wh = specs
            .iter()
            .find(|s| s.name == "Heat Pump Water Heater")
            .expect("WH spec must be present");

        let ua = wh
            .parameters
            .get("ua_w_per_k")
            .and_then(Value::as_f64)
            .expect("ua_w_per_k must be present for HPWH with TankVolume");

        // 50 gal × 0.9 = 45 gal → bin ≤ 58 gal → 3.6 Btu/hr·°F → 1.899 W/K
        let expected = conv::btu_hr_per_f_to_w_per_k(3.6);
        assert!(
            (ua - expected).abs() < 1e-6,
            "HPWH ua_w_per_k={ua:.4}, expected {expected:.4}"
        );
    }

    /// HPXML Battery: RatedPowerOutput maps to the typed config power fields.
    #[test]
    fn hpxml_battery_rated_power_maps_to_charge_discharge_keys() {
        let xml = minimal_wh_xml(
            r#"<Batteries>
          <Battery>
            <NominalCapacity><Value>10</Value><Units>kWh</Units></NominalCapacity>
            <RatedPowerOutput>5000</RatedPowerOutput>
          </Battery>
        </Batteries>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let battery = specs
            .iter()
            .find(|s| s.name == "Battery")
            .expect("Battery spec must be present");

        let typed: hares_equipment::BatteryConfig = battery
            .typed_config
            .as_ref()
            .expect("Battery spec must carry typed config")
            .typed()
            .expect("Battery typed config");

        // The HPXML document's 10 kWh / 5 kW / 5 kW enter and are stored
        // in SI: 10 kWh is 3.6e7 J and 5 kW is 5000 W, converted once
        // with uom where read.
        assert!(
            (typed.capacity_j - 10.0 * 3.6e6).abs() < 1e-6,
            "capacity_j={}, expected 3.6e7",
            typed.capacity_j
        );
        assert!(
            (typed.max_charge_w - 5000.0).abs() < 1e-9,
            "max_charge_w={}, expected 5000.0",
            typed.max_charge_w
        );
        assert!(
            (typed.max_discharge_w - 5000.0).abs() < 1e-9,
            "max_discharge_w={}, expected 5000.0",
            typed.max_discharge_w
        );
    }

    /// HPXML Battery: RoundTripEfficiency of 0.90 is converted to one-way efficiency.
    #[test]
    fn hpxml_battery_rte_converts_to_inverter_efficiency() {
        let rte = 0.90_f64;
        let xml = minimal_wh_xml(&format!(
            r#"<Batteries>
          <Battery>
            <NominalCapacity><Value>10</Value><Units>kWh</Units></NominalCapacity>
            <RatedPowerOutput>5000</RatedPowerOutput>
            <RoundTripEfficiency>{rte}</RoundTripEfficiency>
          </Battery>
        </Batteries>"#
        ));
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let battery = specs
            .iter()
            .find(|s| s.name == "Battery")
            .expect("Battery spec must be present");

        let typed: hares_equipment::BatteryConfig = battery
            .typed_config
            .as_ref()
            .expect("Battery spec must carry typed config")
            .typed()
            .expect("Battery typed config");
        let inv_eff = typed
            .inverter_efficiency
            .expect("typed battery inverter_efficiency must be present");

        // Resolver stores one-way efficiency = sqrt(rte).
        assert!(
            (inv_eff - rte.sqrt()).abs() < 1e-9,
            "inverter_efficiency={inv_eff:.6}, expected sqrt(rte)={:.6}",
            rte.sqrt()
        );
    }

    /// HPXML ElectricVehicleCharger: resolve_ev emits a typed EV config with the expected fields.
    #[test]
    fn hpxml_ev_keys_emitted_with_correct_names() {
        let xml = minimal_wh_xml(
            r#"<Vehicles>
          <Vehicle>
            <SystemIdentifier id="Vehicle1"/>
            <VehicleType>
              <BatteryElectricVehicle>
                <Battery>
                  <NominalCapacity><Units>kWh</Units><Value>60</Value></NominalCapacity>
                </Battery>
                <ConnectedCharger idref="EVCharger1"/>
              </BatteryElectricVehicle>
            </VehicleType>
          </Vehicle>
        </Vehicles>
        <ElectricVehicleChargers>
          <ElectricVehicleCharger>
            <SystemIdentifier id="EVCharger1"/>
            <ChargingLevel>2</ChargingLevel>
            <ChargingPower>7200</ChargingPower>
          </ElectricVehicleCharger>
        </ElectricVehicleChargers>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let ev = specs
            .iter()
            .find(|s| s.name == "EV")
            .expect("EV spec must be present");

        let typed: hares_equipment::EvConfig = ev
            .typed_config
            .as_ref()
            .expect("EV spec must carry typed config")
            .typed()
            .expect("EV typed config");

        assert_eq!(typed.charging_level.as_deref(), Some("2"));
        assert!(
            (typed.max_charging_power_w - 7200.0).abs() < 1e-9,
            "max_charging_power_w={}, expected 7200.0",
            typed.max_charging_power_w
        );
        assert!(
            (typed.capacity_j - 60.0 * 3.6e6).abs() < 1e-6,
            "capacity_j={}, expected 2.16e8",
            typed.capacity_j
        );
    }

    #[test]
    fn build_spec_uses_parseable_fuel_type_string() {
        let spec = super::build_spec(
            "Test Load".to_string(),
            FuelType::Gas,
            Map::new(),
            &DefaultsStore::empty(),
        );

        assert_eq!(
            spec.parameters.get("fuel_type").and_then(Value::as_str),
            Some("natural gas")
        );
    }

    #[test]
    fn hpxml_pv_produces_typed_config() {
        let xml = minimal_wh_xml(
            r#"<Photovoltaics>
          <PVSystem>
            <Tracking>fixed</Tracking>
            <MaxPowerOutput>5000</MaxPowerOutput>
            <ArrayTilt>30</ArrayTilt>
            <ArrayAzimuth>180</ArrayAzimuth>
            <ModuleType>standard</ModuleType>
            <SystemLossesFraction>0.14</SystemLossesFraction>
          </PVSystem>
        </Photovoltaics>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let pv = specs
            .iter()
            .find(|s| s.name == "PV")
            .expect("PV spec must be present");

        let typed: hares_equipment::PvConfig = pv
            .typed_config
            .as_ref()
            .expect("PV spec must carry typed config")
            .typed()
            .expect("PV typed config");

        assert!((typed.capacity_w - 5000.0).abs() < 1e-9);
        assert_eq!(typed.tilt_deg, Some(30.0));
        assert_eq!(typed.azimuth_deg, Some(180.0));
        assert_eq!(typed.module_type.as_deref(), Some("standard"));
        assert_eq!(typed.system_losses_fraction, Some(0.14));
    }

    fn resolve_pv_xml(orientation: &str) -> (Result<Vec<EquipmentSpec>, HpxmlError>, Vec<Warning>) {
        let xml = minimal_wh_xml(&format!(
            r#"<Photovoltaics>
          <PVSystem>
            <SystemIdentifier id="PVSystem1"/>
            <MaxPowerOutput>5000</MaxPowerOutput>
            {orientation}
          </PVSystem>
        </Photovoltaics>"#
        ));
        let building = parse_building(&xml).expect("should parse");
        let mut warnings = Vec::new();
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut warnings,
        );
        (specs, warnings)
    }

    fn pv_orientation(specs: &[EquipmentSpec]) -> (Option<f64>, Option<f64>) {
        let typed: hares_equipment::PvConfig = specs
            .iter()
            .find(|s| s.name == "PV")
            .and_then(|s| s.typed_config.as_ref())
            .expect("PV spec with typed config")
            .typed()
            .expect("PV typed config");
        (typed.tilt_deg, typed.azimuth_deg)
    }

    #[test]
    fn hpxml_pv_without_array_tilt_is_a_missing_field() {
        let (specs, _) = resolve_pv_xml("<ArrayAzimuth>180</ArrayAzimuth>");
        assert!(matches!(
            specs.expect_err("ArrayTilt has no OS-HPXML default"),
            HpxmlError::MissingField { path: "PVSystem/ArrayTilt", ref system_id, .. }
                if system_id == "PVSystem1"
        ));
    }

    #[test]
    fn hpxml_pv_without_azimuth_or_orientation_is_a_missing_field() {
        let (specs, _) = resolve_pv_xml("<ArrayTilt>30</ArrayTilt>");
        assert!(matches!(
            specs.expect_err("an azimuth needs ArrayAzimuth or ArrayOrientation"),
            HpxmlError::MissingField {
                path: "PVSystem/ArrayAzimuth",
                ..
            }
        ));
    }

    #[test]
    fn hpxml_pv_azimuth_comes_from_its_orientation_with_a_warning() {
        let (specs, warnings) = resolve_pv_xml(
            "<ArrayOrientation>southwest</ArrayOrientation><ArrayTilt>30</ArrayTilt>",
        );
        assert_eq!(
            pv_orientation(&specs.expect("resolves")),
            (Some(30.0), Some(225.0))
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.message.contains("PVSystem1") && w.message.contains("225")),
            "{warnings:?}"
        );
        let (specs, warnings) =
            resolve_pv_xml("<ArrayAzimuth>200</ArrayAzimuth><ArrayTilt>30</ArrayTilt>");
        assert_eq!(
            pv_orientation(&specs.expect("resolves")),
            (Some(30.0), Some(200.0))
        );
        assert!(warnings.iter().all(|w| !w.message.contains("PVSystem1")));
    }

    #[test]
    fn hpxml_pv_unknown_orientation_is_rejected() {
        let (specs, _) =
            resolve_pv_xml("<ArrayOrientation>up</ArrayOrientation><ArrayTilt>30</ArrayTilt>");
        assert!(specs.is_err());
    }

    #[test]
    fn hpxml_pv_non_fixed_tracking_is_rejected() {
        let xml = minimal_wh_xml(
            r#"<Photovoltaics>
          <PVSystem>
            <Tracking>1-axis</Tracking>
            <MaxPowerOutput>5000</MaxPowerOutput>
            <ArrayTilt>30</ArrayTilt>
            <ArrayAzimuth>180</ArrayAzimuth>
            <ModuleType>standard</ModuleType>
            <SystemLossesFraction>0.14</SystemLossesFraction>
          </PVSystem>
        </Photovoltaics>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("non-fixed tracking should be rejected");

        let msg = match err {
            HpxmlError::Parse(msg) => msg.to_string(),
            other => panic!("expected parse error, got {other:?}"),
        };
        assert!(
            msg.contains("unsupported tracking mode") && msg.contains("1-axis"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn hpxml_generator_produces_typed_config() {
        let xml = minimal_wh_xml(
            r#"<extension><Generators>
          <Generator>
            <FuelType>natural gas</FuelType>
            <ElectricalPowerOutput>10.0</ElectricalPowerOutput>
            <AnnualOutputkWh>2500</AnnualOutputkWh>
            <AnnualConsumptionkBtu>9000</AnnualConsumptionkBtu>
          </Generator>
        </Generators></extension>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let generator = specs
            .iter()
            .find(|s| s.name == "Gas Generator")
            .expect("Gas Generator spec must be present");

        let typed: hares_equipment::GeneratorConfig = generator
            .typed_config
            .as_ref()
            .expect("generator spec must carry typed config")
            .typed()
            .expect("generator typed config");

        assert_eq!(typed.fuel_type, Some(FuelType::Gas));
        assert!((typed.rated_power_w - 10000.0).abs() < 1e-9);
        let eta = typed.eta_electric.expect("eta_electric must be present");
        let expected = 2500.0 / (9000.0 * 0.293_071_07);
        assert!((eta - expected).abs() < 1e-9);
    }

    #[test]
    fn hpxml_ventilation_produces_typed_config() {
        let xml = minimal_wh_xml(
            r#"<MechanicalVentilation><VentilationFans>
          <VentilationFan>
            <UsedForWholeBuildingVentilation>true</UsedForWholeBuildingVentilation>
            <FanType>energy recovery ventilator</FanType>
            <RatedFlowRate>75</RatedFlowRate>
            <FanPower>30</FanPower>
            <SensibleRecoveryEfficiency>0.75</SensibleRecoveryEfficiency>
            <TotalRecoveryEfficiency>0.85</TotalRecoveryEfficiency>
            <HoursInOperation>8</HoursInOperation>
          </VentilationFan>
        </VentilationFans></MechanicalVentilation>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let fan = specs
            .iter()
            .find(|s| s.name == "Ventilation Fan")
            .expect("Ventilation Fan spec must be present");

        let typed: hares_equipment::VentilationConfig = fan
            .typed_config
            .as_ref()
            .expect("ventilation spec must carry typed config")
            .typed()
            .expect("ventilation typed config");

        assert!((typed.flow_rate_m3_s - 75.0 * hares_physics::constants::CFM_TO_M3_S).abs() < 1e-9);
        assert_eq!(typed.fan_power_w, Some(30.0));
        // The HVI/CSA C439 inversion lifts the rated SRE/TRE to the core
        // effectiveness, not the legacy `TRE - SRE` subtraction.
        assert!(
            typed
                .sensible_effectiveness
                .map(|v| (v - 0.761_163_028_031_956_6).abs() < 1e-9)
                .unwrap_or(false),
            "got {:?}",
            typed.sensible_effectiveness
        );
        assert!(
            typed
                .latent_effectiveness
                .map(|v| (v - 0.944_420_355_295_495_8).abs() < 1e-9)
                .unwrap_or(false),
            "got {:?}",
            typed.latent_effectiveness
        );
        assert_eq!(typed.ventilation_type.as_deref(), Some("erv"));
        assert_eq!(typed.balanced, Some(true));
        assert_eq!(typed.hours_in_operation, Some(8.0));
    }

    /// A gas storage WH without HeatingCapacity: the EF→UA conversion cannot
    /// run and the resolution fails naming the water heater: the tank's UA
    /// is a physical input and the equipment model's built-in default must
    /// never stand in for a failed derivation.
    #[test]
    fn gas_wh_without_capacity_is_a_ua_error() {
        let xml = minimal_wh_xml(
            r#"<WaterHeating>
          <WaterHeatingSystem>
            <FuelType>natural gas</FuelType>
            <WaterHeaterType>storage water heater</WaterHeaterType>
            <TankVolume>50</TankVolume>
            <EnergyFactor>0.59</EnergyFactor>
          </WaterHeatingSystem>
        </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err(
            "a gas storage WH whose EF→UA conversion has no HeatingCapacity fails resolution",
        );
        assert!(
            err.to_string().contains("UA calculation failed"),
            "the error names the UA failure, got: {err}"
        );
    }

    fn hvac_with_ducts_xml(hvac_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <Latitude>40.0</Latitude>
          <Longitude>-105.0</Longitude>
        </Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1500</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">12000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <Walls />
        <Attics><Attic><FloorArea units="ft2">500</FloorArea></Attic></Attics>
      </Enclosure>
      <Systems>
        <HVAC>
          <HVACDistribution>
            <DistributionSystemType>
              <AirDistribution>
                <DuctLeakageMeasurement>
                  <SystemIdentifier id="LeakSupply"/>
                  <DuctType>supply</DuctType>
                  <DuctLeakage>
                    <Value>0.10</Value>
                    <Units>Percent</Units>
                    <TotalOrToOutside>to outside</TotalOrToOutside>
                  </DuctLeakage>
                </DuctLeakageMeasurement>
                <Ducts>
                  <SystemIdentifier id="SupplyDuct1"/>
                  <DuctType>supply</DuctType>
                  <DuctInsulationRValue units="hr-ft2-F/BTU">6</DuctInsulationRValue>
                  <DuctSurfaceArea units="ft2">150</DuctSurfaceArea>
                  <DuctLocation>attic - vented</DuctLocation>
                </Ducts>
              </AirDistribution>
            </DistributionSystemType>
          </HVACDistribution>
          {hvac_inner}
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    #[test]
    fn duct_raw_params_injected_into_furnace_from_attic_ducts() {
        let xml = hvac_with_ducts_xml(
            r#"<HeatingSystem>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingSystemType><Furnace/></HeatingSystemType>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.92</Value></AnnualHeatingEfficiency>
            </HeatingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let furnace = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec must be present");

        assert!(
            furnace.parameters.contains_key("duct_zone_id"),
            "duct_zone_id must be set for non-conditioned duct location"
        );
        assert!(
            furnace.parameters.contains_key("duct_zone_type"),
            "duct_zone_type must be set for ASHRAE 152 computation"
        );
        assert!(
            furnace.parameters.contains_key("duct_supply_leakage_frac"),
            "raw duct supply leakage must be passed through"
        );
        assert_eq!(
            furnace
                .parameters
                .get("duct_supply_leakage_frac")
                .and_then(|v| v.as_f64()),
            Some(0.10),
            "HPXML Percent duct leakage is a fraction and must pass through verbatim"
        );
    }

    #[test]
    fn duct_raw_params_injected_into_ashp_from_attic_ducts() {
        let xml = hvac_with_ducts_xml(
            r#"<HeatPump>
              <HeatPumpType>air-to-air</HeatPumpType>
              <HeatingCapacity>36000</HeatingCapacity>
              <CoolingCapacity>36000</CoolingCapacity>
            </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let heater = specs
            .iter()
            .find(|s| s.name == "ASHP Heater")
            .expect("ASHP Heater");
        assert!(
            heater.parameters.contains_key("duct_zone_type"),
            "ASHP Heater must have duct_zone_type for ASHRAE 152"
        );

        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler");
        assert!(
            cooler.parameters.contains_key("duct_zone_type"),
            "ASHP Cooler must also have duct_zone_type"
        );
    }

    #[test]
    fn mshp_does_not_get_duct_dse() {
        let xml = hvac_with_ducts_xml(
            r#"<HeatPump>
              <HeatPumpType>mini-split</HeatPumpType>
              <HeatingCapacity>24000</HeatingCapacity>
              <CoolingCapacity>24000</CoolingCapacity>
            </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let heater = specs
            .iter()
            .find(|s| s.name == "MSHP Heater")
            .expect("MSHP Heater");
        assert!(
            !heater.parameters.contains_key("duct_dse"),
            "mini-split must not have duct_dse"
        );
    }

    fn minimal_appliance_xml(appliance_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Appliances>{appliance_inner}</Appliances>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    fn find_spec<'a>(specs: &'a [super::EquipmentSpec], name: &str) -> &'a super::EquipmentSpec {
        specs
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("spec '{name}' not found"))
    }

    #[test]
    fn appliance_specs_carry_their_hpxml_system_identifier() {
        let xml = minimal_appliance_xml(
            "<ClothesWasher><SystemIdentifier id='Washer-Laundry'/></ClothesWasher>\
             <ClothesWasher><SystemIdentifier id='Washer-Garage'/></ClothesWasher>\
             <CookingRange />",
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let washer_ids: Vec<Option<&str>> = specs
            .iter()
            .filter(|s| s.name == "Clothes Washer")
            .map(|s| s.system_id.as_deref())
            .collect();
        assert_eq!(washer_ids, [Some("Washer-Laundry"), Some("Washer-Garage")]);
        assert_eq!(find_spec(&specs, "Cooking Range").system_id, None);
    }

    #[test]
    fn same_type_appliances_without_unique_ids_are_rejected() {
        for (inner, expected) in [
            (
                "<Microwave><SystemIdentifier id='M1'/></Microwave><Microwave />",
                "need a SystemIdentifier id each",
            ),
            (
                "<Microwave><SystemIdentifier id='M1'/></Microwave>\
                 <Microwave><SystemIdentifier id='M1'/></Microwave>",
                "duplicate SystemIdentifier id 'M1'",
            ),
        ] {
            let building = parse_building(&minimal_appliance_xml(inner)).expect("should parse");
            let err = resolve_equipment(
                &building,
                building.climate_zone_iecc.as_deref(),
                None,
                &DefaultsStore::empty(),
                None,
                &mut Vec::new(),
            )
            .expect_err("same-type appliances need unique ids");
            assert!(err.to_string().contains(expected), "{err}");
        }
    }

    #[test]
    fn clothes_washer_gain_fractions_match_ochre() {
        let xml = minimal_appliance_xml("<ClothesWasher />");
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let cw = find_spec(&specs, "Clothes Washer");
        let sens = cw.parameters["sensible_gain_fraction"].as_f64().unwrap();
        let lat = cw.parameters["latent_gain_fraction"].as_f64().unwrap();
        assert!((sens - 0.27).abs() < 1e-9, "sensible={sens}, expected 0.27");
        assert!((lat - 0.03).abs() < 1e-9, "latent={lat}, expected 0.03");
    }

    #[test]
    fn dishwasher_gain_fractions_match_ochre() {
        let xml = minimal_appliance_xml("<Dishwasher />");
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let dw = find_spec(&specs, "Dishwasher");
        let sens = dw.parameters["sensible_gain_fraction"].as_f64().unwrap();
        let lat = dw.parameters["latent_gain_fraction"].as_f64().unwrap();
        assert!((sens - 0.30).abs() < 1e-9, "sensible={sens}, expected 0.30");
        assert!((lat - 0.30).abs() < 1e-9, "latent={lat}, expected 0.30");
    }

    #[test]
    fn vented_electric_dryer_gain_fractions() {
        let xml = minimal_appliance_xml(
            "<ClothesDryer><FuelType>electricity</FuelType><Vented>true</Vented></ClothesDryer>",
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let dryer = find_spec(&specs, "Clothes Dryer");
        let sens = dryer.parameters["sensible_gain_fraction"].as_f64().unwrap();
        let lat = dryer.parameters["latent_gain_fraction"].as_f64().unwrap();
        // frac_lost=0.85, gain_factor=0.90 → sens=0.135, lat=0.015
        assert!(
            (sens - 0.135).abs() < 1e-9,
            "sensible={sens}, expected 0.135"
        );
        assert!((lat - 0.015).abs() < 1e-9, "latent={lat}, expected 0.015");
    }

    #[test]
    fn unvented_electric_dryer_gain_fractions() {
        let xml = minimal_appliance_xml(
            "<ClothesDryer><FuelType>electricity</FuelType><Vented>false</Vented></ClothesDryer>",
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let dryer = find_spec(&specs, "Clothes Dryer");
        let sens = dryer.parameters["sensible_gain_fraction"].as_f64().unwrap();
        let lat = dryer.parameters["latent_gain_fraction"].as_f64().unwrap();
        // frac_lost=0.0, gain_factor=0.90 → sens=0.90, lat=0.10
        assert!((sens - 0.90).abs() < 1e-9, "sensible={sens}, expected 0.90");
        assert!((lat - 0.10).abs() < 1e-9, "latent={lat}, expected 0.10");
    }

    #[test]
    fn vented_gas_dryer_gain_fractions() {
        let xml = minimal_appliance_xml(
            "<ClothesDryer><FuelType>natural gas</FuelType><Vented>true</Vented></ClothesDryer>",
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let dryer = find_spec(&specs, "Clothes Dryer");
        let sens = dryer.parameters["sensible_gain_fraction"].as_f64().unwrap();
        let lat = dryer.parameters["latent_gain_fraction"].as_f64().unwrap();
        // OpenStudio-HPXML gives every fuel the electric split:
        // frac_lost 0.85, 0.90 of the rest sensible.
        assert!(
            (sens - 0.135).abs() < 1e-9,
            "sensible={sens}, expected 0.135"
        );
        assert!((lat - 0.015).abs() < 1e-9, "latent={lat}, expected 0.015");
    }

    #[test]
    fn dryer_defaults_to_vented_when_element_absent() {
        let xml =
            minimal_appliance_xml("<ClothesDryer><FuelType>electricity</FuelType></ClothesDryer>");
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .unwrap();
        let dryer = find_spec(&specs, "Clothes Dryer");
        let sens = dryer.parameters["sensible_gain_fraction"].as_f64().unwrap();
        // Defaults to vented (frac_lost=0.85) → sens=0.135
        assert!(
            (sens - 0.135).abs() < 1e-9,
            "should default to vented: sensible={sens}"
        );
    }

    #[test]
    fn no_duct_data_means_no_duct_dse_in_params() {
        let xml = minimal_hvac_xml(
            r#"<HeatingSystem>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingSystemType><Furnace/></HeatingSystemType>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
            </HeatingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let furnace = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace");
        assert!(
            !furnace.parameters.contains_key("duct_dse"),
            "without duct data, duct_dse must not be injected"
        );
    }

    #[test]
    fn room_ac_gets_setpoints_and_no_duct_dse() {
        let xml = hvac_with_ducts_xml(
            r#"<CoolingSystem>
              <CoolingSystemType>room air conditioner</CoolingSystemType>
              <CoolingCapacity>12000</CoolingCapacity>
              <AnnualCoolingEfficiency>
                <Units>EER</Units><Value>10</Value>
              </AnnualCoolingEfficiency>
            </CoolingSystem>
            <HVACControl>
              <SetpointTempCoolingSeason>75</SetpointTempCoolingSeason>
            </HVACControl>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let rac = specs
            .iter()
            .find(|s| s.name == "Room AC")
            .expect("Room Air Conditioner spec must be present");

        // Room AC must NOT get duct DSE params (no ducts for window units).
        assert!(
            !rac.parameters.contains_key("duct_zone_id"),
            "Room Air Conditioner must not have duct_zone_id"
        );
        assert!(
            !rac.parameters.contains_key("duct_zone_type"),
            "Room Air Conditioner must not have duct_zone_type"
        );

        // Room AC must receive cooling setpoints via typed setpoint source.
        let cooling_source: ScheduleSourceConfig = serde_json::from_value(
            rac.parameters
                .get("cooling_setpoint_source")
                .cloned()
                .expect("Room Air Conditioner must receive cooling_setpoint_source"),
        )
        .expect("cooling_setpoint_source must deserialize");
        match cooling_source {
            ScheduleSourceConfig::DailyProfile {
                weekday, weekend, ..
            } => {
                assert_eq!(weekday.len(), 24, "weekday setpoints must have 24 values");
                assert_eq!(weekend.len(), 24, "weekend setpoints must have 24 values");
                let expected_c = conv::temperature_f_to_c(75.0);
                assert!(
                    (weekday[0] - expected_c).abs() < 1e-6,
                    "weekday setpoint should be 75F converted to C"
                );
            }
            other => panic!("expected DailyProfile setpoint source, got {other:?}"),
        }
    }

    /// Both `building.rs::parse_hvac_setpoints` and `resolve_hvac.rs::parse_hvac_setpoint_params`
    /// use the same shared helper. Verify they produce identical output for the same input.
    #[test]
    fn both_setpoint_parsers_produce_same_output() {
        let xml = minimal_hvac_xml(
            r#"<HVACControl>
              <SetpointTempHeatingSeason>68</SetpointTempHeatingSeason>
              <SetpointTempCoolingSeason>75</SetpointTempCoolingSeason>
            </HVACControl>
            <HeatingSystem>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingSystemType><Furnace/></HeatingSystemType>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency><Units>AFUE</Units><Value>0.80</Value></AnnualHeatingEfficiency>
            </HeatingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");

        // Path 1: setpoints parsed into the Building struct by building.rs
        let bldg_heating_wd = building
            .heating_weekday_setpoints_c
            .as_ref()
            .expect("building heating weekday setpoints");
        let bldg_cooling_wd = building
            .cooling_weekday_setpoints_c
            .as_ref()
            .expect("building cooling weekday setpoints");

        // Path 2: setpoints parsed by resolve_equipment → resolve_hvac → parse_hvac_setpoint_params
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let furnace = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace");

        let spec_heating_source: ScheduleSourceConfig = serde_json::from_value(
            furnace
                .parameters
                .get("heating_setpoint_source")
                .cloned()
                .expect("spec heating setpoint source"),
        )
        .expect("heating_setpoint_source must deserialize");
        let spec_heating_wd = match spec_heating_source {
            ScheduleSourceConfig::DailyProfile { weekday, .. } => weekday,
            other => panic!("expected heating DailyProfile setpoint source, got {other:?}"),
        };

        // Both paths should produce the same 24-element array.
        assert_eq!(bldg_heating_wd.len(), 24);
        assert_eq!(spec_heating_wd.len(), 24);
        for (i, (bldg_val, spec_val)) in bldg_heating_wd
            .iter()
            .zip(spec_heating_wd.iter())
            .enumerate()
        {
            assert!(
                (bldg_val - spec_val).abs() < 1e-10,
                "heating setpoint mismatch at index {i}: building={bldg_val}, spec={spec_val}"
            );
        }

        // Verify the actual value: 68°F → °C
        let expected_c = conv::temperature_f_to_c(68.0);
        assert!(
            (bldg_heating_wd[0] - expected_c).abs() < 1e-6,
            "heating setpoint should be 68F converted to C"
        );
        let expected_cool = conv::temperature_f_to_c(75.0);
        assert!(
            (bldg_cooling_wd[0] - expected_cool).abs() < 1e-6,
            "cooling setpoint should be 75F converted to C"
        );
    }

    #[test]
    fn gas_furnace_hpxml_parse_produces_typed_config_with_correct_afue() {
        let xml = minimal_hvac_xml(
            r#"<HeatingSystem>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingSystemType><Furnace/></HeatingSystemType>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency>
                <Units>AFUE</Units>
                <Value>0.96</Value>
              </AnnualHeatingEfficiency>
            </HeatingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let spec = specs
            .iter()
            .find(|s| s.name == "Gas Furnace")
            .expect("Gas Furnace spec must be present");

        let typed = spec
            .typed_config
            .as_ref()
            .expect("Gas Furnace must have a typed config after migration");

        assert!(
            typed.is_typed(),
            "typed_config payload must be Typed variant"
        );

        let cfg: hares_equipment::hvac::heating_config::GasFurnaceConfig =
            typed.typed().expect("must deserialize as GasFurnaceConfig");

        assert!(
            (cfg.afue - 0.96).abs() < 1e-12,
            "afue must be 0.96, got {}",
            cfg.afue
        );
        let expected_w = conv::power_btu_h_to_w(60_000.0);
        assert!(
            (cfg.capacity_w - expected_w).abs() < 1.0,
            "capacity_w must be ~{expected_w:.1} W, got {}",
            cfg.capacity_w
        );
    }

    #[test]
    fn central_ac_hpxml_parse_produces_typed_config_with_correct_eir() {
        let xml = minimal_hvac_xml(
            r#"<CoolingSystem>
              <CoolingSystemFuel>electricity</CoolingSystemFuel>
              <CoolingSystemType>central air conditioner</CoolingSystemType>
              <CoolingCapacity>36000</CoolingCapacity>
              <AnnualCoolingEfficiency>
                <Units>SEER</Units>
                <Value>16</Value>
              </AnnualCoolingEfficiency>
            </CoolingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let spec = specs
            .iter()
            .find(|s| s.name == "Air Conditioner")
            .expect("Air Conditioner spec must be present");

        let typed = spec
            .typed_config
            .as_ref()
            .expect("Air Conditioner must have a typed config after migration");

        assert!(
            typed.is_typed(),
            "typed_config payload must be Typed variant"
        );

        let cfg: hares_equipment::hvac::cooling_config::CentralAirConditionerConfig = typed
            .typed()
            .expect("must deserialize as CentralAirConditionerConfig");

        let expected_eir = 3.412_141_633_f64 / 16.0_f64;
        assert!(
            (cfg.eir - expected_eir).abs() < 1e-12,
            "eir must equal 3.412141633/16={expected_eir:.9}, got {}",
            cfg.eir
        );
        let expected_w = conv::power_btu_h_to_w(36_000.0);
        assert!(
            (cfg.capacity_w - expected_w).abs() < 1.0,
            "capacity_w must be ~{expected_w:.1} W, got {}",
            cfg.capacity_w
        );
    }

    #[test]
    fn dehumidifier_in_appliances_section_produces_typed_config() {
        let xml = minimal_appliance_xml(
            r#"<Dehumidifier>
              <Type>portable</Type>
              <Capacity>30</Capacity>
              <IntegratedEnergyFactor>2.0</IntegratedEnergyFactor>
              <DehumidistatSetpoint>50</DehumidistatSetpoint>
              <FractionDehumidificationLoadServed>1.0</FractionDehumidificationLoadServed>
            </Dehumidifier>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let spec = specs
            .iter()
            .find(|s| s.name == "Dehumidifier")
            .expect("Dehumidifier spec must be present");

        let typed: hares_equipment::hvac::cooling_config::DehumidifierConfig = spec
            .typed_config
            .as_ref()
            .expect("Dehumidifier spec must carry typed config")
            .typed()
            .expect("typed DehumidifierConfig");

        let expected_l_per_day = 30.0 * 0.473_176_473;
        assert!(
            (typed.capacity_liters_per_day.expect("capacity must be set") - expected_l_per_day)
                .abs()
                < 1e-9,
            "capacity_liters_per_day mismatch"
        );
        assert_eq!(typed.integrated_energy_factor, Some(2.0));
        assert_eq!(
            typed.dehumidifier_type,
            Some(hares_equipment::hvac::cooling_config::DehumidifierType::Portable)
        );
        assert!(
            (typed.target_rh.expect("target_rh must be set") - 0.5).abs() < 1e-9,
            "target_rh must be normalized from 50 percent to 0.5"
        );
        assert_eq!(typed.fraction_served, Some(1.0));
    }

    /// An integrated-energy-factor-only dehumidifier with no `<Type>` cannot
    /// be converted, so resolution fails closed naming `Dehumidifier/Type`.
    #[test]
    fn dehumidifier_ief_without_type_fails_resolution() {
        let xml = minimal_appliance_xml(
            r#"<Dehumidifier>
              <Capacity>30</Capacity>
              <IntegratedEnergyFactor>2.0</IntegratedEnergyFactor>
              <FractionDehumidificationLoadServed>1.0</FractionDehumidificationLoadServed>
            </Dehumidifier>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("an IEF-only dehumidifier with no Type must fail resolution");
        assert!(
            matches!(
                err,
                crate::hpxml::HpxmlError::MissingField {
                    path: "Dehumidifier/Type",
                    ..
                }
            ),
            "expected MissingField naming Dehumidifier/Type, got: {err:?}"
        );
    }

    /// HPXML Generator: gas generator with ElectricalPowerOutput and annual energy figures
    /// → rated_power_kw and eta_electric are emitted with correct values.
    #[test]
    fn hpxml_gas_generator_emits_capacity_and_efficiency() {
        // 10 kW output, 120 kBtu/h consumption at rated load.
        // Annual figures: 8760 kWh out, 105_120 kBtu in (≈ 8760 * 12 kBtu/h assumed)
        // eta = 8760 / (105_120 * 0.29307107) ≈ 0.2844
        let annual_out_kwh = 8_760.0_f64;
        let annual_cons_kbtu = 105_120.0_f64;
        let expected_eta = annual_out_kwh / (annual_cons_kbtu * 0.293_071_07);

        let xml = minimal_wh_xml(&format!(
            r#"<extension>
          <Generators>
            <Generator>
              <SystemIdentifier id="gen-1"/>
              <FuelType>natural gas</FuelType>
              <ElectricalPowerOutput>10.0</ElectricalPowerOutput>
              <AnnualOutputkWh>{annual_out_kwh}</AnnualOutputkWh>
              <AnnualConsumptionkBtu>{annual_cons_kbtu}</AnnualConsumptionkBtu>
            </Generator>
          </Generators>
        </extension>"#
        ));
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");
        let generator = specs
            .iter()
            .find(|s| s.name == "Gas Generator")
            .expect("Gas Generator spec must be present");

        let rated_power = generator
            .parameters
            .get("rated_power_w")
            .and_then(Value::as_f64)
            .expect("rated_power_w must be present");
        assert!(
            (rated_power - 10000.0).abs() < 1e-9,
            "rated_power_w={rated_power}, expected 10000.0"
        );

        let eta = generator
            .parameters
            .get("eta_electric")
            .and_then(Value::as_f64)
            .expect("eta_electric must be present");
        assert!(
            (eta - expected_eta).abs() < 1e-6,
            "eta_electric={eta:.6}, expected {expected_eta:.6}"
        );
    }

    // --- HeatingCapacity17F ratio ---
    // HeatingCapacity17F (21600 BTU/h) with HeatingCapacity (36000 BTU/h) must
    // produce capacity_ratio_at_17f ≈ 0.600 in the ASHP Heater typed config.
    // This test FAILS until the resolver reads HeatingCapacity17F.
    #[test]
    fn ashp_heating_capacity_17f_ratio_is_parsed_into_typed_config() {
        let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1500</ConditionedFloorArea>
          <ConditionedBuildingVolume>12000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <HeatingCapacity>36000.0</HeatingCapacity>
            <HeatingCapacity17F>21600.0</HeatingCapacity17F>
            <CoolingCapacity>36000.0</CoolingCapacity>
          </HeatPump>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let heater = specs
            .iter()
            .find(|s| s.name == "ASHP Heater")
            .expect("ASHP Heater spec must be present");

        let ratio = heater
            .parameters
            .get("capacity_ratio_at_17f")
            .and_then(Value::as_f64)
            .expect(
                "HeatingCapacity17F must be parsed and stored as capacity_ratio_at_17f in params",
            );

        assert!(
            (ratio - 0.600).abs() < 0.01,
            "capacity_ratio_at_17f = {ratio:.4}, expected ~0.600 (21600/36000)"
        );

        let typed: hares_equipment::HeatPumpHeaterConfig = heater
            .typed_config
            .as_ref()
            .expect("heater spec must carry typed config")
            .typed()
            .expect("heater typed config must deserialise");
        let typed_ratio = typed
            .capacity_ratio_at_17f
            .expect("capacity_ratio_at_17f must be present in typed config");
        assert!(
            (typed_ratio - 0.600).abs() < 0.01,
            "typed capacity_ratio_at_17f = {typed_ratio:.4}, expected ~0.600 (21600/36000)"
        );
    }

    // Absence of HeatingCapacity17F must not produce an error or set the ratio field.
    #[test]
    fn ashp_without_heating_capacity_17f_has_none_ratio() {
        let xml = r#"
<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction>
          <ConditionedFloorArea>1500</ConditionedFloorArea>
          <ConditionedBuildingVolume>12000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
          <NumberofBedrooms>3</NumberofBedrooms>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>
        <HVAC>
          <HeatPump>
            <HeatPumpType>air-to-air</HeatPumpType>
            <HeatingCapacity>36000.0</HeatingCapacity>
            <CoolingCapacity>36000.0</CoolingCapacity>
          </HeatPump>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>
"#;
        let building = parse_building(xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment must not error when HeatingCapacity17F is absent");

        let heater = specs
            .iter()
            .find(|s| s.name == "ASHP Heater")
            .expect("ASHP Heater spec must be present");

        let typed: hares_equipment::HeatPumpHeaterConfig = heater
            .typed_config
            .as_ref()
            .expect("heater spec must carry typed config")
            .typed()
            .expect("heater typed config must deserialise");
        assert!(
            typed.capacity_ratio_at_17f.is_none(),
            "capacity_ratio_at_17f must be None when HeatingCapacity17F is absent"
        );
    }

    // Unsupported HeatPumpType must produce a hard error, not a silent HVAC skip.

    #[test]
    fn heat_pump_ground_to_air_produces_gshp_specs() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>ground-to-air</HeatPumpType>
          <HeatingCapacity>36000</HeatingCapacity>
          <CoolingCapacity>36000</CoolingCapacity>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("xml parses");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("ground-to-air must succeed with GSHP model");
        let heater = specs
            .iter()
            .find(|s| s.name == "GSHP Heater")
            .expect("GSHP Heater spec must be present");
        let cooler = specs
            .iter()
            .find(|s| s.name == "GSHP Cooler")
            .expect("GSHP Cooler spec must be present");
        assert_eq!(heater.fuel_type, FuelType::Electric);
        assert_eq!(cooler.fuel_type, FuelType::Electric);
    }

    #[test]
    fn heat_pump_water_loop_to_air_produces_wshp_specs() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>water-loop-to-air</HeatPumpType>
          <HeatingCapacity>36000</HeatingCapacity>
          <CoolingCapacity>36000</CoolingCapacity>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("xml parses");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("water-loop-to-air must resolve to WSHP equipment");
        let heater = specs
            .iter()
            .find(|s| s.name == "WSHP Heater")
            .expect("WSHP Heater spec must be present");
        let cooler = specs
            .iter()
            .find(|s| s.name == "WSHP Cooler")
            .expect("WSHP Cooler spec must be present");
        assert_eq!(heater.fuel_type, FuelType::Electric);
        assert_eq!(cooler.fuel_type, FuelType::Electric);
    }

    #[test]
    fn heat_pump_water_to_air_produces_wshp_specs() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>water-to-air</HeatPumpType>
          <HeatingCapacity>36000</HeatingCapacity>
          <CoolingCapacity>36000</CoolingCapacity>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("xml parses");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("water-to-air must resolve to WSHP equipment");
        let heater = specs
            .iter()
            .find(|s| s.name == "WSHP Heater")
            .expect("WSHP Heater spec must be present");
        let cooler = specs
            .iter()
            .find(|s| s.name == "WSHP Cooler")
            .expect("WSHP Cooler spec must be present");
        assert_eq!(heater.fuel_type, FuelType::Electric);
        assert_eq!(cooler.fuel_type, FuelType::Electric);
    }

    #[test]
    fn heat_pump_air_to_air_produces_ashp_specs() {
        let xml = minimal_hvac_xml(
            r#"<HeatPump>
          <HeatPumpType>air-to-air</HeatPumpType>
          <HeatingCapacity>36000</HeatingCapacity>
          <CoolingCapacity>36000</CoolingCapacity>
        </HeatPump>"#,
        );
        let building = parse_building(&xml).expect("xml parses");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("air-to-air must succeed");
        let heater = specs
            .iter()
            .find(|s| s.name == "ASHP Heater")
            .expect("ASHP Heater spec must be present");
        let cooler = specs
            .iter()
            .find(|s| s.name == "ASHP Cooler")
            .expect("ASHP Cooler spec must be present");
        assert_eq!(heater.fuel_type, FuelType::Electric);
        assert_eq!(cooler.fuel_type, FuelType::Electric);
    }

    // ── loop wiring tests (T-0141) ────────────────────────────────────

    fn minimal_combi_xml(systems_inner: &str) -> String {
        format!(
            r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site><SiteType>suburban</SiteType></Site>
        <BuildingConstruction><NumberofBedrooms>3</NumberofBedrooms><ConditionedFloorArea>1000</ConditionedFloorArea><ConditionedBuildingVolume>8000</ConditionedBuildingVolume><NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade></BuildingConstruction>
      </BuildingSummary>
      <Enclosure><Walls /></Enclosure>
      <Systems>{systems_inner}</Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
        )
    }

    #[test]
    fn combi_boiler_indirect_tank_preserves_loop_id_and_controller_metadata() {
        let xml = minimal_combi_xml(
            r#"<HVAC>
              <HeatingSystem>
                <SystemIdentifier id="boiler1"/>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingCapacity>60000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                  <Units>AFUE</Units><Value>0.95</Value>
                </AnnualHeatingEfficiency>
              </HeatingSystem>
              <HVACControl>
                <ConnectedDevice>
                  <IsConnected>true</IsConnected>
                  <DemandResponseCapability>true</DemandResponseCapability>
                </ConnectedDevice>
              </HVACControl>
            </HVAC>
            <WaterHeating>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                <RelatedHVACSystem idref="boiler1"/>
                <TankVolume>40</TankVolume>
              </WaterHeatingSystem>
            </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let boiler = specs
            .iter()
            .find(|s| s.name == "Gas Boiler")
            .expect("Gas Boiler spec must be present");
        let indirect_tank = specs
            .iter()
            .find(|s| s.name == "Indirect Tank")
            .expect("Indirect Tank spec must be present");

        // Verify the loop ID was wired to both typed configs.
        let boiler_cfg: hares_equipment::GasBoilerConfig = boiler
            .typed_config
            .as_ref()
            .expect("boiler typed config")
            .typed()
            .expect("GasBoilerConfig");
        let tank_cfg: hares_equipment::IndirectTankConfig = indirect_tank
            .typed_config
            .as_ref()
            .expect("tank typed config")
            .typed()
            .expect("IndirectTankConfig");

        assert_eq!(
            boiler_cfg.loop_id,
            Some(1),
            "boiler loop_id must be 1, got {:?}",
            boiler_cfg.loop_id
        );
        assert_eq!(
            tank_cfg.boiler_loop_id,
            Some(1),
            "indirect tank boiler_loop_id must be 1, got {:?}",
            tank_cfg.boiler_loop_id
        );
        assert_eq!(
            boiler
                .typed_config
                .as_ref()
                .expect("boiler typed config")
                .hvac_controller
                .connectivity(),
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            "loop wiring must not discard the boiler's controller metadata"
        );
    }

    #[test]
    fn indirect_tank_without_related_hvac_system_keeps_none_boiler_loop_id() {
        let xml = minimal_combi_xml(
            r#"<HVAC>
              <HeatingSystem>
                <SystemIdentifier id="boiler1"/>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingCapacity>60000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                  <Units>AFUE</Units><Value>0.95</Value>
                </AnnualHeatingEfficiency>
              </HeatingSystem>
            </HVAC>
            <WaterHeating>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                <TankVolume>40</TankVolume>
              </WaterHeatingSystem>
            </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let tank_cfg: hares_equipment::IndirectTankConfig = specs
            .iter()
            .find(|s| s.name == "Indirect Tank")
            .expect("Indirect Tank spec")
            .typed_config
            .as_ref()
            .expect("tank typed config")
            .typed()
            .expect("IndirectTankConfig");

        assert_eq!(
            tank_cfg.boiler_loop_id, None,
            "without RelatedHVACSystem, boiler_loop_id must remain None"
        );
    }

    /// An indirect tank whose RelatedHVACSystem idref names a system that
    /// is not among the resolved specs is a resolve error naming the tank
    /// and the idref it named, never a silently unwired tank.
    #[test]
    fn indirect_tank_idref_to_missing_system_is_a_resolve_error() {
        let xml = minimal_combi_xml(
            r#"<HVAC>
              <HeatingSystem>
                <SystemIdentifier id="boiler1"/>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingCapacity>60000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                  <Units>AFUE</Units><Value>0.95</Value>
                </AnnualHeatingEfficiency>
              </HeatingSystem>
            </HVAC>
            <WaterHeating>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                <RelatedHVACSystem idref="ghost-boiler"/>
                <TankVolume>40</TankVolume>
              </WaterHeatingSystem>
            </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("a dangling wiring target is a resolve error");

        let message = err.to_string();
        assert!(
            message.contains("Indirect Tank") && message.contains("ghost-boiler"),
            "the error names the tank and the idref it named: {message}"
        );
    }

    /// An indirect tank whose RelatedHVACSystem idref names a resolved
    /// system that is not a boiler (here a storage water heater) is a
    /// resolve error naming the tank, the idref and the target, never a
    /// silently unwired tank.
    #[test]
    fn indirect_tank_idref_to_non_boiler_is_a_resolve_error() {
        let xml = minimal_combi_xml(
            r#"<HVAC>
              <HeatingSystem>
                <SystemIdentifier id="boiler1"/>
                <HeatingSystemFuel>natural gas</HeatingSystemFuel>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingCapacity>60000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                  <Units>AFUE</Units><Value>0.95</Value>
                </AnnualHeatingEfficiency>
              </HeatingSystem>
            </HVAC>
            <WaterHeating>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                <RelatedHVACSystem idref="wh2"/>
                <TankVolume>40</TankVolume>
              </WaterHeatingSystem>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh2"/>
                <FuelType>natural gas</FuelType>
                <WaterHeaterType>storage water heater</WaterHeaterType>
                <TankVolume>50</TankVolume>
                <EnergyFactor>0.59</EnergyFactor>
                <HeatingCapacity>36000</HeatingCapacity>
              </WaterHeatingSystem>
            </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let err = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect_err("a non-boiler wiring target is a resolve error");

        let message = err.to_string();
        assert!(
            message.contains("Indirect Tank")
                && message.contains("wh2")
                && message.contains("Gas Water Heater"),
            "the error names the tank, the idref and the non-boiler target: {message}"
        );
    }

    #[test]
    fn standalone_boiler_without_indirect_tank_keeps_none_loop_id() {
        let xml = minimal_hvac_xml(
            r#"<HeatingSystem>
              <SystemIdentifier id="boiler1"/>
              <HeatingSystemFuel>natural gas</HeatingSystemFuel>
              <HeatingSystemType><Boiler/></HeatingSystemType>
              <HeatingCapacity>60000</HeatingCapacity>
              <AnnualHeatingEfficiency>
                <Units>AFUE</Units><Value>0.95</Value>
              </AnnualHeatingEfficiency>
            </HeatingSystem>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let boiler_cfg: hares_equipment::GasBoilerConfig = specs
            .iter()
            .find(|s| s.name == "Gas Boiler")
            .expect("Gas Boiler spec")
            .typed_config
            .as_ref()
            .expect("boiler typed config")
            .typed()
            .expect("GasBoilerConfig");

        assert_eq!(
            boiler_cfg.loop_id, None,
            "standalone boiler without indirect tank must keep loop_id None"
        );
    }

    #[test]
    fn electric_boiler_indirect_tank_pair_wired_correctly() {
        let xml = minimal_combi_xml(
            r#"<HVAC>
              <HeatingSystem>
                <SystemIdentifier id="boiler1"/>
                <HeatingSystemFuel>electricity</HeatingSystemFuel>
                <HeatingSystemType><Boiler/></HeatingSystemType>
                <HeatingCapacity>30000</HeatingCapacity>
                <AnnualHeatingEfficiency>
                  <Units>Percent</Units><Value>100</Value>
                </AnnualHeatingEfficiency>
              </HeatingSystem>
            </HVAC>
            <WaterHeating>
              <WaterHeatingSystem>
                <SystemIdentifier id="wh1"/>
                <FuelType>electricity</FuelType>
                <WaterHeaterType>space-heating boiler with storage tank</WaterHeaterType>
                <RelatedHVACSystem idref="boiler1"/>
                <TankVolume>40</TankVolume>
              </WaterHeatingSystem>
            </WaterHeating>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let boiler_cfg: hares_equipment::ElectricBoilerConfig = specs
            .iter()
            .find(|s| s.name == "Electric Boiler")
            .expect("Electric Boiler spec")
            .typed_config
            .as_ref()
            .expect("boiler typed config")
            .typed()
            .expect("ElectricBoilerConfig");
        let tank_cfg: hares_equipment::IndirectTankConfig = specs
            .iter()
            .find(|s| s.name == "Indirect Tank")
            .expect("Indirect Tank spec")
            .typed_config
            .as_ref()
            .expect("tank typed config")
            .typed()
            .expect("IndirectTankConfig");

        assert_eq!(boiler_cfg.loop_id, Some(1));
        assert_eq!(tank_cfg.boiler_loop_id, Some(1));
    }

    fn typed_spec_with<T: hares_equipment::EquipmentTypedConfig>(
        name: &str,
        config: T,
    ) -> super::EquipmentSpec {
        let mut spec = make_spec(name);
        spec.typed_config = Some(
            hares_equipment::EquipmentConfig::from_typed(
                name.to_string(),
                name.to_string(),
                config,
            )
            .expect("the test config builds"),
        );
        spec
    }

    fn gas_boiler_config() -> hares_equipment::GasBoilerConfig {
        hares_equipment::GasBoilerConfig {
            loop_id: None,
            capacity_w: 10_000.0,
            afue: 0.85,
            ..Default::default()
        }
    }

    /// The wiring pass's silent paths are errors: a boiler spec whose typed
    /// payload is a different config type, a wiring target that is not a
    /// boiler, and a tank spec whose payload is not an `IndirectTankConfig`
    /// each fail naming the equipment, the expected config type and the
    /// loop id. A boiler pending autosizing (typed config `None`) is not an
    /// error: its id goes into its raw parameters, which the post-autosize
    /// rebuild reads.
    #[test]
    fn indirect_tank_wiring_errors() {
        use super::{set_boiler_loop_id, set_indirect_tank_boiler_loop_id};

        // A boiler spec whose typed payload is a different config type: the
        // spec is named "Electric Boiler" but its payload's type name is the
        // GasBoilerConfig's, so the ElectricBoilerConfig read fails.
        let mut specs = vec![typed_spec_with("Electric Boiler", gas_boiler_config())];
        let err = set_boiler_loop_id(&mut specs, 0, 1).expect_err("the type mismatch fails");
        let message = err.to_string();
        assert!(
            message.contains("Electric Boiler")
                && message.contains("Gas Boiler")
                && message.contains('1'),
            "the error names the equipment, the expected config type and the loop id: {message}"
        );

        // A wiring target that is not a boiler.
        let mut specs = vec![make_spec("Gas Water Heater")];
        let err = set_boiler_loop_id(&mut specs, 0, 1).expect_err("a non-boiler target fails");
        let message = err.to_string();
        assert!(
            message.contains("Gas Water Heater") && message.contains('1'),
            "the error names the equipment and the loop id: {message}"
        );

        // A tank spec whose payload is not an IndirectTankConfig.
        let mut specs = vec![typed_spec_with("Indirect Tank", gas_boiler_config())];
        let err = set_indirect_tank_boiler_loop_id(&mut specs, 0, 1)
            .expect_err("the type mismatch fails");
        let message = err.to_string();
        assert!(
            message.contains("Indirect Tank")
                && message.contains("config type mismatch")
                && message.contains('1'),
            "the error names the equipment, the expected config type and the loop id: {message}"
        );

        // A boiler pending autosizing takes its id into its raw parameters.
        let mut specs = vec![make_spec("Gas Boiler")];
        assert!(specs[0].typed_config.is_none());
        set_boiler_loop_id(&mut specs, 0, 1)
            .expect("a pending boiler is wired through its parameters");
        assert_eq!(
            specs[0].parameters.get("loop_id"),
            Some(&serde_json::json!(1)),
            "the wired loop id lives in the parameters the post-autosize rebuild reads"
        );
    }

    /// The wiring pass writes the wired id into the boiler's raw parameters
    /// alongside its typed config, so the post-autosize rebuild (which reads
    /// the parameters) carries the id the boiler was wired with.
    #[test]
    fn wiring_writes_the_loop_id_into_the_boilers_parameters() {
        use super::set_boiler_loop_id;

        let mut specs = vec![typed_spec_with("Gas Boiler", gas_boiler_config())];
        specs[0]
            .typed_config
            .as_mut()
            .expect("boiler typed config")
            .electrical_bus_id = hares_types::BusId(1);
        set_boiler_loop_id(&mut specs, 0, 1).expect("the wired boiler takes its id");
        assert_eq!(
            specs[0].parameters.get("loop_id"),
            Some(&serde_json::json!(1)),
            "the wired loop id lives in the parameters the post-autosize rebuild reads"
        );
        let boiler_cfg: hares_equipment::GasBoilerConfig = specs[0]
            .typed_config
            .as_ref()
            .expect("boiler typed config")
            .typed()
            .expect("GasBoilerConfig");
        assert_eq!(boiler_cfg.loop_id, Some(1));
        assert_eq!(
            specs[0]
                .typed_config
                .as_ref()
                .expect("boiler typed config")
                .electrical_bus_id,
            hares_types::BusId(1),
            "rewriting the typed payload must preserve the electrical bus sidecar"
        );
    }

    #[test]
    fn indirect_tank_wiring_preserves_electrical_bus_sidecar() {
        use super::set_indirect_tank_boiler_loop_id;

        let config: hares_equipment::IndirectTankConfig =
            serde_json::from_value(json!({})).expect("the optional tank fields default");
        let mut specs = vec![typed_spec_with("Indirect Tank", config)];
        specs[0]
            .typed_config
            .as_mut()
            .expect("tank typed config")
            .electrical_bus_id = hares_types::BusId(1);

        set_indirect_tank_boiler_loop_id(&mut specs, 0, 1)
            .expect("the indirect tank takes its boiler loop id");

        assert_eq!(
            specs[0]
                .typed_config
                .as_ref()
                .expect("tank typed config")
                .electrical_bus_id,
            hares_types::BusId(1)
        );
    }

    fn make_spec(name: &str) -> super::EquipmentSpec {
        super::build_spec(
            name.to_string(),
            FuelType::Electric,
            Map::new(),
            &DefaultsStore::empty(),
        )
    }

    #[test]
    fn assign_instance_names_numbers_collisions_only() {
        let mut specs = vec![
            make_spec("PV"),
            make_spec("PV"),
            make_spec("Battery"),
            make_spec("Gas Furnace"),
            make_spec("Gas Furnace"),
            make_spec("Gas Furnace"),
            make_spec("EV"),
        ];
        super::assign_instance_names(&mut specs);

        assert_eq!(specs[0].instance_name.as_deref(), Some("PV #1"));
        assert_eq!(specs[1].instance_name.as_deref(), Some("PV #2"));
        assert_eq!(specs[2].instance_name.as_deref(), None);
        assert_eq!(specs[3].instance_name.as_deref(), Some("Gas Furnace #1"));
        assert_eq!(specs[4].instance_name.as_deref(), Some("Gas Furnace #2"));
        assert_eq!(specs[5].instance_name.as_deref(), Some("Gas Furnace #3"));
        assert_eq!(specs[6].instance_name.as_deref(), None);
    }

    #[test]
    fn single_instance_keeps_bare_name() {
        let mut specs = vec![make_spec("PV"), make_spec("Battery"), make_spec("EV")];
        super::assign_instance_names(&mut specs);
        assert_eq!(specs[0].instance_name.as_deref(), None);
        assert_eq!(specs[1].instance_name.as_deref(), None);
        assert_eq!(specs[2].instance_name.as_deref(), None);
        assert_eq!(specs[0].name, "PV");
    }

    #[test]
    fn two_pv_from_hpxml_get_distinct_instance_names() {
        let xml = minimal_wh_xml(
            r#"<Photovoltaics>
          <PVSystem>
            <SystemIdentifier id="PV1"/>
            <Tracking>fixed</Tracking>
            <MaxPowerOutput>5000</MaxPowerOutput>
            <ArrayTilt>30</ArrayTilt>
            <ArrayAzimuth>180</ArrayAzimuth>
            <ModuleType>standard</ModuleType>
            <SystemLossesFraction>0.14</SystemLossesFraction>
          </PVSystem>
          <PVSystem>
            <SystemIdentifier id="PV2"/>
            <Tracking>fixed</Tracking>
            <MaxPowerOutput>3000</MaxPowerOutput>
            <ArrayTilt>20</ArrayTilt>
            <ArrayAzimuth>200</ArrayAzimuth>
            <ModuleType>premium</ModuleType>
            <SystemLossesFraction>0.12</SystemLossesFraction>
          </PVSystem>
        </Photovoltaics>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let pv_specs: Vec<_> = specs.iter().filter(|s| s.name == "PV").collect();
        assert_eq!(pv_specs.len(), 2, "expected 2 PV specs");

        assert_eq!(pv_specs[0].name, "PV");
        assert_eq!(pv_specs[1].name, "PV");
        assert_eq!(pv_specs[0].instance_name.as_deref(), Some("PV #1"));
        assert_eq!(pv_specs[1].instance_name.as_deref(), Some("PV #2"));

        assert_eq!(pv_specs[0].system_id.as_deref(), Some("PV1"));
        assert_eq!(pv_specs[1].system_id.as_deref(), Some("PV2"));
    }

    #[test]
    fn two_batteries_from_hpxml_get_distinct_instance_names() {
        let xml = minimal_wh_xml(
            r#"<Batteries>
          <Battery>
            <SystemIdentifier id="bat1"/>
            <NominalCapacity><Value>10</Value><Units>kWh</Units></NominalCapacity>
            <RatedPowerOutput>5000</RatedPowerOutput>
          </Battery>
          <Battery>
            <SystemIdentifier id="bat2"/>
            <NominalCapacity><Value>13.5</Value><Units>kWh</Units></NominalCapacity>
            <RatedPowerOutput>7000</RatedPowerOutput>
          </Battery>
        </Batteries>"#,
        );
        let building = parse_building(&xml).expect("should parse");
        let specs = resolve_equipment(
            &building,
            building.climate_zone_iecc.as_deref(),
            None,
            &DefaultsStore::empty(),
            None,
            &mut Vec::new(),
        )
        .expect("resolve_equipment");

        let bat_specs: Vec<_> = specs.iter().filter(|s| s.name == "Battery").collect();
        assert_eq!(bat_specs.len(), 2);
        assert_eq!(bat_specs[0].instance_name.as_deref(), Some("Battery #1"));
        assert_eq!(bat_specs[1].instance_name.as_deref(), Some("Battery #2"));
        assert_eq!(bat_specs[0].system_id.as_deref(), Some("bat1"));
        assert_eq!(bat_specs[1].system_id.as_deref(), Some("bat2"));
    }
}
