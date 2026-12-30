//! Equipment configuration and parameter types.

use std::collections::HashMap;
use std::fmt;

use hares_types::rng::RngStream;
use hares_types::{BusId, HaresError, HvacControllerMetadata, ZoneId};
use serde::{Deserialize, Serialize};

mod finite_walk;

/// Machine-readable record of per-hour strict-inversion midpoint
/// reconciliation during HPXML parsing. Carried on `EquipmentConfig` so
/// downstream consumers (dashboards, Python introspection, CSV diagnostics)
/// can detect and report that the values they see are not the values the user
/// supplied.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SetpointReconciliation {
    pub day: String,
    pub original_heating_c: [f64; 24],
    pub original_cooling_c: [f64; 24],
    pub adjusted_heating_c: [f64; 24],
    pub adjusted_cooling_c: [f64; 24],
}

/// Common config key for equipment ID in `ConfigPayload::Raw` payloads.
/// Typed configs carry this as a struct field instead.
pub const KEY_EQUIPMENT_ID: &str = "equipment_id";

#[cfg(test)]
thread_local! {
    /// Every key a raw read on this thread asked for, so a test can show
    /// that each parameter on a load's list has a reader.
    pub(crate) static RAW_READS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Tri-state `equipment_id` resolution from either payload kind — the single
/// home for equipment-identity config reads.
///
/// Returns:
/// - `Ok(None)` — the key is absent (the caller decides the default:
///   constructors stamp the unassigned sentinel `0`; init re-assignment
///   sites preserve the descriptor's current id);
/// - `Ok(Some(id))` — the key is present and valid (non-negative integer
///   within `u32` range); `Some(0)` is the *explicit* unassigned sentinel,
///   distinct from absence;
/// - `Err` — the key is present but malformed (non-finite, negative,
///   fractional, or above `u32::MAX`), as a typed equipment error naming
///   the value.
///
/// Reads the `Raw` payload's map first (custom-equipment adapter path), then
/// the `Typed` payload's JSON object (where the dwelling assembly injects the
/// id and where `#[serde(flatten)]`-ed heat-pump configs expose
/// `common.equipment_id` at the top level), so both payload kinds resolve
/// identity through this one function.
pub fn equipment_id_from_config(config: &EquipmentConfig) -> crate::Result<Option<u32>> {
    let raw = config
        .get_f64(KEY_EQUIPMENT_ID)
        .or_else(|| match &config.payload {
            ConfigPayload::Typed { data, .. } => {
                data.get(KEY_EQUIPMENT_ID).and_then(|v| v.as_f64())
            }
            ConfigPayload::Raw { .. } => None,
        });
    let Some(value) = raw else {
        return Ok(None);
    };
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 || value > u32::MAX as f64 {
        return Err(hares_types::HaresError::Equipment(format!(
            "invalid equipment_id value {value} for equipment '{}': \
             must be a non-negative integer within u32 range",
            config.name
        )));
    }
    Ok(Some(value as u32))
}

/// Descriptor id for an infallible constructor to stamp from its config:
/// the configured id when present and valid, else the unassigned sentinel
/// `0`.
///
/// A malformed value also maps to the sentinel: `new()` constructors cannot
/// return errors, and the sentinel never silently survives into a dwelling —
/// assembly validation rejects id `0` outright, and `Dwelling::add_equipment`
/// auto-assigns over it (under which equipment ids are dwelling-assigned
/// rather than configurable). The typed-error arm of
/// [`equipment_id_from_config`] is the contract error-returning `init()`
/// boundaries use.
pub fn constructor_equipment_id(config: &EquipmentConfig) -> u32 {
    match equipment_id_from_config(config) {
        Ok(id) => id.unwrap_or(0),
        Err(err) => {
            tracing::warn!(
                equipment = %config.name,
                error = %err,
                "malformed equipment_id in config; stamping the unassigned sentinel 0 \
                 (rejected by dwelling assembly, auto-assigned by add_equipment)"
            );
            0
        }
    }
}
/// Common config key for zone ID in `ConfigPayload::Raw` payloads.
/// Typed configs carry this as a struct field instead.
pub const KEY_ZONE_ID: &str = "zone_id";

/// Config key for the duct zone ID in raw payloads and inside typed
/// `duct`/`ducts` sub-objects.
pub const KEY_DUCT_ZONE_ID: &str = "duct_zone_id";

/// Parse an optional zone id from a named config key, fail-closed.
///
/// The single source of truth for zone-ID validation across both payload
/// kinds, so a malformed zone cannot look absent and fall through to a
/// default:
///
/// - the key absent (or, for a typed payload, `Value::Null`) is `Ok(None)`;
/// - a finite integral number in `1..=u16::MAX` is `Ok(Some(zone))`;
/// - every other present value (0, negative, fractional, out of range,
///   non-finite, or a non-number type) is a typed equipment error naming the
///   key, the received value, and the equipment.
///
/// A raw payload's value is inspected as a [`ConfigValue`], not through
/// `get_f64`, so a present `Text`/`Bool`/`FloatArray` value fails closed
/// instead of reading as absent; a typed payload's value is read as JSON.
///
/// # Errors
///
/// The key is present but not a finite integral number in `1..=u16::MAX`.
pub fn parse_zone_id_key(config: &EquipmentConfig, key: &str) -> crate::Result<Option<ZoneId>> {
    if let Some(data) = config.raw_data()
        && let Some(value) = data.get(key)
    {
        return match value {
            ConfigValue::Float(raw) => validate_zone_number(*raw)
                .map(Some)
                .ok_or_else(|| invalid_zone_id_error(config, key, &raw.to_string())),
            other => Err(invalid_zone_id_error(config, key, &format!("{other:?}"))),
        };
    }
    if let ConfigPayload::Typed { data, .. } = &config.payload {
        return parse_typed_zone_id_key(data, key)
            .map_err(|received| invalid_zone_id_error(config, key, &received));
    }
    Ok(None)
}

/// Read a zone key from typed JSON, returning the received value for the
/// caller to place in its own error context.
fn parse_typed_zone_id_key(data: &serde_json::Value, key: &str) -> Result<Option<ZoneId>, String> {
    let Some(value) = data.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    match value.as_f64() {
        Some(raw) => validate_zone_number(raw)
            .map(Some)
            .ok_or_else(|| raw.to_string()),
        None => Err(value.to_string()),
    }
}

fn validate_zone_number(raw: f64) -> Option<ZoneId> {
    if !raw.is_finite() || raw.fract() != 0.0 || !(1.0..=u16::MAX as f64).contains(&raw) {
        return None;
    }
    Some(ZoneId(raw as u16))
}

/// Canonicalize a valid integral JSON float before serde reads a concrete
/// config's `Option<u16>` zone field. JSON's `1` and `1.0` carry the same
/// zone number, but serde_json otherwise rejects the floating-point spelling.
/// Invalid values remain untouched for the strict parser or schema to reject.
fn normalize_typed_zone_field(obj: &mut serde_json::Value, key: &str) {
    let Some(raw) = obj.get(key).and_then(serde_json::Value::as_f64) else {
        return;
    };
    if let Some(zone) = validate_zone_number(raw) {
        obj[key] = serde_json::Value::from(zone.0);
    }
}

fn normalize_typed_zone_id(data: &mut serde_json::Value) {
    normalize_typed_zone_field(data, KEY_ZONE_ID);
    for container in ["duct", "ducts"] {
        if let Some(duct_obj) = data.get_mut(container)
            && duct_obj.is_object()
        {
            normalize_typed_zone_field(duct_obj, KEY_DUCT_ZONE_ID);
        }
    }
}

/// Validate a typed payload's schema-owned nested `duct.duct_zone_id` or
/// `ducts.duct_zone_id` field before serde reads `Option<u16>`.
fn validate_typed_nested_duct_zone_id_value(
    data: &serde_json::Value,
) -> Result<(), (&'static str, String)> {
    for container in ["duct", "ducts"] {
        if let Some(duct_obj) = data.get(container)
            && duct_obj.is_object()
            && let Err(received) = parse_typed_zone_id_key(duct_obj, KEY_DUCT_ZONE_ID)
        {
            return Err((container, received));
        }
    }
    Ok(())
}

fn invalid_zone_id_message(key: &str, received: &str, equipment: Option<&str>) -> String {
    let equipment = equipment.map_or_else(String::new, |name| format!(" for equipment '{name}'"));
    format!(
        "invalid {key} value '{received}'{equipment}: zone ids must be a \
         finite integer in 1..={} (zones are 1-indexed)",
        u16::MAX
    )
}

fn invalid_zone_id_error(config: &EquipmentConfig, key: &str, received: &str) -> HaresError {
    HaresError::Equipment(invalid_zone_id_message(key, received, Some(&config.name)))
}

/// Descriptor zone for an infallible constructor to stamp from its config:
/// the configured zone when present and valid, else `None` (the served zone
/// is then resolved from the dwelling's zone map at `init`).
///
/// A malformed value also maps to `None`: `new()` constructors cannot return
/// errors, and the subsequent `init()` call re-reads the key through the
/// strict [`parse_zone_id_key`] and fails the build, so a malformed value is
/// never silently accepted. The error is logged so the constructor-time
/// decision is not invisible.
pub fn constructor_zone_id(config: &EquipmentConfig) -> Option<ZoneId> {
    match parse_zone_id_key(config, KEY_ZONE_ID) {
        Ok(zone) => zone,
        Err(err) => {
            tracing::warn!(
                equipment = %config.name,
                error = %err,
                "malformed zone_id in config; the constructor leaves the zone unresolved \
                 (init fails closed)"
            );
            None
        }
    }
}

/// Raw config key scaling a scheduled load's power and fuel schedules.
pub const KEY_USAGE_MULTIPLIER: &str = "usage_multiplier";

/// Catches the config keys no other field of a `#[serde(flatten)]`-ed struct
/// consumed, failing deserialization and naming them.
///
/// `deny_unknown_fields` cannot sit on a flattened struct (serde's flatten
/// machinery hands every flattened member the full remaining map, so a
/// member cannot tell its own keys from its siblings'), which is why the
/// heat-pump heater and cooler configs, whose `common` and `defrost` parts
/// are flattened, were permissive about unknown keys. This field closes
/// that hole: as the LAST flattened member it receives exactly the keys
/// every other field left over, and any leftover is a deserialization error
/// listing the key. It serializes as an empty map, so a payload built from
/// the struct never carries it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RejectUnknownKeys;

impl Serialize for RejectUnknownKeys {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        serializer.serialize_map(Some(0))?.end()
    }
}

impl<'de> Deserialize<'de> for RejectUnknownKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let leftover = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        if leftover.is_empty() {
            return Ok(Self);
        }
        let mut keys: Vec<&str> = leftover.keys().map(String::as_str).collect();
        keys.sort_unstable();
        Err(serde::de::Error::custom(format!(
            "unknown field{} {}",
            if keys.len() == 1 { "" } else { "s" },
            keys.iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

/// Flexible config value supporting numeric, string, and boolean parameters.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConfigValue {
    Float(f64),
    Text(String),
    Bool(bool),
    FloatArray(Vec<f64>),
}

impl fmt::Display for ConfigValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Float(v) => write!(f, "{v}"),
            Self::Text(v) => write!(f, "{v}"),
            Self::Bool(v) => write!(f, "{v}"),
            Self::FloatArray(v) => write!(
                f,
                "{}",
                v.iter()
                    .map(|x| x.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }
    }
}

impl From<f64> for ConfigValue {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<String> for ConfigValue {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}

impl From<&str> for ConfigValue {
    fn from(v: &str) -> Self {
        Self::Text(v.to_string())
    }
}

impl From<bool> for ConfigValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<Vec<f64>> for ConfigValue {
    fn from(v: Vec<f64>) -> Self {
        Self::FloatArray(v)
    }
}

/// Normalise a configuration name for enum-ish matching: case-insensitive,
/// whitespace- and underscore-insensitive ("Level 1", "level_1" and "LEVEL1"
/// all match "level1").
///
/// Single source of truth for the name-matching contract used by every
/// strict string parser at the typed-config boundary (`parse_charging_level`,
/// `ModuleType::from_str`, `ArrayType::from_str`, water-heater mode parsers)
/// so their accepted-spelling rules cannot drift.
pub(crate) fn normalize_config_name(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '_')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

impl ConfigValue {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(v) => Some(v.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64_array(&self) -> Option<&[f64]> {
        match self {
            Self::FloatArray(v) => Some(v),
            _ => None,
        }
    }
}

/// Marker trait for per-equipment typed config structs.
/// All structs that implement this must derive Serialize + Deserialize
/// and use #[serde(deny_unknown_fields)].
pub trait EquipmentTypedConfig: Serialize + for<'de> Deserialize<'de> + Clone + fmt::Debug {
    /// Equipment canonical name this config belongs to.
    /// Must match the string registered in EquipmentRegistry.
    fn equipment_type_name() -> &'static str;

    /// Schema version for forward compatibility. Default 1.
    fn schema_version() -> u32 {
        1
    }
}

/// Config payload for one equipment instance.
/// Typed variant is used by built-in equipment after migration.
/// Raw variant is used by custom Python equipment and unmigrated built-ins.
///
/// Uses explicit tagging (not #[serde(untagged)]) to avoid ambiguous
/// deserialization between Raw and Typed variants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum ConfigPayload {
    #[serde(rename = "raw")]
    Raw { data: HashMap<String, ConfigValue> },
    #[serde(rename = "typed")]
    Typed {
        /// Canonical equipment type name -- must match EquipmentTypedConfig::equipment_type_name().
        type_name: String,
        /// Schema version -- must match EquipmentTypedConfig::schema_version().
        version: u32,
        /// The typed config data as a JSON object.
        data: serde_json::Value,
    },
}

impl Default for ConfigPayload {
    fn default() -> Self {
        Self::Raw {
            data: HashMap::new(),
        }
    }
}

/// Initialization parameters for one equipment instance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EquipmentConfig {
    pub name: String,
    pub ochre_class: String,
    pub payload: ConfigPayload,
    /// HPXML setpoint reconciliation records for this equipment, if any
    /// strictly inverted hours reconciled to their midpoint during parsing.
    /// `None` means no hour required reconciliation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setpoints_reconciled: Option<Vec<SetpointReconciliation>>,
    /// ZIP/power-factor sidecar for this equipment instance.
    ///
    /// Carried outside the typed payload so that
    /// `#[serde(deny_unknown_fields)]` typed config structs never see it.
    /// Populated from `EquipmentSpec::zip_params` (the
    /// `defaults/zip_parameters.toml` lookup) and from the reserved `"zip"`
    /// override object merged field-wise over that base. `None` means "no
    /// instance-specific ZIP configured"; consumers resolve the effective
    /// value through [`resolve_zip`], which falls back to the class-table
    /// defaults and finally to [`hares_physics::zip::ZipLoad::constant_power`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zip: Option<hares_physics::zip::ZipLoad>,
    /// Zone-to-role map for auto-routing equipment thermal contributions.
    /// Populated by the dwelling at construction time and injected before
    /// `init()`.  Reconstructed every run from the HPXML-derived building
    /// envelope; not persisted in checkpoints or serialized output.
    /// `None` for synthetic or test configs that do not have a building envelope.
    #[serde(skip, default)]
    pub zone_map: Option<hares_types::ZoneMap>,
    /// Random stream injected by the dwelling before `init()`. When `Some`,
    /// stochastic equipment draws from it instead of deriving a stream from
    /// `master_seed` / `building_id` / `name`.
    #[serde(skip, default)]
    pub rng_stream: Option<RngStream>,
    /// The dwelling's building id, attached by the dwelling when it builds
    /// the config for this equipment. The schedule-source key derivations
    /// key on it: the config-stable per-dwelling value every per-dwelling
    /// stream derivation (`dwelling_seed`) keys on, so two homes carrying
    /// an identically-configured unspecified-seed noisy source never
    /// derive the same keystream key. Not runtime state: the checkpoint
    /// restore rebuilds the configs, and the derivation must stay
    /// config-stable across rebuilds. `0` for configs no dwelling has
    /// built (synthetic and test configs).
    #[serde(skip, default)]
    pub bldg_id: i64,
    /// Zone thermal capacitance [kWh/K] for the equivalent battery model.
    /// Populated by the dwelling from envelope solver zone capacitances at
    /// construction time; 0.0 means EBM is disabled for this equipment.
    #[serde(skip, default)]
    pub zone_capacitance_j_per_k: f64,
    /// The electrical bus this equipment is wired to. `BusId::MAIN` (the
    /// default) is the utility service bus; a non-main id places the
    /// equipment behind that sub-bus. Carried outside the typed payload
    /// like [`Self::zip`], populated from the reserved `"electrical_bus_id"`
    /// override key (and a spec's own field) so `deny_unknown_fields`
    /// payloads never see it. Equipment read it into their electrical
    /// [`hares_types::PortDeclaration`].
    #[serde(default)]
    pub electrical_bus_id: BusId,
    /// HPXML per-axis source-sequence rank for sequential load allocation.
    /// `None` for programmatic equipment, which preserves stable caller
    /// insertion / roster order. Carried outside the typed payload like
    /// [`Self::zip`] and [`Self::electrical_bus_id`] so a
    /// `deny_unknown_fields` payload never sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hvac_sequence_rank: Option<u32>,
    /// Distinct cooling-axis HPXML source-sequence rank for a dual-axis unit
    /// (`Ideal HVAC`) whose heating rank sits in [`Self::hvac_sequence_rank`].
    /// `None` for single-axis and programmatic equipment. Carried outside the
    /// typed payload like [`Self::hvac_sequence_rank`] so a
    /// `deny_unknown_fields` payload never sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hvac_cooling_sequence_rank: Option<u32>,
    /// Whether this heating unit is a heat pump's separate HPXML backup
    /// (`<BackupSystem idref=...>`). A backup serves the primary's load only
    /// as a fallback, so the sequential-allocation planner excludes it from
    /// its zone's non-backup aggregate instead of summing its declared
    /// fraction. Carried outside the typed payload like
    /// [`Self::hvac_sequence_rank`] so a `deny_unknown_fields` payload never
    /// sees it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hvac_is_backup: bool,
    /// HPXML source-system identity carried outside the typed payload so
    /// live roster pairing reads the same identity the spec carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_system_id: Option<String>,
    /// Distribution-system identity carried outside the typed payload so
    /// live furnace and central-AC pairing reads the same identity the spec
    /// carried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution_system_idref: Option<String>,
    /// HVAC controller capability metadata for this equipment instance.
    /// Carried outside the typed payload like [`Self::zip`] so that
    /// `#[serde(deny_unknown_fields)]` typed config structs never see it.
    /// Defaults to fully unspecified connectivity and wiring on configs that
    /// carry no controller declaration.
    #[serde(default)]
    pub hvac_controller: HvacControllerMetadata,
    #[cfg(test)]
    #[serde(skip, default)]
    test_extras: HashMap<String, ConfigValue>,
}

/// Stamp the configured electrical bus onto every electrical port declaration
/// in `ports`.
///
/// Equipment call this from `init` after they build their inherent ports so
/// the configured input declaration carries the configured bus. A scoped
/// source adds any distinct output declarations after this stamp.
/// [`crate::Equipment::electrical_bus_id`] reads the first electrical
/// declaration as that input.
///
/// Fails closed when the equipment declares no electrical port but is wired
/// to a non-main bus: the assignment would otherwise be silently discarded,
/// hiding a misconfiguration on an equipment type that has no electrical
/// connection (an indirect tank, a protocol bridge). A main-bus assignment
/// on portless equipment is a no-op and accepted.
pub(crate) fn stamp_electrical_bus(
    ports: &mut [hares_types::PortDeclaration],
    config: &EquipmentConfig,
) -> crate::Result<()> {
    let bus_id = config.electrical_bus_id;
    let mut stamped = false;
    for decl in ports.iter_mut() {
        if decl.port_type == hares_types::PortType::Electrical {
            decl.electrical_bus_id = if bus_id.is_main() { None } else { Some(bus_id) };
            stamped = true;
        }
    }
    if !stamped && !bus_id.is_main() {
        return Err(HaresError::Equipment(format!(
            "equipment '{}' has no electrical port and cannot be placed on sub-bus {bus_id}: \
             remove the electrical_bus_id assignment or declare an electrical port",
            config.name,
        )));
    }
    Ok(())
}

impl EquipmentConfig {
    pub fn with_payload(name: String, ochre_class: String, payload: ConfigPayload) -> Self {
        Self {
            name,
            ochre_class,
            payload,
            setpoints_reconciled: None,
            zip: None,
            zone_map: None,
            rng_stream: None,
            bldg_id: 0,
            zone_capacitance_j_per_k: 0.0,
            electrical_bus_id: BusId::MAIN,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            source_system_id: None,
            distribution_system_idref: None,
            hvac_controller: HvacControllerMetadata::default(),
            #[cfg(test)]
            test_extras: HashMap::new(),
        }
    }

    /// The dwelling identity and owner-and-role identity a schedule
    /// source's key derivation keys on: the dwelling's building id (the
    /// config-stable per-dwelling value every per-dwelling stream
    /// derivation keys on) and `<owner name>:<source role>`. Every
    /// conversion site passes both to
    /// [`hares_types::ScheduleSourceConfig::into_runtime`], so two homes carrying an
    /// identically-configured unspecified-seed source (HPXML names
    /// equipment by generic type string) never derive the same key.
    pub fn source_identity(&self, role: &str) -> (String, String) {
        (self.bldg_id.to_string(), format!("{}:{role}", self.name))
    }

    /// Attach setpoint reconciliation records extracted from HPXML parsing.
    pub fn with_setpoints_reconciled(
        mut self,
        reconciliations: Option<Vec<SetpointReconciliation>>,
    ) -> Self {
        self.setpoints_reconciled = reconciliations;
        self
    }

    /// Attach the HVAC controller capability metadata parsed from the
    /// dwelling's `HVACControl` declaration.
    pub fn with_hvac_controller(mut self, controller: HvacControllerMetadata) -> Self {
        self.hvac_controller = controller;
        self
    }

    /// Attach the random stream stochastic equipment draws from.
    pub fn with_rng_stream(mut self, stream: RngStream) -> Self {
        self.rng_stream = Some(stream);
        self
    }
    /// Deserialize a built-in equipment payload, surfacing a clearer error when
    /// a caller accidentally passes a raw payload to a typed-only init path.
    /// Zone validation runs first so serde's narrower `Option<u16>` error cannot
    /// hide the zone key, received value, and equipment instance.
    pub fn require_typed<T: EquipmentTypedConfig>(
        &self,
        equipment_label: &str,
    ) -> crate::Result<T> {
        parse_zone_id_key(self, KEY_ZONE_ID)?;
        if let ConfigPayload::Typed { data, .. } = &self.payload
            && let Err((_, received)) = validate_typed_nested_duct_zone_id_value(data)
        {
            return Err(invalid_zone_id_error(self, KEY_DUCT_ZONE_ID, &received));
        }
        self.typed::<T>().map_err(|err| match &self.payload {
            ConfigPayload::Raw { .. } => hares_types::HaresError::Equipment(format!(
                "{equipment_label} requires typed config (was Raw). \
                 Did you use EquipmentConfig::from_typed()? Error: {err}"
            )),
            ConfigPayload::Typed { .. } => hares_types::HaresError::Equipment(format!(
                "{equipment_label} typed config validation failed: {err}"
            )),
        })
    }

    /// The `Raw` payload's value at `key`, read as `kind`. A raw-parameter
    /// load reads only the parameters on its class's list
    /// ([`crate::raw_params`]), each as the kind listed; in debug and test
    /// builds a read of any other key, or as another kind, panics, so the
    /// list cannot fall behind its readers. The dwelling checks the values
    /// against the same list when it builds the config.
    pub fn raw_value(&self, key: &str, kind: crate::raw_params::ParamKind) -> Option<&ConfigValue> {
        #[cfg(debug_assertions)]
        if let ConfigPayload::Raw { .. } = &self.payload
            && let Some(params) = crate::raw_params::raw_params_for_class(&self.ochre_class)
        {
            let listed = params.named(key).map(|param| param.kind);
            assert!(
                listed == Some(kind),
                "{} '{}' reads '{key}' as {}, which the {} parameter list does not \
                 name as that kind (listed: {listed:?})",
                self.ochre_class,
                self.name,
                kind.describe(),
                params.kind
            );
        }
        #[cfg(not(debug_assertions))]
        let _ = kind;
        #[cfg(test)]
        RAW_READS.with_borrow_mut(|reads| {
            reads.insert(key.to_owned());
        });
        self.raw_data().and_then(|data| data.get(key))
    }

    /// Extract a numeric value from the `Raw` payload.
    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.raw_value(key, crate::raw_params::ParamKind::Number)
            .and_then(ConfigValue::as_f64)
    }

    /// Extract a string value from the `Raw` payload.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.raw_value(key, crate::raw_params::ParamKind::Text)
            .and_then(ConfigValue::as_str)
    }

    /// Extract a boolean value from the `Raw` payload.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.raw_value(key, crate::raw_params::ParamKind::Bool)
            .and_then(ConfigValue::as_bool)
    }

    /// Extract a float array value from the `Raw` payload.
    pub fn get_f64_array(&self, key: &str) -> Option<&[f64]> {
        self.raw_value(key, crate::raw_params::ParamKind::NumberList)
            .and_then(ConfigValue::as_f64_array)
    }

    /// The zone id the config names, fail-closed across both payload kinds.
    /// Absent or `Value::Null` is `Ok(None)`; a present malformed value is an
    /// error naming the key, value, and equipment (see [`parse_zone_id_key`]).
    ///
    /// # Errors
    ///
    /// `zone_id` is present but not a finite integral number in
    /// `1..=u16::MAX`.
    pub fn zone_id(&self) -> crate::Result<Option<ZoneId>> {
        parse_zone_id_key(self, KEY_ZONE_ID)
    }

    /// Test-only mutable extras for fixture tweaks.
    #[cfg(test)]
    pub fn test_extras_mut(&mut self) -> &mut HashMap<String, ConfigValue> {
        match &mut self.payload {
            ConfigPayload::Raw { data } => data,
            ConfigPayload::Typed { .. } => &mut self.test_extras,
        }
    }

    /// Get the raw config data, or None if typed. Readers go through
    /// [`Self::raw_value`], which checks a listed class's reads.
    pub(crate) fn raw_data(&self) -> Option<&HashMap<String, ConfigValue>> {
        #[cfg(test)]
        if let ConfigPayload::Typed { .. } = &self.payload
            && !self.test_extras.is_empty()
        {
            return Some(&self.test_extras);
        }
        match &self.payload {
            ConfigPayload::Raw { data } => Some(data),
            ConfigPayload::Typed { .. } => None,
        }
    }

    /// Whether the payload is already in typed (JSON object) form.
    pub fn is_typed(&self) -> bool {
        matches!(self.payload, ConfigPayload::Typed { .. })
    }

    /// Deserialize the payload as a typed config struct T.
    /// Returns Err if the payload does not match T's schema.
    pub fn typed<T: EquipmentTypedConfig>(&self) -> crate::Result<T> {
        match &self.payload {
            ConfigPayload::Typed {
                type_name,
                version,
                data,
            } => {
                let expected_type = T::equipment_type_name();
                if type_name != expected_type {
                    return Err(hares_types::HaresError::Equipment(format!(
                        "config type mismatch: expected {expected_type}, got {type_name}"
                    )));
                }
                let expected_version = T::schema_version();
                if *version != expected_version {
                    return Err(hares_types::HaresError::Equipment(format!(
                        "config schema version mismatch: expected {expected_version}, got {version}"
                    )));
                }
                let mut data = data.clone();
                normalize_typed_zone_id(&mut data);
                serde_json::from_value(data).map_err(|e| {
                    hares_types::HaresError::Equipment(format!(
                        "typed config deserialization failed: {e}"
                    ))
                })
            }
            ConfigPayload::Raw { .. } => Err(hares_types::HaresError::Equipment(format!(
                "equipment {} was not initialized with typed config",
                self.name
            ))),
        }
    }

    /// Construct from a typed config struct.
    pub fn from_typed<T: EquipmentTypedConfig>(
        name: String,
        ochre_class: String,
        config: T,
    ) -> crate::Result<Self> {
        // Loud on non-finite floats, before the serialization that would
        // silently null them: serde_json maps non-finite floats to `null`
        // (JSON cannot represent them), so a `Some(NaN)` in an
        // `Option<f64>` field would silently become `None` and the
        // field's documented default would apply with no error anywhere —
        // measured end to end at the Python boundary (I-07): a NaN
        // `battery_temp_c` silently attached a differently-configured
        // vehicle. One choke point, every typed config, every field, every
        // entry path. A nested serialization failure falls through to
        // serde_json's own error below (the same `Serialize` impl fails
        // there with the canonical message).
        if let Err(finite_walk::WalkError::NonFinite { path }) =
            config.serialize(finite_walk::Walker::root())
        {
            return Err(hares_types::HaresError::Equipment(format!(
                "typed config for {} rejected a non-finite float at '{path}': \
                 serde_json would silently null it (JSON cannot represent \
                 non-finite floats) and the field's default would apply — \
                 pass a finite value or omit the field",
                T::equipment_type_name()
            )));
        }
        let data = serde_json::to_value(config).map_err(|e| {
            hares_types::HaresError::Equipment(format!(
                "typed config serialization failed for {}: {e}",
                T::equipment_type_name()
            ))
        })?;
        Ok(Self {
            name,
            ochre_class,
            payload: ConfigPayload::Typed {
                type_name: T::equipment_type_name().to_string(),
                version: T::schema_version(),
                data,
            },
            setpoints_reconciled: None,
            zip: None,
            zone_map: None,
            rng_stream: None,
            bldg_id: 0,
            zone_capacitance_j_per_k: 0.0,
            electrical_bus_id: BusId::MAIN,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            source_system_id: None,
            distribution_system_idref: None,
            hvac_controller: HvacControllerMetadata::default(),
            #[cfg(test)]
            test_extras: HashMap::new(),
        })
    }

    /// Constructor for Python adapter layer custom equipment.
    /// Built-in equipment uses from_typed() instead.
    pub fn raw(name: String, ochre_class: String, data: HashMap<String, ConfigValue>) -> Self {
        Self {
            name,
            ochre_class,
            payload: ConfigPayload::Raw { data },
            setpoints_reconciled: None,
            zip: None,
            zone_map: None,
            rng_stream: None,
            bldg_id: 0,
            zone_capacitance_j_per_k: 0.0,
            electrical_bus_id: BusId::MAIN,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            source_system_id: None,
            distribution_system_idref: None,
            hvac_controller: HvacControllerMetadata::default(),
            #[cfg(test)]
            test_extras: HashMap::new(),
        }
    }
}

/// Validate a typed payload's data against the concrete config struct its
/// `type_name` names.
///
/// This is the type-directed check the spec→config conversion paths run
/// before a (possibly override-merged) payload reaches equipment
/// construction or init: an unknown field is a deserialization error naming
/// it (the flattened heat-pump configs reject theirs through the trailing
/// [`RejectUnknownKeys`] catcher, every other config through
/// `deny_unknown_fields`), and a value the struct's schema cannot read
/// errors naming the field path and the type problem, at the merge that
/// applied the override rather than later at `init`.
///
/// The error's field path is present only when serde's path tracking can
/// see the failing field: the flattened heat-pump configs' members are
/// invisible to it (flattening hands each member the whole remaining map),
/// so their failures report the bare deserialization message and a caller
/// with merge context names the field itself. See
/// [`validate_typed_payload_detailed`].
///
/// Every production `EquipmentTypedConfig` implementor has an arm here; a
/// `type_name` with no arm is itself an error, so a newly registered config
/// struct missing from this match fails loudly the first time its payload
/// crosses an override merge.
pub fn validate_typed_payload(type_name: &str, data: &serde_json::Value) -> Result<(), String> {
    validate_typed_payload_detailed(type_name, data).map_err(|err| err.to_string())
}

/// Whether the typed config registered as `type_name` has a field `key`:
/// the payload `data` carries it, or the schema takes `data` with `key` set
/// to `value` without naming `key` an unknown field. Every typed config
/// rejects unknown fields, so a field the schema takes is one it reads.
///
/// # Errors
///
/// No typed config is registered as `type_name`.
pub fn typed_payload_reads(
    type_name: &str,
    data: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) -> Result<bool, TypedPayloadError> {
    let check = typed_schema(type_name)?;
    if data.contains_key(key) {
        return Ok(true);
    }
    let mut probe = data.clone();
    probe.insert(key.to_string(), value.clone());
    Ok(match check(&serde_json::Value::Object(probe)) {
        Ok(()) => true,
        Err(err) => !err.message.starts_with(&format!("unknown field `{key}`")),
    })
}

/// A typed payload's schema failure: the failing field path when available,
/// and the validation problem itself.
///
/// The flattened heat-pump configs' members are invisible to serde's path
/// tracking (flattening hands each member the whole remaining map), so
/// their failures carry no path and `message` is the bare deserialization
/// error; a caller with merge context (the bag key just landed) names the
/// field itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedPayloadError {
    pub path: Option<String>,
    pub message: String,
}

impl std::fmt::Display for TypedPayloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.path {
            Some(path) => write!(f, "'{}': {}", path.trim_start_matches('.'), self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

/// [`validate_typed_payload`] with the failure kept structured: the field
/// path apart from the validation message, so a caller with merge context
/// can name the field itself when the path is absent (the
/// flattened heat-pump configs, whose members serde's path tracking cannot
/// see through).
pub fn validate_typed_payload_detailed(
    type_name: &str,
    data: &serde_json::Value,
) -> Result<(), TypedPayloadError> {
    // Validate the zone before serde's Option<u16> field can replace the
    // received value with a type-only diagnostic.
    if let Err(received) = parse_typed_zone_id_key(data, KEY_ZONE_ID) {
        return Err(TypedPayloadError {
            path: Some(KEY_ZONE_ID.to_string()),
            message: invalid_zone_id_message(KEY_ZONE_ID, &received, None),
        });
    }
    if let Err((container, received)) = validate_typed_nested_duct_zone_id_value(data) {
        return Err(TypedPayloadError {
            path: Some(format!("{container}.{KEY_DUCT_ZONE_ID}")),
            message: invalid_zone_id_message(KEY_DUCT_ZONE_ID, &received, None),
        });
    }
    let mut normalized = data.clone();
    normalize_typed_zone_id(&mut normalized);
    typed_schema(type_name)?(&normalized)
}

/// A typed payload's schema check.
type SchemaCheck = fn(&serde_json::Value) -> Result<(), TypedPayloadError>;

/// The schema check of the typed config registered as `type_name`.
///
/// # Errors
///
/// No typed config is registered as `type_name`.
fn typed_schema(type_name: &str) -> Result<SchemaCheck, TypedPayloadError> {
    use crate::hvac::cooling_config::{
        CentralAirConditionerConfig, DehumidifierConfig, RoomAcConfig,
    };
    use crate::hvac::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};
    use crate::hvac::heating_config::{
        ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig, GasBoilerConfig,
        GasFurnaceConfig, IdealHvacConfig,
    };
    use crate::water_heater::wh_config::{
        ElectricResistanceWaterHeaterConfig, GasWaterHeaterConfig, HeatPumpWaterHeaterConfig,
        IndirectTankConfig, TanklessWaterHeaterConfig,
    };

    /// Deserialize the payload through the path-carrying error wrapper so a
    /// malformed value's field path reaches the caller. The JSON value
    /// itself is the deserializer.
    fn check<T: serde::de::DeserializeOwned>(
        data: &serde_json::Value,
    ) -> Result<(), TypedPayloadError> {
        serde_path_to_error::deserialize::<serde_json::Value, T>(data.clone())
            .map(|_: T| ())
            .map_err(|err| {
                // A flattened member's failure reports the bare root path
                // (empty, or the lone dot the root renders as): no field
                // for the caller to be told.
                let trimmed = err.path().to_string();
                let trimmed = trimmed.trim_start_matches('.');
                let message = err.inner().to_string();
                if trimmed.is_empty() {
                    TypedPayloadError {
                        path: None,
                        message,
                    }
                } else {
                    TypedPayloadError {
                        path: Some(trimmed.to_string()),
                        message,
                    }
                }
            })
    }

    match type_name {
        "Gas Furnace" => Ok(check::<GasFurnaceConfig>),
        "Electric Furnace" => Ok(check::<ElectricFurnaceConfig>),
        "Gas Boiler" => Ok(check::<GasBoilerConfig>),
        "Electric Boiler" => Ok(check::<ElectricBoilerConfig>),
        "Electric Baseboard" => Ok(check::<ElectricBaseboardConfig>),
        "Ideal HVAC" => Ok(check::<IdealHvacConfig>),
        "Central AC" => Ok(check::<CentralAirConditionerConfig>),
        "Multi Head Mini Split" => {
            Ok(check::<crate::hvac::multi_head::config::MultiHeadMiniSplitConfig>)
        }
        "Room AC" => Ok(check::<RoomAcConfig>),
        "Dehumidifier" => Ok(check::<DehumidifierConfig>),
        "ASHP Heater" | "MSHP Heater" | "GSHP Heater" | "WSHP Heater" => {
            Ok(check::<HeatPumpHeaterConfig>)
        }
        "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler" | "WSHP Cooler" => {
            Ok(check::<HeatPumpCoolerConfig>)
        }
        "Gas Water Heater" => Ok(check::<GasWaterHeaterConfig>),
        "Electric Resistance Water Heater" => Ok(check::<ElectricResistanceWaterHeaterConfig>),
        "Tankless Water Heater" | "Gas Tankless Water Heater" => {
            Ok(check::<TanklessWaterHeaterConfig>)
        }
        "Indirect Tank" => Ok(check::<IndirectTankConfig>),
        "Heat Pump Water Heater" | "HPWH" => Ok(check::<HeatPumpWaterHeaterConfig>),
        "Battery" => Ok(check::<crate::BatteryConfig>),
        "PV" => Ok(check::<crate::PvConfig>),
        "EV" | "Electric Vehicle" | "Scheduled EV" => Ok(check::<crate::EvConfig>),
        "Generator" | "Gas Generator" | "Gas Fuel Cell" => Ok(check::<crate::GeneratorConfig>),
        "Ventilation" | "HRV" | "ERV" | "Ventilation Fan" => Ok(check::<crate::VentilationConfig>),
        "Protocol Bridge" | "ProtocolBridge" => {
            Ok(check::<crate::protocol_bridge::ProtocolBridgeConfig>)
        }
        unknown => Err(TypedPayloadError {
            path: None,
            message: format!(
                "no typed config struct is registered under the type name '{unknown}', \
                 so its payload cannot be validated against a schema"
            ),
        }),
    }
}

/// Parse a spec bag's raw-text enum value into the canonical JSON form the
/// typed payload field's serde deserializer accepts.
///
/// The spec bags write the human/HPXML fuel vocabulary ("natural gas",
/// "Gas", "electricity"): the same text the raw-channel resolvers parse and
/// the Python builders accept. The typed payloads carry the canonical serde
/// spellings ("Gas", "Electric"). This is the builders' parse expressed
/// against the shared fuel parser, kept beside [`validate_typed_payload`]
/// because the deserializer is the parser: the canonical target is exactly
/// what it accepts. The landing site's revalidation against the payload's
/// own schema gates every use, so a normalization is only ever kept when
/// the field's type accepts its result.
pub fn normalize_enum_text(raw: &str) -> Option<serde_json::Value> {
    let fuel = crate::hvac::helpers::parse_fuel_type(Some(raw))?;
    serde_json::to_value(fuel).ok()
}

/// Resolve the effective ZIP load model for one equipment instance.
///
/// Precedence, highest first:
/// 1. The [`EquipmentConfig::zip`] sidecar (from `EquipmentSpec::zip_params`
///    plus any `"zip"` override object merged upstream). This is the single
///    canonical channel for instance-specific ZIP for raw and typed
///    equipment alike.
/// 2. Class-table defaults via
///    [`hares_physics::zip::zip_defaults_for_class`] on
///    [`EquipmentConfig::ochre_class`].
/// 3. [`hares_physics::zip::ZipLoad::constant_power`] (no reactive power,
///    real power untouched).
///
/// The returned [`hares_physics::zip::ResolvedZip`] is governing -- the equipment (a scheduled or
/// event load) scales its real power through the real-power polynomial at
/// the bus voltage each step.
#[must_use]
pub fn resolve_zip(config: &EquipmentConfig) -> hares_physics::zip::ResolvedZip {
    resolve_governing_with_recorded_shape(config)
}

/// The coefficient-resolution chain shared by [`resolve_zip`] and
/// [`resolve_reactive_zip`]: sidecar → class-table defaults → constant
/// power.
fn resolve_zip_load(config: &EquipmentConfig) -> hares_physics::zip::ZipLoad {
    config
        .zip
        .or_else(|| hares_physics::zip::zip_defaults_for_class(&config.ochre_class))
        .unwrap_or_else(hares_physics::zip::ZipLoad::constant_power)
}

/// Resolve the governing ZIP model for typed equipment.
///
/// The effective ZIP is resolved through the same chain as
/// [`resolve_zip`] (instance sidecar → class-table defaults → constant
/// power). The real-power side is NOT pinned: the row's declared
/// real-power coefficients govern the equipment's voltage response: the
/// physics-computed draw is scaled by the row's deep-sag form at the bus
/// voltage each step (the resistive elements by their impedance share,
/// P = V²/R, per the row's declared shares; the motor and compressor
/// families by their recorded static-row response), and the returned
/// [`ResolvedZip`] declares this with `real_power_zip_applies = true`.
/// Only the DER controllers resolve reactive-only.
///
/// The reactive side is unchanged: `Q = P · tan(acos(pf)) ·
/// (zq·V² + iq·V + pq)` on the already-computed, voltage-scaled power,
/// per component (`hvac::reactive`).
///
/// Errors when a coefficient-sum invariant is violated (e.g. a bad `"zip"`
/// config override), so misconfiguration fails at init instead of silently
/// skewing power. This is the canonical typed-equipment helper for all
/// typed equipment (HVAC, water heaters, fans, pumps).
pub(crate) fn resolve_reactive_zip(
    config: &EquipmentConfig,
) -> crate::Result<hares_physics::zip::ResolvedZip> {
    let resolved = resolve_governing_with_recorded_shape(config);
    validate_zip_sums(&resolved.zip, &config.name)?;
    Ok(resolved)
}

/// The shared resolution tail: the class row plus the recorded deep-sag
/// shape policy for the class.
fn resolve_governing_with_recorded_shape(
    config: &EquipmentConfig,
) -> hares_physics::zip::ResolvedZip {
    let mut resolved = hares_physics::zip::ResolvedZip::governing(resolve_zip_load(config));
    resolved.real_shape_as_fitted =
        hares_physics::zip::deep_sag_row_evaluates_as_fitted(&config.ochre_class);
    resolved
}

/// Validate the coefficient invariants of a resolved [`ZipLoad`].
///
/// Delegates to [`hares_physics::zip::validate_zip_load`] (the single home
/// of the finiteness, reference-voltage, magnitude and coefficient-sum
/// invariants) and prefixes the equipment name so a bad `"zip"` override
/// fails fast at equipment init with a config error naming its owner.
pub(crate) fn validate_zip_sums(
    zip: &hares_physics::zip::ZipLoad,
    equipment_name: &str,
) -> crate::Result<()> {
    hares_physics::zip::validate_zip_load(zip)
        .map_err(|err| hares_types::HaresError::Equipment(format!("{equipment_name}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct TestConfig {
        value: f64,
        name: String,
    }

    impl EquipmentTypedConfig for TestConfig {
        fn equipment_type_name() -> &'static str {
            "TestEquipment"
        }
    }

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct OtherConfig {
        count: u32,
    }

    impl EquipmentTypedConfig for OtherConfig {
        fn equipment_type_name() -> &'static str {
            "OtherEquipment"
        }
    }

    /// A typed config with optional float fields — the shape the
    /// non-finite guard protects: a `Some(NaN)` would be silently nulled
    /// by serde_json's serialization (JSON cannot represent non-finite
    /// floats) and the field's default would apply with no error anywhere.
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct TestOptionConfig {
        value: Option<f64>,
        inner: Option<InnerOptionConfig>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct InnerOptionConfig {
        list: Vec<f64>,
    }

    impl EquipmentTypedConfig for TestOptionConfig {
        fn equipment_type_name() -> &'static str {
            "TestOptionEquipment"
        }
    }

    // ── equipment_id tri-state reader ─────────────────────────────────

    fn raw_id_cfg(id: Option<f64>) -> EquipmentConfig {
        let mut data = HashMap::new();
        if let Some(id) = id {
            data.insert("equipment_id".to_string(), ConfigValue::Float(id));
        }
        EquipmentConfig::raw("test".to_string(), "Test".to_string(), data)
    }

    fn typed_id_cfg(id: Option<u32>) -> EquipmentConfig {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct IdConfig {
            equipment_id: Option<u32>,
        }
        impl EquipmentTypedConfig for IdConfig {
            fn equipment_type_name() -> &'static str {
                "IdConfig"
            }
        }
        EquipmentConfig::from_typed(
            "test".to_string(),
            "Test".to_string(),
            IdConfig { equipment_id: id },
        )
        .unwrap()
    }

    #[test]
    fn equipment_id_from_config_absent_is_none_on_both_payload_kinds() {
        for cfg in [raw_id_cfg(None), typed_id_cfg(None)] {
            assert_eq!(
                super::equipment_id_from_config(&cfg).unwrap(),
                None,
                "absent equipment_id must read as Ok(None) — distinguishable from an \
                 explicit 0 so preserve-when-absent init sites keep the descriptor's id"
            );
        }
    }

    #[test]
    fn equipment_id_from_config_present_reads_id_on_both_payload_kinds() {
        // Explicit 0 is *present* (the unassigned sentinel), not absent.
        for (cfg, expected) in [
            (raw_id_cfg(Some(0.0)), Some(0)),
            (raw_id_cfg(Some(7.0)), Some(7)),
            (typed_id_cfg(Some(0)), Some(0)),
            (typed_id_cfg(Some(7)), Some(7)),
        ] {
            assert_eq!(
                super::equipment_id_from_config(&cfg).unwrap(),
                expected,
                "present valid equipment_id must read through from either payload kind"
            );
        }
    }

    #[test]
    fn equipment_id_from_config_malformed_is_typed_error_on_both_payload_kinds() {
        for (label, cfg) in [
            ("raw fractional", raw_id_cfg(Some(3.5))),
            ("raw negative", raw_id_cfg(Some(-1.0))),
            ("raw beyond u32", raw_id_cfg(Some((u32::MAX as f64) + 1.0))),
            ("raw NaN", raw_id_cfg(Some(f64::NAN))),
        ] {
            let err = super::equipment_id_from_config(&cfg);
            assert!(
                err.is_err(),
                "{label}: malformed equipment_id must be a typed error, got {:?}",
                err.unwrap()
            );
        }
        // Typed payloads carry `Option<u32>` fields, so serde rejects
        // malformed values at deserialization; the JSON-level reader sees
        // only well-formed numbers — the raw-payload arm above is the
        // reachable malformed channel, and the reader holds the same line
        // for both so the contract cannot drift.
        let mut typed = typed_id_cfg(Some(7));
        if let ConfigPayload::Typed { data, .. } = &mut typed.payload {
            data["equipment_id"] = serde_json::json!(3.5);
        }
        assert!(
            super::equipment_id_from_config(&typed).is_err(),
            "typed fractional equipment_id (injected at the JSON layer) must be a typed error"
        );
    }

    #[test]
    fn constructor_equipment_id_maps_absent_and_malformed_to_the_sentinel() {
        assert_eq!(super::constructor_equipment_id(&raw_id_cfg(None)), 0);
        assert_eq!(super::constructor_equipment_id(&raw_id_cfg(Some(7.0))), 7);
        // Malformed maps to the sentinel: constructors are infallible, and
        // the sentinel is rejected by dwelling assembly (or auto-assigned
        // by add_equipment) — never silently a live id.
        assert_eq!(super::constructor_equipment_id(&raw_id_cfg(Some(3.5))), 0);
    }

    // ── zone_id fail-closed reader ────────────────────────────────────

    fn raw_zone_cfg(zone: Option<ConfigValue>) -> EquipmentConfig {
        let mut data = HashMap::new();
        if let Some(zone) = zone {
            data.insert("zone_id".to_string(), zone);
        }
        EquipmentConfig::raw("Furnace".to_string(), "Test".to_string(), data)
    }

    fn typed_zone_cfg(data: serde_json::Value) -> EquipmentConfig {
        EquipmentConfig::with_payload(
            "Furnace".to_string(),
            "Test".to_string(),
            ConfigPayload::Typed {
                type_name: "TestEquipment".to_string(),
                version: 1,
                data,
            },
        )
    }

    #[test]
    fn parse_zone_id_key_reads_absent_and_null_as_none_on_both_payload_kinds() {
        for (label, cfg) in [
            ("raw absent", raw_zone_cfg(None)),
            ("typed absent", typed_zone_cfg(serde_json::json!({}))),
            (
                "typed null",
                typed_zone_cfg(serde_json::json!({ "zone_id": null })),
            ),
        ] {
            assert_eq!(
                super::parse_zone_id_key(&cfg, "zone_id").unwrap(),
                None,
                "{label}: absent or null zone_id must read as Ok(None) so the caller's \
                 fallback applies"
            );
        }
    }

    #[test]
    fn parse_zone_id_key_accepts_finite_integral_zones_in_range_on_both_payload_kinds() {
        for (label, cfg, expected) in [
            (
                "raw zone 1",
                raw_zone_cfg(Some(ConfigValue::Float(1.0))),
                ZoneId(1),
            ),
            (
                "raw zone max",
                raw_zone_cfg(Some(ConfigValue::Float(u16::MAX as f64))),
                ZoneId(u16::MAX),
            ),
            (
                "typed zone 1",
                typed_zone_cfg(serde_json::json!({ "zone_id": 1 })),
                ZoneId(1),
            ),
            (
                "typed zone max",
                typed_zone_cfg(serde_json::json!({ "zone_id": u16::MAX })),
                ZoneId(u16::MAX),
            ),
        ] {
            assert_eq!(
                super::parse_zone_id_key(&cfg, "zone_id").unwrap(),
                Some(expected),
                "{label}: a finite integral zone in 1..=u16::MAX must resolve"
            );
        }
    }

    #[test]
    fn parse_zone_id_key_rejects_malformed_values_on_both_payload_kinds() {
        let raw_cases: &[(&str, ConfigValue, &str)] = &[
            ("zero", ConfigValue::Float(0.0), "0"),
            ("negative", ConfigValue::Float(-1.0), "-1"),
            ("fractional", ConfigValue::Float(1.5), "1.5"),
            ("beyond u16", ConfigValue::Float(70_000.0), "70000"),
            ("NaN", ConfigValue::Float(f64::NAN), "NaN"),
            ("infinite", ConfigValue::Float(f64::INFINITY), "inf"),
            (
                "text",
                ConfigValue::Text("bad".to_string()),
                "Text(\"bad\")",
            ),
            ("bool", ConfigValue::Bool(true), "Bool(true)"),
            (
                "array",
                ConfigValue::FloatArray(vec![1.0]),
                "FloatArray([1.0])",
            ),
        ];
        let typed_cases: &[(&str, serde_json::Value)] = &[
            ("zero", serde_json::json!(0)),
            ("negative", serde_json::json!(-1)),
            ("fractional", serde_json::json!(1.5)),
            ("beyond u16", serde_json::json!(70_000)),
            ("string", serde_json::json!("bad")),
            ("bool", serde_json::json!(true)),
            ("array", serde_json::json!([1])),
            ("object", serde_json::json!({ "zone": 1 })),
        ];

        for (label, value, received) in raw_cases {
            let cfg = raw_zone_cfg(Some(value.clone()));
            let err = super::parse_zone_id_key(&cfg, "zone_id")
                .expect_err(&format!("raw {label} must fail closed"));
            let message = err.to_string();
            assert!(
                message.contains("zone_id")
                    && message.contains("Furnace")
                    && message.contains(&format!("'{received}'")),
                "raw {label}: the error must name the key, value, and equipment, got: {message}"
            );
        }
        for (label, value) in typed_cases {
            let cfg = typed_zone_cfg(serde_json::json!({ "zone_id": value }));
            let err = super::parse_zone_id_key(&cfg, "zone_id")
                .expect_err(&format!("typed {label} must fail closed"));
            let message = err.to_string();
            assert!(
                message.contains("zone_id")
                    && message.contains("Furnace")
                    && message.contains(&format!("'{value}'")),
                "typed {label}: the error must name the key, value, and equipment, got: {message}"
            );
        }
    }

    #[test]
    fn constructor_zone_id_maps_absent_and_malformed_to_none() {
        assert_eq!(super::constructor_zone_id(&raw_zone_cfg(None)), None);
        assert_eq!(
            super::constructor_zone_id(&raw_zone_cfg(Some(ConfigValue::Float(3.0)))),
            Some(ZoneId(3))
        );
        // Malformed maps to None: constructors are infallible, and the
        // subsequent init re-reads the key strictly and fails the build.
        assert_eq!(
            super::constructor_zone_id(&raw_zone_cfg(Some(ConfigValue::Float(0.0)))),
            None
        );
        assert_eq!(
            super::constructor_zone_id(&raw_zone_cfg(Some(ConfigValue::Text("bad".to_string())))),
            None
        );
    }

    #[test]
    fn equipment_config_zone_id_propagates_the_parser_error() {
        let valid = raw_zone_cfg(Some(ConfigValue::Float(2.0)));
        assert_eq!(valid.zone_id().unwrap(), Some(ZoneId(2)));
        let malformed = raw_zone_cfg(Some(ConfigValue::Float(0.0)));
        assert!(
            malformed.zone_id().is_err(),
            "the public zone_id method must propagate a malformed value's error"
        );
    }

    #[test]
    fn from_typed_round_trips_correctly() {
        let config = TestConfig {
            value: 42.5,
            name: "test".to_string(),
        };
        let ec = EquipmentConfig::from_typed(
            "test_name".to_string(),
            "TestClass".to_string(),
            config.clone(),
        )
        .unwrap();
        assert!(ec.is_typed());
        let recovered: TestConfig = ec.typed().unwrap();
        assert_eq!(recovered, config);
    }

    #[test]
    fn typed_on_raw_payload_returns_err() {
        let ec = EquipmentConfig::raw("test".to_string(), "Test".to_string(), HashMap::new());
        let result: Result<TestConfig, _> = ec.typed();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not initialized with typed config")
        );
    }

    #[test]
    fn normalize_config_name_is_case_space_and_underscore_insensitive() {
        // The documented contract every strict string parser at the
        // typed-config boundary relies on; pinning it here covers all call
        // sites (charging level, PV module/array type, water-heater modes,
        // shading model) without repeating one test per site.
        for spelling in ["Level 1", "level_1", "LEVEL1", " level  1 ", "l_e_v_e_l_1"] {
            assert_eq!(
                normalize_config_name(spelling),
                "level1",
                "spelling '{spelling}'"
            );
        }
        // Distinct names must stay distinct: normalisation must not
        // collapse different words into the same key.
        assert_ne!(normalize_config_name("level 12"), "level1");
    }

    /// The internally tagged config payload rejects an unexpected key on each
    /// struct variant while the valid forms round-trip.
    #[test]
    fn config_payload_rejects_unknown_fields_across_variants() {
        let valid = [
            serde_json::json!({"kind": "raw", "data": {}}),
            serde_json::json!({"kind": "typed", "type_name": "X", "version": 1, "data": {}}),
        ];
        for payload in &valid {
            let parsed: ConfigPayload =
                serde_json::from_value(payload.clone()).expect("valid payload parses");
            let round = serde_json::to_value(&parsed).expect("serializes");
            let recovered: ConfigPayload =
                serde_json::from_value(round).expect("the parsed payload round-trips");
            assert_eq!(recovered, parsed);
        }

        let unknown = [
            serde_json::json!({"kind": "raw", "data": {}, "typo": 1}),
            serde_json::json!({
                "kind": "typed",
                "type_name": "X",
                "version": 1,
                "data": {},
                "typo": 1
            }),
        ];
        for payload in &unknown {
            let err = serde_json::from_value::<ConfigPayload>(payload.clone())
                .expect_err("an unknown field must be rejected");
            assert!(err.to_string().contains("typo"), "got: {err}");
        }
    }

    #[test]
    fn typed_with_unknown_field_returns_err() {
        let json = serde_json::json!({
            "value": 10.0,
            "name": "test",
            "unknown_field": "should_fail"
        });
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "Test".to_string(),
            ConfigPayload::Typed {
                type_name: "TestEquipment".to_string(),
                version: 1,
                data: json,
            },
        );
        let result: Result<TestConfig, _> = ec.typed();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn typed_with_wrong_type_name_returns_err() {
        let config = TestConfig {
            value: 42.5,
            name: "test".to_string(),
        };
        let ec =
            EquipmentConfig::from_typed("test_name".to_string(), "TestClass".to_string(), config)
                .unwrap();
        let result: Result<OtherConfig, _> = ec.typed();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("config type mismatch"));
    }

    #[test]
    fn typed_with_wrong_version_returns_err() {
        let config = TestConfig {
            value: 42.5,
            name: "test".to_string(),
        };
        let ec = EquipmentConfig::with_payload(
            "test".to_string(),
            "TestClass".to_string(),
            ConfigPayload::Typed {
                type_name: "TestEquipment".to_string(),
                version: 99,
                data: serde_json::to_value(&config).unwrap(),
            },
        );
        let result: Result<TestConfig, _> = ec.typed();
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("schema version mismatch"));
    }

    #[test]
    fn raw_accessors_work_on_raw_payload() {
        let mut data = HashMap::new();
        data.insert("num".to_string(), ConfigValue::Float(3.125));
        data.insert("text".to_string(), ConfigValue::Text("hello".to_string()));
        data.insert("flag".to_string(), ConfigValue::Bool(true));
        data.insert(
            "arr".to_string(),
            ConfigValue::FloatArray(vec![1.0, 2.0, 3.0]),
        );

        let ec = EquipmentConfig::raw("test".to_string(), "Test".to_string(), data);

        assert_eq!(ec.get_f64("num"), Some(3.125));
        assert_eq!(ec.get_str("text"), Some("hello"));
        assert_eq!(ec.get_bool("flag"), Some(true));
        assert_eq!(ec.get_f64_array("arr"), Some(&[1.0, 2.0, 3.0][..]));
        assert_eq!(ec.get_f64("missing"), None);
        assert!(!ec.is_typed());
    }

    /// The schema probe tells a field the typed config has from one it does
    /// not, through the flattened heat-pump config too, and an unregistered
    /// type name is an error rather than a config that reads everything.
    #[test]
    fn typed_payload_reads_probes_the_schema() {
        let furnace = serde_json::Map::new();
        let value = serde_json::json!(0.9);
        assert_eq!(
            typed_payload_reads("Gas Furnace", &furnace, "afue", &value),
            Ok(true)
        );
        assert_eq!(
            typed_payload_reads("Gas Furnace", &furnace, "afuee", &value),
            Ok(false)
        );
        assert_eq!(
            typed_payload_reads("ASHP Heater", &furnace, "backup_fuell", &value),
            Ok(false)
        );
        let err = typed_payload_reads("No Such Config", &furnace, "afue", &value)
            .expect_err("an unregistered type name");
        assert!(err.message.contains("No Such Config"), "{err}");
    }

    #[test]
    fn raw_accessors_return_none_on_typed_payload() {
        let config = TestConfig {
            value: 42.5,
            name: "test".to_string(),
        };
        let ec =
            EquipmentConfig::from_typed("test".to_string(), "Test".to_string(), config).unwrap();

        assert!(ec.is_typed());
        assert_eq!(ec.get_f64("any"), None);
        assert_eq!(ec.get_str("any"), None);
        assert_eq!(ec.get_bool("any"), None);
        assert_eq!(ec.get_f64_array("any"), None);
    }

    /// Type with a custom Serialize impl that always returns an error,
    /// used to verify that `from_typed()` returns `Err` rather than panicking.
    #[derive(Clone, Debug, Deserialize, PartialEq)]
    struct FailSerialize;

    impl Serialize for FailSerialize {
        fn serialize<S: serde::Serializer>(
            &self,
            _serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom(
                "intentional serialization failure",
            ))
        }
    }

    impl EquipmentTypedConfig for FailSerialize {
        fn equipment_type_name() -> &'static str {
            "FailEquipment"
        }
    }

    #[test]
    fn from_typed_valid_config_returns_ok() {
        let config = TestConfig {
            value: 1.0,
            name: "valid".to_string(),
        };
        let result =
            EquipmentConfig::from_typed("test_valid".to_string(), "TestClass".to_string(), config);
        assert!(result.is_ok());
    }

    #[test]
    fn from_typed_serialization_failure_returns_err() {
        let config = FailSerialize;
        let result =
            EquipmentConfig::from_typed("test_fail".to_string(), "FailClass".to_string(), config);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("typed config serialization failed"));
        assert!(err.contains("FailEquipment"));
    }

    /// A non-finite float in a typed config must fail `from_typed` loudly
    /// with its field path — serde_json would silently null it (JSON
    /// cannot represent non-finite floats) and the field's documented
    /// default would apply with no error anywhere. Measured end to end at
    /// the Python boundary (I-07): `EV("…", battery_temp_c=float("nan"))`
    /// silently attached a differently-configured vehicle.
    #[test]
    fn from_typed_rejects_non_finite_floats_loudly_with_the_field_path() {
        let config = TestOptionConfig {
            value: Some(f64::NAN),
            inner: None,
        };
        let err = EquipmentConfig::from_typed(
            "test_nan".to_string(),
            "TestOptionClass".to_string(),
            config,
        )
        .expect_err("a NaN field value must fail from_typed loudly");
        let msg = err.to_string();
        assert!(
            msg.contains("non-finite float") && msg.contains("'value'"),
            "the rejection must name the non-finite value and its field path, got: {msg}"
        );
    }

    #[test]
    fn from_typed_rejects_non_finite_floats_nested_in_containers() {
        let config = TestOptionConfig {
            value: None,
            inner: Some(InnerOptionConfig {
                list: vec![1.0, f64::INFINITY],
            }),
        };
        let err = EquipmentConfig::from_typed(
            "test_inf".to_string(),
            "TestOptionClass".to_string(),
            config,
        )
        .expect_err("an infinite float nested in a container must fail from_typed loudly");
        let msg = err.to_string();
        assert!(
            msg.contains("'inner.list[1]'"),
            "the rejection must carry the full container path, got: {msg}"
        );
    }

    #[test]
    fn from_typed_accepts_finite_and_absent_optional_floats() {
        let finite = EquipmentConfig::from_typed(
            "test_finite".to_string(),
            "TestOptionClass".to_string(),
            TestOptionConfig {
                value: Some(1.5),
                inner: Some(InnerOptionConfig { list: vec![0.0] }),
            },
        );
        assert!(finite.is_ok(), "finite floats must pass: {finite:?}");
        let absent = EquipmentConfig::from_typed(
            "test_absent".to_string(),
            "TestOptionClass".to_string(),
            TestOptionConfig {
                value: None,
                inner: None,
            },
        );
        assert!(absent.is_ok(), "absent fields must pass: {absent:?}");
    }

    #[test]
    fn from_typed_produces_correct_config_values() {
        let config = TestConfig {
            value: 73.3,
            name: "sensor_a".to_string(),
        };
        let ec = EquipmentConfig::from_typed(
            "sensor".to_string(),
            "SensorClass".to_string(),
            config.clone(),
        )
        .unwrap();
        let recovered: TestConfig = ec.typed().unwrap();
        assert_eq!(recovered.value, 73.3);
        assert_eq!(recovered.name, "sensor_a");
        assert_eq!(ec.name, "sensor");
        assert_eq!(ec.ochre_class, "SensorClass");
    }

    // ── resolve_zip precedence ──────────────────────────────────────────

    use hares_physics::zip::{ZipLoad, zip_defaults_for_class};

    fn raw_cfg(class: &str, pairs: &[(&str, f64)]) -> EquipmentConfig {
        let data = pairs
            .iter()
            .map(|&(k, v)| (k.to_string(), ConfigValue::Float(v)))
            .collect();
        EquipmentConfig::raw(class.to_string(), class.to_string(), data)
    }

    #[test]
    fn resolve_zip_falls_back_to_constant_power_for_unknown_class() {
        let cfg = raw_cfg("Totally Unknown Class", &[]);
        let resolved = super::resolve_zip(&cfg);
        assert_eq!(resolved.zip, ZipLoad::constant_power());
        // A scheduled/event load of unknown class is genuinely constant
        // power — the governing flag is real, not a Rule R1 pin.
        assert!(resolved.real_power_zip_applies);
    }

    #[test]
    fn resolve_zip_uses_class_defaults_when_no_sidecar_or_raw_keys() {
        let cfg = raw_cfg("ASHP Heater", &[]);
        let resolved = super::resolve_zip(&cfg);
        assert_eq!(
            resolved.zip,
            zip_defaults_for_class("ASHP Heater").expect("class row")
        );
        assert!(resolved.real_power_zip_applies);
    }

    #[test]
    fn resolve_zip_sidecar_beats_class_defaults() {
        let mut cfg = raw_cfg("ASHP Heater", &[]);
        let sidecar = ZipLoad::reactive_only(0.5, 0.62, -0.12, 0.87);
        cfg.zip = Some(sidecar);
        let resolved = super::resolve_zip(&cfg);
        assert_eq!(resolved.zip, sidecar);
        assert!(resolved.real_power_zip_applies);
    }

    #[test]
    fn resolve_zip_ignores_raw_payload_keys_entirely() {
        // The legacy raw `zip_*` config-key channel is gone: only the sidecar
        // and the class table feed the resolver.
        let cfg = raw_cfg("ASHP Heater", &[("zip_pf", 0.5)]);
        let resolved = super::resolve_zip(&cfg);
        assert_eq!(
            resolved.zip,
            zip_defaults_for_class("ASHP Heater").expect("class row")
        );
    }

    // ── validate_zip_sums ───────────────────────────────────────────────

    #[test]
    fn validate_zip_sums_accepts_all_class_rows() {
        for name in hares_physics::zip::ZIP_CLASS_NAMES {
            let zip = zip_defaults_for_class(name).expect("row");
            super::validate_zip_sums(&zip, name).expect("class row must satisfy sum invariants");
        }
        super::validate_zip_sums(&ZipLoad::constant_power(), "cp").expect("constant power");
    }

    #[test]
    fn validate_zip_sums_rejects_bad_real_sum() {
        let mut zip = ZipLoad::constant_power();
        zip.pp = 0.9;
        let err = super::validate_zip_sums(&zip, "eq").unwrap_err();
        assert!(
            err.to_string().contains("invalid ZIP coefficients"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_zip_sums_rejects_bad_reactive_sum_when_pf_nonzero() {
        let zip = ZipLoad::reactive_only(0.3, 0.3, 0.3, 0.9);
        let err = super::validate_zip_sums(&zip, "eq").unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid reactive ZIP coefficients"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_zip_sums_ignores_reactive_sum_with_pf_zero_sentinel() {
        // pf = 0 means the reactive polynomial is never evaluated.
        let zip = ZipLoad::reactive_only(0.3, 0.3, 0.3, 0.0);
        super::validate_zip_sums(&zip, "eq").expect("pf=0 sentinel skips reactive sum");
    }

    #[test]
    fn validate_zip_sums_rejects_non_finite_coefficients() {
        // The sidecar channel is reachable with non-finite values: the
        // defaults loader (`hares-input` `load_zip_parameters`) parses
        // `zip_parameters.toml` with no finiteness check, and TOML accepts
        // `nan`/`inf` natively. A NaN coefficient makes the sum NaN, and
        // `(NaN - 1.0).abs() > tolerance` is false, so the comparison-based
        // checks admit it: the guard documented to make "a bad `zip`
        // config override" fail at init "instead of silently skewing power"
        // must reject non-finite coefficients explicitly. Each arm names
        // the downstream effect of admitting it.
        let base = zip_defaults_for_class("ASHP Heater").expect("class row");
        let arms: &[(&str, ZipLoad)] = &[
            // NaN real side: sum NaN bypasses the `>` check; apply() then
            // publishes NaN real power at every step.
            (
                "zp = NaN",
                ZipLoad {
                    zp: f64::NAN,
                    ..base
                },
            ),
            // NaN reactive side with pf != 0: reactive sum NaN bypasses.
            (
                "zq = NaN",
                ZipLoad {
                    zq: f64::NAN,
                    ..base
                },
            ),
            // NaN pf: `NaN != 0.0` is true so the sentinel arm is skipped,
            // and tan(acos(NaN)) = NaN poisons Q.
            (
                "pf = NaN",
                ZipLoad {
                    pf: f64::NAN,
                    ..base
                },
            ),
            // Infinite pf leaves both sums finite; clamp(-1, 1) then makes
            // it behave silently as pf = 1 (Q == 0) — a wrong config
            // accepted without a signal.
            (
                "pf = +inf",
                ZipLoad {
                    pf: f64::INFINITY,
                    ..base
                },
            ),
            // Non-finite v0 is never sum-checked: v0 = NaN makes every
            // v/v0 NaN; v0 = +inf zeroes v/v0, silently rescaling real
            // power to pp at every voltage.
            (
                "v0 = NaN",
                ZipLoad {
                    v0: f64::NAN,
                    ..base
                },
            ),
            (
                "v0 = +inf",
                ZipLoad {
                    v0: f64::INFINITY,
                    ..base
                },
            ),
            // Control: an infinite real coefficient already fails the sum
            // check and must stay rejected.
            (
                "zp = +inf",
                ZipLoad {
                    zp: f64::INFINITY,
                    ..base
                },
            ),
        ];
        for (label, zip) in arms {
            let result = super::validate_zip_sums(zip, "eq");
            assert!(
                result.is_err(),
                "{label}: non-finite ZIP coefficient must fail validation, \
                 not pass silently into stepping and premise aggregation"
            );
        }
    }

    #[test]
    fn validate_zip_sums_rejects_non_positive_v0() {
        // `v0` is a division operand at `apply` (`v / v0`): v0 = 0 divides
        // by zero, v0 < 0 flips the sign of the normalized voltage. Both
        // are finite (the loader's finiteness check passes them), so the
        // positivity check is the only guard — it must reject them, naming
        // v0, while a sane v0 stays accepted.
        let base = zip_defaults_for_class("ASHP Heater").expect("class row");
        for v0 in [0.0_f64, -1.0] {
            let zip = ZipLoad { v0, ..base };
            let err = super::validate_zip_sums(&zip, "eq")
                .expect_err("non-positive v0 must fail validation");
            assert!(
                err.to_string().contains("v0"),
                "error must name v0, got: {err}"
            );
        }
        let sane = ZipLoad { v0: 0.98, ..base };
        super::validate_zip_sums(&sane, "eq").expect("a positive v0 must stay accepted");
    }

    #[test]
    fn validated_zip_produces_finite_power_at_nominal_voltage() {
        // `v0 > 0` is necessary but not sufficient: a positive v0 small
        // enough that the normalized voltage `v / v0` overflows still
        // corrupts `apply` — a subnormal v0 makes `v_norm` infinite, so
        // even a constant-power row (zp = 0: `0 * inf` = NaN) produces NaN
        // real power; a merely tiny v0 (1e-200) squares `v_norm` past
        // `f64::MAX` and produces infinite real power for impedance rows.
        // Both values are finite (the TOML loader's `is_finite` check
        // passes them) and positive (the `v0 <= 0.0` check passes them),
        // and both are reachable through the documented `"zip"` override
        // channel, which accepts any finite f64 — executed end-to-end, a
        // subnormal v0 override builds and initializes cleanly and then
        // panics the simulation mid-step (release builds: silent NaN).
        // The invariant a caller can rely on: a ZIP that passes validation
        // produces finite real power at nominal voltage. Rejecting such a
        // v0 at validation (or making apply safe) both satisfy it.
        let base = zip_defaults_for_class("ASHP Heater").expect("class row");
        let arms: &[(&str, f64)] = &[
            ("subnormal v0 (v_norm = inf)", 1e-320),
            ("tiny v0 (v_norm^2 overflows)", 1e-200),
            ("sane v0 (control, must stay accepted)", 0.98),
        ];
        for (label, v0) in arms {
            let zip = ZipLoad { v0: *v0, ..base };
            if let Ok(()) = super::validate_zip_sums(&zip, "eq") {
                let (real_w, reactive_var) = zip.apply(1.0, 1.0);
                assert!(
                    real_w.is_finite() && reactive_var.is_finite(),
                    "{label}: validation accepted v0 = {v0}, but apply at nominal \
                     voltage produces (P = {real_w}, Q = {reactive_var}) — a \
                     validated ZIP must produce finite power at nominal voltage"
                );
            }
        }
        // Guard against an over-broad fix: a sane v0 must stay accepted.
        let sane = ZipLoad { v0: 0.98, ..base };
        super::validate_zip_sums(&sane, "eq")
            .expect("a sane positive v0 must stay accepted by validation");
    }

    #[test]
    fn validated_zip_produces_finite_power_across_the_service_voltage_band() {
        // Near-maximum coefficients with exact cancellation defeat every
        // guard layer at nominal voltage: each field is finite, the sum
        // `zp + ip + pp` cancels to exactly 1.0 (`a + (-a) + 1`), and the
        // nominal-voltage probe cancels the same way — so the row is
        // fully validated. At any off-nominal voltage the cancellation
        // breaks: at 1.05 pu both products overflow with opposite signs
        // and `inf - inf` = NaN — silent NaN real power at the service
        // voltage this initiative's own reproduction drives
        // (`set_grid_voltage(0.95/1.05)`), reachable through the
        // documented `"zip"` override channel. A single-voltage probe
        // cannot bound band behavior; the caller-reliable invariant at
        // the band the engine operates over: a validated ZIP produces
        // finite real and reactive power across the ±5 % service band.
        // Rejecting such coefficients (magnitude bound, band probe) or
        // making apply safe both satisfy it.
        let zip = ZipLoad {
            zp: 1.79e308,
            ip: -1.79e308,
            pp: 1.0,
            zq: 0.0,
            iq: 0.0,
            pq: 1.0,
            pf: 0.84,
            v0: 1.0,
        };
        if let Ok(()) = super::validate_zip_sums(&zip, "eq") {
            for voltage_pu in [0.95, 1.0, 1.05] {
                let (real_w, reactive_var) = zip.apply(1.0, voltage_pu);
                assert!(
                    real_w.is_finite() && reactive_var.is_finite(),
                    "validation accepted zp = {zp}, ip = {ip} (sums cancel to 1 at \
                     nominal), but apply at {voltage_pu} pu produces (P = {real_w}, \
                     Q = {reactive_var}) — a validated ZIP must produce finite \
                     power across the service voltage band, not just at nominal",
                    zp = zip.zp,
                    ip = zip.ip,
                );
            }
        }
        // Guard against an over-broad fix: a sane row must stay accepted.
        let sane = zip_defaults_for_class("ASHP Heater").expect("class row");
        super::validate_zip_sums(&sane, "eq")
            .expect("a sane class row must stay accepted by validation");
    }

    #[test]
    fn validate_zip_sums_rejects_out_of_range_power_factor() {
        // `pf` is the one ZipLoad field the plausibility guard does not
        // check: power factor is cos(phi) and physically lies in [-1, 1]
        // (the sign convention documents negative = capacitive), but a
        // finite pf outside that range passes every guard — field
        // finiteness, the magnitude bound (pf is not in its coefficient
        // array), the sum checks, and the nominal-voltage probe (clamp(±)
        // lands on 1 or -1, tan(acos(±1)) ~ 0, finite) — so the row is
        // fully validated and then silently clamps at every use: Q is
        // zeroed (pf > 1) with no signal, `equipment_zip` publishes the
        // garbage pf, and a caller applying the documented Q formula
        // (Q = P * tan(acos(pf)) * base) to the published pf gets NaN
        // while the engine computes 0. Executed end-to-end: a
        // `{"zip": {"pf": 1.5}}` override builds and initializes cleanly
        // and `equipment_zip` publishes `pf: 1.5`. The pass-1 guard
        // rejected non-finite pf; finite-but-out-of-range pf is the
        // surviving sibling, and every DER path already validates pf in
        // (0, 1] — the ZIP channel must hold the same line.
        let base = zip_defaults_for_class("ASHP Heater").expect("class row");
        for pf in [1.5_f64, 50.0, -1.2] {
            let zip = ZipLoad { pf, ..base };
            let result = super::validate_zip_sums(&zip, "eq");
            assert!(
                result.is_err(),
                "pf = {pf} is outside the physical [-1, 1] range and must fail \
                 validation, not pass silently and clamp at every use"
            );
        }
        // Guard against an over-broad fix: pf inside [-1, 1] — including
        // the signed capacitive convention and the 0.0 "no reactive"
        // sentinel — must stay accepted.
        for pf in [0.84_f64, 1.0, -0.5, 0.0] {
            let zip = ZipLoad { pf, ..base };
            super::validate_zip_sums(&zip, "eq").unwrap_or_else(|err| {
                panic!(
                    "pf = {pf} is legitimate (in-range, signed, or sentinel) \
                       and must stay accepted, got: {err}"
                )
            });
        }
    }

    // ── zip sidecar serde ───────────────────────────────────────────────

    #[test]
    fn equipment_config_round_trips_with_zip_sidecar() {
        let mut cfg = raw_cfg("ASHP Heater", &[]);
        cfg.zip = Some(zip_defaults_for_class("ASHP Heater").expect("class row"));
        let json = serde_json::to_string(&cfg).expect("serialize");
        assert!(
            json.contains("\"zip\""),
            "zip sidecar must serialize: {json}"
        );
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.zip, cfg.zip);
        assert_eq!(back, cfg);
    }

    #[test]
    fn equipment_config_without_zip_omits_key_and_round_trips() {
        let cfg = raw_cfg("ASHP Heater", &[]);
        let json = serde_json::to_string(&cfg).expect("serialize");
        assert!(
            !json.contains("\"zip\""),
            "None sidecar must be skipped: {json}"
        );
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.zip, None);
        assert_eq!(back, cfg);
    }

    #[test]
    fn equipment_config_round_trips_hvac_sequence_rank_sidecar() {
        let mut cfg = raw_cfg("ASHP Heater", &[]);
        cfg.hvac_sequence_rank = Some(3);
        cfg.hvac_cooling_sequence_rank = Some(5);
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, cfg);
        assert_eq!(back.hvac_sequence_rank, Some(3));
        assert_eq!(back.hvac_cooling_sequence_rank, Some(5));

        cfg.hvac_sequence_rank = None;
        cfg.hvac_cooling_sequence_rank = None;
        let json = serde_json::to_string(&cfg).expect("serialize without a rank");
        assert!(
            !json.contains("\"hvac_sequence_rank\"")
                && !json.contains("\"hvac_cooling_sequence_rank\""),
            "absent ranks must preserve the prior serialized shape: {json}"
        );
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, cfg);
    }

    #[test]
    fn equipment_config_round_trips_hvac_is_backup_sidecar() {
        let mut cfg = raw_cfg("Gas Furnace", &[]);
        cfg.hvac_is_backup = true;
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, cfg);
        assert!(back.hvac_is_backup);

        cfg.hvac_is_backup = false;
        let json = serde_json::to_string(&cfg).expect("serialize without the marker");
        assert!(
            !json.contains("\"hvac_is_backup\""),
            "an absent marker must preserve the prior serialized shape: {json}"
        );
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, cfg);
    }

    #[test]
    fn old_serialized_configs_without_zip_key_still_deserialize() {
        // JSON captured from the pre-sidecar schema: no "zip" key anywhere.
        let json = r#"{
            "name": "ASHP Heater",
            "ochre_class": "ASHP Heater",
            "payload": {"kind": "raw", "data": {"power_constant_w": 1500.0}}
        }"#;
        let cfg: EquipmentConfig = serde_json::from_str(json).expect("legacy deserialize");
        assert_eq!(cfg.zip, None);
        assert_eq!(cfg.get_f64("power_constant_w"), Some(1500.0));
    }

    #[test]
    fn equipment_config_defaults_absent_hvac_controller_to_unspecified() {
        let json = r#"{
            "name": "ASHP Heater",
            "ochre_class": "ASHP Heater",
            "payload": {"kind": "raw", "data": {}}
        }"#;
        let cfg: EquipmentConfig = serde_json::from_str(json).expect("legacy deserialize");
        let expected = hares_types::HvacControllerMetadata::new(
            hares_types::HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Unspecified,
            },
            hares_types::HvacControllerWiring::Unspecified,
        );
        assert_eq!(cfg.hvac_controller, expected);
        assert_eq!(cfg.hvac_controller.smart_thermostat(), None);
        assert_eq!(cfg.hvac_controller.line_voltage_controller(), None);
        assert_eq!(cfg.hvac_controller.remote_dr_addressable(), None);
    }

    #[test]
    fn equipment_config_round_trips_hvac_controller_sidecar_json() {
        let mut cfg = raw_cfg("ASHP Heater", &[]);
        cfg.hvac_controller = hares_types::HvacControllerMetadata::new(
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            hares_types::HvacControllerWiring::LineVoltage,
        );
        let json = serde_json::to_string(&cfg).expect("serialize");
        let back: EquipmentConfig = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, cfg);
        assert_eq!(back.hvac_controller, cfg.hvac_controller);
    }
}
