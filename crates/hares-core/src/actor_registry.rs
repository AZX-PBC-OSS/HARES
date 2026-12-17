//! Actor registry for dynamic actor creation.
//!
//! Mirrors the [`EquipmentRegistry`](hares_equipment::EquipmentRegistry) pattern
//! for actors. Built-in actors are auto-registered; users can register custom
//! actors for both Rust and Python consumers.
//!
//! # Example
//!
//! ```ignore
//! use hares_core::actor_registry::{ActorRegistry, ActorConfig};
//!
//! let registry = ActorRegistry::new();
//! let config = ActorConfig::new("Thermostat", "IdealThermostat");
//! let actor = registry.create(config)?;
//! ```
//!
//! # ConfigValue Types
//!
//! Actor parameters use [`ConfigValue`] from `hares_equipment::config`:
//!
//! | Variant | Rust Type | Python Type | Example |
//! |---------|-----------|-------------|---------|
//! | `Float` | `f64` | `float` | `20.0` |
//! | `Text` | `String` | `str` | `"HVAC"` |
//! | `Bool` | `bool` | `bool` | `true` |
//! | `FloatArray` | `Vec<f64>` | `list[float]` | `[20.0, 22.0]` |

use std::collections::HashMap;
use std::sync::Arc;

use hares_control::DispatchTarget;
use hares_equipment::config::ConfigValue;
use hares_types::{
    BmsMode, DRLevel, EndUse, GridExportRule, HaresError, ThermostatBandClass,
    validate_thermostat_band_c,
};

use crate::Actor;
use crate::actors::{
    AlwaysComply, BatteryManagementActor, BmsParams, DrAction, DrCompliance, EquipmentBehavior,
    EvDriverActor, EvDriverParams, IdealThermostat, Occupant, OverrideState, Presence,
    Probabilistic, SafetyMonitor,
};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;

pub type ActorFactory =
    Box<dyn Fn(ActorConfig) -> Result<Box<dyn Actor>, HaresError> + Send + Sync + 'static>;

/// The value type one declared actor parameter expects: the variant of
/// [`ConfigValue`] the factory's accessor reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActorParamKind {
    F64,
    Text,
    Bool,
    F64Array,
}

impl ActorParamKind {
    /// The type's own name, for the validation errors: the ConfigValue
    /// variant names the factory-level errors already use.
    fn name(self) -> &'static str {
        match self {
            Self::F64 => "a float",
            Self::Text => "a string",
            Self::Bool => "a bool",
            Self::F64Array => "a float array",
        }
    }

    /// Whether the value's variant is the declared type.
    fn accepts(self, value: &ConfigValue) -> bool {
        match self {
            Self::F64 => matches!(value, ConfigValue::Float(_)),
            Self::Text => matches!(value, ConfigValue::Text(_)),
            Self::Bool => matches!(value, ConfigValue::Bool(_)),
            Self::F64Array => matches!(value, ConfigValue::FloatArray(_)),
        }
    }
}

/// One declared parameter of an actor factory's schema: its name, its
/// expected value type and whether the factory requires it. A parameter
/// not in the factory's schema is the caller's error, never a silent
/// default.
#[derive(Clone, Copy, Debug)]
pub struct ActorParamDecl {
    pub name: &'static str,
    pub kind: ActorParamKind,
    pub required: bool,
}

/// One actor type's parameter schema: the declared parameters the
/// registry validates `create`'s config against, before the factory runs.
pub type ActorParamSchema = &'static [ActorParamDecl];

/// The validation errors `create` raises, one contract: an unknown name,
/// a wrong-typed value or a missing required parameter is a typed error
/// naming the actor, the parameter and the expected type.
fn validate_actor_params(
    actor_type: &str,
    schema: ActorParamSchema,
    config: &ActorConfig,
) -> Result<(), HaresError> {
    for (key, value) in &config.parameters {
        let Some(decl) = schema.iter().find(|decl| decl.name == key.as_str()) else {
            let known = schema
                .iter()
                .map(|decl| decl.name)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(HaresError::Control(format!(
                "unknown parameter '{key}' on actor type {actor_type}: the declared \
                 parameters are {known}"
            )));
        };
        if !decl.kind.accepts(value) {
            let actual = match value {
                ConfigValue::Float(_) => "a float",
                ConfigValue::Text(_) => "a string",
                ConfigValue::Bool(_) => "a bool",
                ConfigValue::FloatArray(_) => "a float array",
            };
            return Err(HaresError::Control(format!(
                "parameter '{key}' on actor type {actor_type} expects {}, got {actual}: {value}",
                decl.kind.name(),
            )));
        }
    }
    for decl in schema {
        if decl.required && !config.parameters.contains_key(decl.name) {
            return Err(HaresError::Control(format!(
                "actor type {actor_type} requires the '{}' parameter",
                decl.name
            )));
        }
    }
    Ok(())
}

/// Initialization parameters for one actor instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActorConfig {
    pub name: String,
    pub actor_type: String,
    pub parameters: HashMap<String, ConfigValue>,
    /// The dwelling's building id, set by the caller that has the
    /// dwelling (the Python `add_actor_by_name` surface). The EV driver's
    /// key material keys on it: two dwellings' identically-configured
    /// drivers must not draw the same driving series. `0` until a caller
    /// sets it.
    pub dwelling_id: i64,
}

impl ActorConfig {
    pub fn new(name: impl Into<String>, actor_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            actor_type: actor_type.into(),
            parameters: HashMap::new(),
            dwelling_id: 0,
        }
    }

    pub fn with_param(mut self, key: impl Into<String>, value: ConfigValue) -> Self {
        self.parameters.insert(key.into(), value);
        self
    }

    pub fn get_f64(&self, key: &str) -> Option<f64> {
        self.parameters.get(key).and_then(ConfigValue::as_f64)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.parameters.get(key).and_then(ConfigValue::as_str)
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.parameters.get(key).and_then(ConfigValue::as_bool)
    }

    pub fn get_f64_array(&self, key: &str) -> Option<&[f64]> {
        self.parameters.get(key).and_then(ConfigValue::as_f64_array)
    }
}

// The built-ins' parameter schemas: one table per factory, the declared
// contract `create` validates against. A parameter a factory reads must
// be declared here; the declaration is the name, the expected value type
// and whether the factory requires it.
const IDEAL_THERMOSTAT_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "target",
        kind: ActorParamKind::Text,
        required: true,
    },
    ActorParamDecl {
        name: "heating_c",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "cooling_c",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "deadband_c",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "hysteresis_c",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "deadband_offset",
        kind: ActorParamKind::F64,
        required: false,
    },
];

const OCCUPANT_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "lighting_target",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "occupancy_column",
        kind: ActorParamKind::F64Array,
        required: false,
    },
];

const EV_DRIVER_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "target",
        kind: ActorParamKind::Text,
        required: true,
    },
    ActorParamDecl {
        name: "seed",
        kind: ActorParamKind::F64,
        required: true,
    },
    ActorParamDecl {
        name: "preset",
        kind: ActorParamKind::Text,
        required: false,
    },
    // The behavior's SI parameters (`EvDriverParams::from_registry_config`,
    // the same names docs/python.md publishes): every one the factory reads
    // must be declared, or a legitimate configured value is refused as an
    // unknown key.
    ActorParamDecl {
        name: "event_day_ratio",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "daily_drive_distance_mean_m",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "fuel_economy_j_per_m",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "capacity_j",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "max_charge_w",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "average_speed_m_per_s",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "range_anxiety_distance_m",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "away_charge_fraction",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "away_charge_power_w",
        kind: ActorParamKind::F64,
        required: false,
    },
];

const DR_COMPLIANCE_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "compliance_rate",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "seed",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "always_comply",
        kind: ActorParamKind::Bool,
        required: false,
    },
    ActorParamDecl {
        name: "hvac_target",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "hvac_action",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "load_targets",
        kind: ActorParamKind::Text,
        required: false,
    },
];

const BATTERY_MANAGEMENT_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "target",
        kind: ActorParamKind::Text,
        required: true,
    },
    ActorParamDecl {
        name: "steps_per_day",
        kind: ActorParamKind::F64,
        required: true,
    },
    ActorParamDecl {
        name: "mode",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "min_soc",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "max_soc",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "solar_only_charging",
        kind: ActorParamKind::Bool,
        required: false,
    },
    ActorParamDecl {
        name: "surplus_deadband_w",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "reserve_soc",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "charge_threshold_percentile",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "discharge_threshold_percentile",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "price_deadband",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "min_duration_steps",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "target_soc",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "charge_from_grid",
        kind: ActorParamKind::Bool,
        required: false,
    },
    ActorParamDecl {
        name: "charge_rate_fraction",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "soc_deadband",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "grid_export_rule",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "max_charge_w",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "max_discharge_w",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "min_dwell_steps",
        kind: ActorParamKind::F64,
        required: false,
    },
];

const SAFETY_MONITOR_PARAMS: ActorParamSchema = &[
    ActorParamDecl {
        name: "target",
        kind: ActorParamKind::Text,
        required: false,
    },
    ActorParamDecl {
        name: "freeze_threshold_c",
        kind: ActorParamKind::F64,
        required: false,
    },
    ActorParamDecl {
        name: "over_temp_threshold_c",
        kind: ActorParamKind::F64,
        required: false,
    },
];

fn parse_dispatch_target(raw: &str) -> Result<DispatchTarget, HaresError> {
    if let Some(rest) = raw.strip_prefix("name:") {
        if rest.is_empty() {
            return Err(HaresError::Control(
                "dispatch target 'name:' requires a non-empty equipment name".into(),
            ));
        }
        Ok(DispatchTarget::ByName(Arc::from(rest)))
    } else if let Some(rest) = raw.strip_prefix("end_use:") {
        if rest.is_empty() {
            return Err(HaresError::Control(
                "dispatch target 'end_use:' requires a non-empty end-use string".into(),
            ));
        }
        Ok(DispatchTarget::ByEndUse(EndUse::custom(rest.to_string())))
    } else {
        Err(HaresError::Control(format!(
            "invalid dispatch target '{raw}': must start with 'name:' or 'end_use:'"
        )))
    }
}

fn parse_dr_action(raw: &str) -> Result<DrAction, HaresError> {
    match raw {
        "TurnOff" => Ok(DrAction::TurnOff),
        "None" => Ok(DrAction::None),
        s if s.starts_with("DemandResponse:") => {
            let rest = s.strip_prefix("DemandResponse:").unwrap();
            let colon = rest.find(':');
            let (level_str, dur_str) = match colon {
                Some(i) => (&rest[..i], Some(&rest[i + 1..])),
                None => (rest, None),
            };
            let level = match level_str {
                "Normal" => DRLevel::Normal,
                "Moderate" => DRLevel::Moderate,
                "High" => DRLevel::High,
                "Critical" => DRLevel::Critical,
                "GridEmergency" => DRLevel::GridEmergency,
                unknown => {
                    return Err(HaresError::Control(format!(
                        "unknown DR level '{unknown}' in DemandResponse for '{raw}': \
                         valid levels are Normal, Moderate, High, Critical, GridEmergency"
                    )));
                }
            };
            let duration_s = match dur_str {
                Some("inf") | Some("Inf") | Some("none") | Some("None") => None,
                Some(s) => {
                    let d = s.parse::<f64>().map_err(|_| {
                        HaresError::Control(format!(
                            "invalid duration_s for DemandResponse in '{raw}'"
                        ))
                    })?;
                    // A non-positive duration is invalid input: the DR event
                    // can never run.
                    if d <= 0.0 {
                        return Err(HaresError::Control(format!(
                            "DemandResponse duration_s must be positive, got {d} in '{raw}'"
                        )));
                    }
                    Some(d)
                }
                None => None,
            };
            Ok(DrAction::demand_response(level, duration_s))
        }
        s if s.starts_with("SetpointAdjust:") => {
            let rest = s.strip_prefix("SetpointAdjust:").unwrap();
            let (delta, direction) = match rest.split_once(':') {
                Some((delta, direction)) => (delta, Some(direction)),
                None => (rest, None),
            };
            let val: f64 = delta.parse().map_err(|_| {
                HaresError::Control(format!("invalid delta_c for SetpointAdjust in '{raw}'"))
            })?;
            match direction {
                None => Ok(DrAction::setpoint_delta(val)),
                Some("PreHeat") => Ok(DrAction::preheat(val)),
                Some("PreCool") => Ok(DrAction::precool(val)),
                Some(other) => Err(HaresError::Control(format!(
                    "unknown SetpointAdjust direction '{other}' in '{raw}': expected PreHeat or PreCool"
                ))),
            }
        }
        s if s.starts_with("LoadCurtailment:") => {
            let val: f64 = s
                .strip_prefix("LoadCurtailment:")
                .unwrap()
                .parse()
                .map_err(|_| {
                    HaresError::Control(format!("invalid fraction for LoadCurtailment in '{raw}'"))
                })?;
            Ok(DrAction::curtail(val))
        }
        s if s.starts_with("PowerLimit:") => {
            // The limit is W with an explicit unit suffix: a bare number
            // cannot be told apart between kW and W, so the bare form is
            // rejected naming the suffixed form.
            let val = s.strip_prefix("PowerLimit:").unwrap();
            let max_w: f64 = val
                .strip_suffix('W')
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| {
                    HaresError::Control(format!(
                        "invalid max power for PowerLimit in '{raw}': the limit takes \
                         its unit suffix, PowerLimit:<max>W (for example PowerLimit:5000W)"
                    ))
                })?;
            Ok(DrAction::limit_power(max_w))
        }
        s if s.starts_with("AbsoluteSetpoint:") => {
            let rest = s.strip_prefix("AbsoluteSetpoint:").unwrap();
            let parts: Vec<&str> = rest.splitn(2, ':').collect();
            if parts.len() != 2 {
                return Err(HaresError::Control(format!(
                    "AbsoluteSetpoint requires heating_c:cooling_c, got '{rest}'"
                )));
            }
            let heat: f64 = parts[0].parse().map_err(|_| {
                HaresError::Control(format!("invalid heating_c for AbsoluteSetpoint in '{raw}'"))
            })?;
            let cool: f64 = parts[1].parse().map_err(|_| {
                HaresError::Control(format!("invalid cooling_c for AbsoluteSetpoint in '{raw}'"))
            })?;
            Ok(DrAction::absolute_setpoint(heat, cool))
        }
        _ => Err(HaresError::Control(format!(
            "unknown DrAction '{raw}': valid actions are TurnOff, \
             SetpointAdjust:<delta_c>[:PreHeat|:PreCool], \
             LoadCurtailment:<fraction>, PowerLimit:<max>W, \
             AbsoluteSetpoint:<heating_c>:<cooling_c>, \
             DemandResponse:<level>[:<duration_s>], None"
        ))),
    }
}

fn parse_load_target(raw: &str) -> Result<(DispatchTarget, DrAction), HaresError> {
    let (prefix, rest) = raw.split_once(':').ok_or_else(|| {
        HaresError::Control(format!(
            "invalid load target '{raw}': missing target prefix (name: or end_use:)"
        ))
    })?;
    match prefix {
        "name" => {
            let (equip_name, action_str) = rest.split_once(':').ok_or_else(|| {
                HaresError::Control(format!(
                    "load target '{raw}' missing action after equipment name"
                ))
            })?;
            if equip_name.is_empty() {
                return Err(HaresError::Control(format!(
                    "load target '{raw}' has empty equipment name"
                )));
            }
            let target = DispatchTarget::ByName(Arc::from(equip_name));
            let action = parse_dr_action(action_str)?;
            Ok((target, action))
        }
        "end_use" => {
            let (end_use_str, action_str) = rest.split_once(':').ok_or_else(|| {
                HaresError::Control(format!("load target '{raw}' missing action after end_use"))
            })?;
            if end_use_str.is_empty() {
                return Err(HaresError::Control(format!(
                    "load target '{raw}' has empty end_use"
                )));
            }
            let target = DispatchTarget::ByEndUse(EndUse::custom(end_use_str.to_string()));
            let action = parse_dr_action(action_str)?;
            Ok((target, action))
        }
        other => Err(HaresError::Control(format!(
            "load target prefix must be 'name' or 'end_use', got '{other}' in '{raw}'"
        ))),
    }
}

fn parse_load_targets(raw: &str) -> Result<Vec<(DispatchTarget, DrAction)>, HaresError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    raw.split(';')
        .map(|s| parse_load_target(s.trim()))
        .collect()
}

/// Registry mapping actor type strings to actor constructors.
#[derive(Default)]
pub struct ActorRegistry {
    factories: HashMap<String, ActorFactory>,
    /// The declared parameter schemas, one per type that declares one: a
    /// type without a schema (an external registration) keeps the
    /// no-validation contract its factory was written under.
    schemas: HashMap<String, ActorParamSchema>,
}

impl ActorRegistry {
    #[must_use]
    pub fn new() -> Self {
        let mut registry = Self {
            factories: HashMap::new(),
            schemas: HashMap::new(),
        };
        Self::register_builtins(&mut registry);
        registry
    }

    fn register_builtins(registry: &mut Self) {
        registry.register_with_schema(
            "IdealThermostat",
            IDEAL_THERMOSTAT_PARAMS,
            Box::new(|config: ActorConfig| {
                let target = config.get_str("target").ok_or_else(|| {
                    HaresError::Control("IdealThermostat requires 'target' parameter".into())
                })?;
                let mut actor = IdealThermostat::new(target).with_name(&config.name);
                if let (Some(heat), Some(cool)) =
                    (config.get_f64("heating_c"), config.get_f64("cooling_c"))
                {
                    actor.set_override(OverrideState {
                        heating_setpoint_c: Some(heat),
                        cooling_setpoint_c: Some(cool),
                        deadband_c: None,
                    })?;
                } else if let Some(heat) = config.get_f64("heating_c") {
                    actor = actor.with_heating_setpoint(heat);
                } else if let Some(cool) = config.get_f64("cooling_c") {
                    actor = actor.with_cooling_setpoint(cool);
                }
                if let Some(deadband) = config.get_f64("deadband_c") {
                    validate_thermostat_band_c(ThermostatBandClass::Ideal, "deadband_c", deadband)?;
                    actor = actor.with_deadband(deadband);
                }
                if let Some(h) = config.get_f64("hysteresis_c") {
                    validate_thermostat_band_c(ThermostatBandClass::Ideal, "hysteresis_c", h)?;
                    actor = actor.with_hysteresis(h);
                }
                if let Some(offset) = config.get_f64("deadband_offset") {
                    if !offset.is_finite() || !(0.0..=1.0).contains(&offset) {
                        return Err(HaresError::Control(format!(
                            "parameter 'deadband_offset' on actor type IdealThermostat must be \
                             finite and within [0, 1], got {offset}"
                        )));
                    }
                    actor = actor.with_deadband_offset(offset);
                }
                Ok(Box::new(actor))
            }),
        );

        registry.register_with_schema(
            "Occupant",
            OCCUPANT_PARAMS,
            Box::new(|config: ActorConfig| {
                let mut occupant = Occupant::new(&config.name);
                if let Some(target) = config.get_str("lighting_target") {
                    occupant = occupant
                        .with_lighting(target, EquipmentBehavior::default().off_when_away());
                }
                if let Some(occupancy_column) = config.get_f64_array("occupancy_column") {
                    let presence_schedule: Vec<Presence> = occupancy_column
                        .iter()
                        .map(|&v| {
                            if v > 0.0 {
                                Presence::Home
                            } else {
                                Presence::Away
                            }
                        })
                        .collect();
                    occupant = occupant.with_presence_schedule(presence_schedule);
                }
                Ok(Box::new(occupant))
            }),
        );

        registry.register_with_schema(
            "EvDriver",
            EV_DRIVER_PARAMS,
            Box::new(|config: ActorConfig| {
                let target = config
                    .get_str("target")
                    .ok_or_else(|| {
                        HaresError::Control("EvDriver requires 'target' parameter".into())
                    })?
                    .to_string();
                let seed = config.get_f64("seed").ok_or_else(|| {
                    HaresError::Control("EvDriver requires 'seed' parameter".into())
                })? as u64;

                let params = EvDriverParams::from_registry_config(&config)?;
                // The dwelling identity rides the key material (both the
                // sources' derivations above and the day roll here): the
                // same configured seed in two dwellings must not draw the
                // same driving series.
                let seed_bytes =
                    crate::actors::ev_driver::driver_key_material(seed, config.dwelling_id);
                // The day-roll stream rides the reserved EV-driver stream
                // nonce, the same partition the dwelling's built-in
                // drivers draw from: the caller's key at stream 0 is the
                // dwelling rng's own stream (`dwelling_seed` with building
                // id 0), and the driving sources' tagged keys are stream-0
                // keys beside it - every consumer of the caller's key
                // draws from its own keystream.
                let day_roll = crate::rng::derive_sub_rng(
                    &ChaCha8Rng::from_seed(seed_bytes),
                    crate::rng::RNG_STREAM_EV_DRIVER_BASE,
                );
                let actor = EvDriverActor::new(&config.name, &target, params, day_roll);
                Ok(Box::new(actor))
            }),
        );

        registry.register_with_schema(
            "DrCompliance",
            DR_COMPLIANCE_PARAMS,
            Box::new(|config: ActorConfig| {
                let mut actor = DrCompliance::new(&config.name);
                if let Some(rate) = config.get_f64("compliance_rate") {
                    actor = actor.with_compliance_model(Probabilistic {
                        compliance_rate: rate,
                        seed: config.get_f64("seed").map(|f| f as u64).unwrap_or(0),
                    });
                } else if config.get_bool("always_comply").unwrap_or(false) {
                    actor = actor.with_compliance_model(AlwaysComply);
                }
                if let Some(target_str) = config.get_str("hvac_target") {
                    let target = parse_dispatch_target(target_str)?;
                    actor = actor.with_hvac_target(target);
                }
                if let Some(action_str) = config.get_str("hvac_action") {
                    let action = parse_dr_action(action_str)?;
                    actor = actor.with_hvac_action(action);
                }
                if let Some(load_str) = config.get_str("load_targets") {
                    let targets = parse_load_targets(load_str)?;
                    for (target, action) in targets {
                        actor = actor.with_load_target(target, action);
                    }
                }
                {
                    // A half-configured pair can never dispatch: the
                    // unmatched half silently emits nothing.
                    let has_hvac_target = config.get_str("hvac_target").is_some();
                    let has_hvac_action = config.get_str("hvac_action").is_some();
                    if has_hvac_target && !has_hvac_action {
                        return Err(HaresError::Dwelling(format!(
                            "DrCompliance actor '{}': hvac_target set without \
                             hvac_action; the pair must be fully configured",
                            config.name
                        )));
                    }
                    if has_hvac_action && !has_hvac_target {
                        return Err(HaresError::Dwelling(format!(
                            "DrCompliance actor '{}': hvac_action set without \
                             hvac_target; the pair must be fully configured",
                            config.name
                        )));
                    }
                }
                Ok(Box::new(actor))
            }),
        );

        registry.register_with_schema(
            "BatteryManagement",
            BATTERY_MANAGEMENT_PARAMS,
            Box::new(|config: ActorConfig| {
                let target = config
                    .get_str("target")
                    .ok_or_else(|| {
                        HaresError::Control("BatteryManagement requires 'target' parameter".into())
                    })?
                    .to_string();
                let mode_str = config.get_str("mode").unwrap_or("self_consumption");
                let bms_mode = match mode_str {
                    "self_consumption" => BmsMode::SelfConsumption {
                        min_soc: config.get_f64("min_soc").unwrap_or(0.1),
                        max_soc: config.get_f64("max_soc").unwrap_or(1.0),
                        solar_only_charging: config
                            .get_bool("solar_only_charging")
                            .unwrap_or(false),
                        // The parameter is W (SI), passed through with no
                        // conversion.
                        surplus_deadband_w: config.get_f64("surplus_deadband_w").unwrap_or(0.0),
                    },
                    "tou" | "time_of_use" => BmsMode::TimeOfUseOptimization {
                        reserve_soc: config.get_f64("reserve_soc").unwrap_or(0.2),
                        charge_threshold_percentile: config
                            .get_f64("charge_threshold_percentile")
                            .unwrap_or(0.25),
                        discharge_threshold_percentile: config
                            .get_f64("discharge_threshold_percentile")
                            .unwrap_or(0.75),
                        solar_only_charging: config
                            .get_bool("solar_only_charging")
                            .unwrap_or(false),
                        price_deadband: config.get_f64("price_deadband").unwrap_or(0.0),
                        min_duration_steps: config
                            .get_f64("min_duration_steps")
                            .map(|v| if v > 0.0 { Some(v as usize) } else { None })
                            .unwrap_or(None),
                    },
                    "backup" | "backup_reserve" => BmsMode::BackupReserve {
                        target_soc: config.get_f64("target_soc").unwrap_or(0.8),
                        charge_from_grid: config.get_bool("charge_from_grid").unwrap_or(true),
                        charge_rate_fraction: config.get_f64("charge_rate_fraction").unwrap_or(1.0),
                        soc_deadband: config.get_f64("soc_deadband").unwrap_or(0.0),
                    },
                    "manual" => BmsMode::Manual,
                    other => {
                        return Err(HaresError::Control(format!(
                            "Unknown BMS mode: {other:?}. Valid: \
                             self_consumption, tou/time_of_use, \
                             backup/backup_reserve, manual"
                        )));
                    }
                };
                // This closure is the user-facing boundary, so validate here;
                // BatteryManagementActor::new/with_name stay unvalidated
                // internal constructors (battery init validates its own path).
                bms_mode.validate().map_err(|e| {
                    HaresError::Control(format!("invalid BatteryManagement mode {mode_str}: {e}"))
                })?;
                let export_str = config.get_str("grid_export_rule").unwrap_or("unrestricted");
                let grid_export_rule = match export_str {
                    "unrestricted" => GridExportRule::Unrestricted,
                    "solar_only" => GridExportRule::SolarOnly,
                    "disabled" => GridExportRule::Disabled,
                    other => {
                        return Err(HaresError::Control(format!(
                            "Unknown grid export rule: {other:?}. \
                             Valid: unrestricted, solar_only, disabled"
                        )));
                    }
                };
                let max_charge_w = config.get_f64("max_charge_w").unwrap_or(5000.0);
                let max_discharge_w = config.get_f64("max_discharge_w").unwrap_or(5000.0);

                // steps_per_day must match the simulation timestep: 86400 / time_res_s.
                // The caller is expected to provide this; no sensible default exists.
                let steps_per_day = config
                    .get_f64("steps_per_day")
                    .map(|v| v as usize)
                    .ok_or_else(|| {
                        HaresError::Control(
                            "BatteryManagement requires 'steps_per_day' parameter \
                             (= 86400 / time_res_s)"
                                .into(),
                        )
                    })?;
                let min_dwell_steps = config
                    .get_f64("min_dwell_steps")
                    .map(|v| v as usize)
                    .unwrap_or(0);
                let actor = BatteryManagementActor::with_name(
                    &config.name,
                    &target,
                    BmsParams {
                        bms_mode,
                        grid_export_rule,
                        max_charge_w,
                        max_discharge_w,
                        price_schedule: None,
                        steps_per_day,
                        min_dwell_steps,
                    },
                );
                Ok(Box::new(actor))
            }),
        );

        registry.register_with_schema(
            "SafetyMonitor",
            SAFETY_MONITOR_PARAMS,
            Box::new(|config: ActorConfig| {
                let mut monitor = SafetyMonitor::new(&config.name);
                if let Some(t) = config.get_f64("freeze_threshold_c") {
                    monitor = monitor.with_freeze_protection_threshold(t);
                }
                if let Some(t) = config.get_f64("over_temp_threshold_c") {
                    monitor = monitor.with_over_temperature_threshold(t);
                }
                if let Some(target_str) = config.get_str("target") {
                    let end_use = match target_str {
                        "HVAC_HEATING" => EndUse::HVAC_HEATING,
                        "HVAC_COOLING" => EndUse::HVAC_COOLING,
                        "WATER_HEATING" => EndUse::WATER_HEATING,
                        other => {
                            return Err(HaresError::Control(format!(
                                "SafetyMonitor: unknown target '{other}'. \
                                 Valid: HVAC_HEATING, HVAC_COOLING, WATER_HEATING"
                            )));
                        }
                    };
                    monitor = monitor.with_target(DispatchTarget::ByEndUse(end_use));
                }
                Ok(Box::new(monitor))
            }),
        );
    }

    pub fn register(&mut self, actor_type: impl Into<String>, factory: ActorFactory) {
        self.factories.insert(actor_type.into(), factory);
    }

    /// Registers a factory with its parameter schema: `create` validates
    /// every config against the schema before the factory runs, so an
    /// unknown name, a wrong-typed value or a missing required parameter
    /// is a typed error instead of the factory's silent default.
    pub fn register_with_schema(
        &mut self,
        actor_type: impl Into<String>,
        schema: ActorParamSchema,
        factory: ActorFactory,
    ) {
        let actor_type = actor_type.into();
        self.schemas.insert(actor_type.clone(), schema);
        self.factories.insert(actor_type, factory);
    }

    #[must_use]
    pub fn get(&self, actor_type: &str) -> Option<&ActorFactory> {
        self.factories.get(actor_type)
    }

    pub fn create(&self, config: ActorConfig) -> Result<Box<dyn Actor>, HaresError> {
        // Every parameter key is checked against the removed-keys table
        // (scope `ActorParameter`, key `<actor_type>.<parameter>`) before
        // the factory runs, so a pre-rename parameter name names its
        // replacement instead of silently taking the default.
        for key in config.parameters.keys() {
            if let Some(replacement) = hares_types::removed_keys::removed_key(
                hares_types::removed_keys::KeyScope::ActorParameter,
                &format!("{}.{key}", config.actor_type),
            ) {
                return Err(HaresError::Control(format!(
                    "actor parameter '{key}' on {} was removed: {replacement}",
                    config.actor_type
                )));
            }
        }
        // A declared factory's schema is validated whole, before the
        // factory runs: the schema is the parameter contract.
        if let Some(schema) = self.schemas.get(&config.actor_type) {
            validate_actor_params(&config.actor_type, schema, &config)?;
        }
        match self.factories.get(&config.actor_type) {
            Some(factory) => factory(config),
            None => Err(HaresError::Control(format!(
                "unknown actor type: {}",
                config.actor_type
            ))),
        }
    }

    pub fn registered_types(&self) -> impl Iterator<Item = &String> {
        self.factories.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setpoint_adjust_names_its_direction() {
        assert_eq!(
            parse_dr_action("SetpointAdjust:2.0").unwrap(),
            DrAction::setpoint_delta(2.0)
        );
        assert_eq!(
            parse_dr_action("SetpointAdjust:2.0:PreHeat").unwrap(),
            DrAction::preheat(2.0)
        );
        assert_eq!(
            parse_dr_action("SetpointAdjust:2.0:PreCool").unwrap(),
            DrAction::precool(2.0)
        );
        assert!(parse_dr_action("SetpointAdjust:2.0:Sideways").is_err());
    }

    #[test]
    fn actor_config_new_creates_empty_params() {
        let config = ActorConfig::new("TestActor", "IdealThermostat");
        assert_eq!(config.name, "TestActor");
        assert_eq!(config.actor_type, "IdealThermostat");
        assert!(config.parameters.is_empty());
    }

    #[test]
    fn actor_config_with_param_adds_parameter() {
        let config = ActorConfig::new("Test", "IdealThermostat")
            .with_param("heating_c", ConfigValue::Float(20.0));
        assert_eq!(config.get_f64("heating_c"), Some(20.0));
    }

    #[test]
    fn actor_registry_new_registers_builtins() {
        let registry = ActorRegistry::new();
        let types: Vec<_> = registry.registered_types().collect();
        assert!(types.contains(&&"IdealThermostat".to_string()));
        assert!(types.contains(&&"Occupant".to_string()));
        assert!(types.contains(&&"DrCompliance".to_string()));
        assert!(types.contains(&&"EvDriver".to_string()));
        assert!(types.contains(&&"BatteryManagement".to_string()));
        assert!(types.contains(&&"SafetyMonitor".to_string()));
    }

    #[test]
    fn actor_registry_create_ev_driver() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Driver1", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0));
        let actor = registry.create(config).expect("create ev driver");
        assert_eq!(actor.name(), "Driver1");
    }

    #[test]
    fn actor_registry_create_ev_driver_with_preset() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Driver2", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0))
            .with_param("preset", ConfigValue::Text("daily_commuter_l2".into()));
        let actor = registry
            .create(config)
            .expect("create ev driver with preset");
        assert_eq!(actor.name(), "Driver2");
    }

    /// The registry driver's day-roll stream rides the reserved EV-driver
    /// stream nonce, the same partition the dwelling's built-in drivers
    /// draw from: stream 0 under the caller's key is the dwelling rng's
    /// own stream (`dwelling_seed` with building id 0), and a day-roll
    /// keyed there would replay the dwelling's draws.
    #[test]
    fn registry_ev_driver_day_roll_rides_a_reserved_stream_nonce() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Driver1", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0));
        let actor = registry.create(config).expect("create ev driver");
        let state = actor
            .rng_stream_state()
            .expect("the driver reports its stream state");
        assert_eq!(
            state.stream,
            crate::rng::RNG_STREAM_EV_DRIVER_BASE,
            "the registry driver's day-roll must ride the reserved EV-driver \
             stream nonce, not the dwelling stream the caller's key also feeds"
        );
    }

    /// Two dwellings' registry EV drivers with the same configured seed
    /// draw distinct driving series: the key material mixes the dwelling
    /// identity (the config-stable building id), so a fleet script that
    /// adds identically-configured drivers to every home never keys them
    /// to one keystream.
    #[test]
    fn ev_drivers_with_the_same_seed_in_two_dwellings_draw_distinct_series() {
        use crate::actor::testing::test_env;

        let distance_series = |dwelling_id: i64| {
            let config = ActorConfig::new("Driver1", "EvDriver")
                .with_param("target", ConfigValue::Text("EV1".into()))
                .with_param("seed", ConfigValue::Float(42.0))
                .with_param("preset", ConfigValue::Text("daily_commuter_l2".into()));
            let mut config = config;
            config.dwelling_id = dwelling_id;
            let mut params = EvDriverParams::from_registry_config(&config)
                .expect("the preset builds the driving sources");
            let env = test_env().build();
            (0..10)
                .map(|_| {
                    params
                        .daily_drive_distance_m
                        .value_at(&env)
                        .expect("the miles source draws")
                })
                .collect::<Vec<f64>>()
        };

        let home_a = distance_series(1);
        let home_b = distance_series(2);
        assert_ne!(
            home_a, home_b,
            "two dwellings' identically-configured EV drivers must not draw \
             the same miles series: the configured seed alone keys every \
             home's driver to one keystream"
        );
        assert_eq!(
            home_a,
            distance_series(1),
            "the same dwelling identity is reproducible"
        );
    }

    #[test]
    fn actor_registry_create_ev_driver_unknown_preset_errors() {
        // A present-but-typo'd preset must fail loudly — silently falling
        // through to the default strategy would change simulated charging
        // behavior with no signal to the user.
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Driver3", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0))
            .with_param("preset", ConfigValue::Text("daily_commuter_typo".into()));
        let err = registry
            .create(config)
            .err()
            .expect("unknown preset must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("daily_commuter_typo"),
            "error must name the bad preset value: {msg}"
        );
        assert!(
            msg.contains("DailyCommuterL2"),
            "error must list the valid preset ids: {msg}"
        );
    }

    #[test]
    fn actor_registry_create_ev_driver_non_string_preset_errors() {
        // A non-string preset (e.g. `preset = 3` in a TOML table) must not
        // silently take the default branch either: the key is present, so
        // the user intended a preset.
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Driver4", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0))
            .with_param("preset", ConfigValue::Float(3.0));
        let err = registry
            .create(config)
            .err()
            .expect("non-string preset must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("string"),
            "error must name the expected type: {msg}"
        );
        assert!(
            msg.contains("float"),
            "error must name the actual type: {msg}"
        );
    }

    /// `power_limit_action_requires_a_unit`: the demand-response action
    /// string takes its limit in W with an explicit unit suffix - a bare
    /// number cannot be told apart between kW and W, so `PowerLimit:5`
    /// fails naming the suffixed form, and `PowerLimit:5000W` limits to
    /// 5000 W.
    #[test]
    fn power_limit_action_requires_a_unit() {
        let err =
            parse_dr_action("PowerLimit:5").expect_err("the bare PowerLimit number is rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("PowerLimit:<max>W"),
            "the error must name the suffixed form PowerLimit:<max>W: {msg}"
        );

        let action = parse_dr_action("PowerLimit:5000W").expect("the suffixed form parses");
        assert_eq!(action, DrAction::limit_power(5000.0));
    }

    #[test]
    fn actor_registry_create_battery_management_inverted_soc_window_errors() {
        // The registry closure is the user-facing boundary: a domain-invalid
        // mode must be rejected here, not construct silently.
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("BMS1", "BatteryManagement")
            .with_param("target", ConfigValue::Text("BAT1".into()))
            .with_param("steps_per_day", ConfigValue::Float(96.0))
            .with_param("min_soc", ConfigValue::Float(0.9))
            .with_param("max_soc", ConfigValue::Float(0.2));
        let err = registry
            .create(config)
            .err()
            .expect("inverted SoC window must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("min_soc"),
            "error must name the offending field: {msg}"
        );
    }

    #[test]
    fn actor_registry_create_battery_management_negative_deadband_errors() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("BMS2", "BatteryManagement")
            .with_param("target", ConfigValue::Text("BAT1".into()))
            .with_param("steps_per_day", ConfigValue::Float(96.0))
            .with_param("surplus_deadband_kw", ConfigValue::Float(-1.0));
        let err = registry
            .create(config)
            .err()
            .expect("negative surplus deadband must be rejected");
        let msg = err.to_string();
        // The offending value reaches the fill's payload field, which is
        // SI (W): the error names the payload's own field.
        assert!(
            msg.contains("surplus_deadband_w"),
            "error must name the offending field: {msg}"
        );
    }

    #[test]
    fn actor_registry_create_ideal_thermostat() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("target", ConfigValue::Text("MainHVAC".into()))
            .with_param("heating_c", ConfigValue::Float(20.0));

        let actor = registry.create(config).expect("create actor");
        assert_eq!(actor.name(), "Thermostat");
    }

    #[test]
    fn actor_registry_ideal_thermostat_requires_target() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("heating_c", ConfigValue::Float(20.0));
        let err = registry
            .create(config)
            .err()
            .expect("a thermostat with no target must be rejected");
        assert!(err.to_string().contains("'target'"), "{err}");
    }

    #[test]
    fn actor_registry_ideal_thermostat_band_config_reaches_decide() {
        let registry = ActorRegistry::new();
        let env = crate::actor::testing::test_env().build();

        // With deadband_offset=0.75, hysteresis_c=0.5 requires a 0.25 C gap.
        // The 0.3 C pair passes only when the configured hysteresis reaches
        // the actor; the default 1 C hysteresis would require 0.5 C.
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("target", ConfigValue::Text("MainHVAC".into()))
            .with_param("heating_c", ConfigValue::Float(20.0))
            .with_param("cooling_c", ConfigValue::Float(20.3))
            .with_param("hysteresis_c", ConfigValue::Float(0.5))
            .with_param("deadband_offset", ConfigValue::Float(0.75));
        let mut actor = registry.create(config).expect("create actor");
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(
            requests.len(),
            1,
            "gap=0.3 with a 0.25 required gap should pass validation"
        );

        // The default hysteresis makes the same pair invalid at this offset.
        // This fails if registry construction drops the offset, because the
        // actor's default offset accepts every non-inverted pair.
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("target", ConfigValue::Text("MainHVAC".into()))
            .with_param("heating_c", ConfigValue::Float(20.0))
            .with_param("cooling_c", ConfigValue::Float(20.3))
            .with_param("deadband_offset", ConfigValue::Float(0.75));
        let mut actor = registry.create(config).expect("create actor");
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert!(requests.is_empty());
        assert!(!actor.healthy());
    }

    #[test]
    fn actor_registry_ideal_thermostat_accepts_equal_setpoints() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("target", ConfigValue::Text("MainHVAC".into()))
            .with_param("heating_c", ConfigValue::Float(20.0))
            .with_param("cooling_c", ConfigValue::Float(20.0));
        let mut actor = registry
            .create(config)
            .expect("equal setpoints satisfy the default zero minimum gap");

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn actor_registry_ideal_thermostat_rejects_inverted_setpoints() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Thermostat", "IdealThermostat")
            .with_param("target", ConfigValue::Text("MainHVAC".into()))
            .with_param("heating_c", ConfigValue::Float(21.0))
            .with_param("cooling_c", ConfigValue::Float(20.0));
        let err = registry
            .create(config)
            .err()
            .expect("an inverted pair must be a configuration error");
        assert!(
            err.to_string().contains("heating") && err.to_string().contains("cooling"),
            "the error names the rejected setpoints: {err}"
        );
    }

    #[test]
    fn actor_registry_ideal_thermostat_rejects_invalid_deadband_offsets() {
        let registry = ActorRegistry::new();
        for offset in [-0.1, 1.1, f64::NAN] {
            let config = ActorConfig::new("Thermostat", "IdealThermostat")
                .with_param("target", ConfigValue::Text("MainHVAC".into()))
                .with_param("deadband_offset", ConfigValue::Float(offset));
            let err = registry
                .create(config)
                .err()
                .expect("deadband_offset must be finite and within [0, 1]");
            assert!(
                err.to_string().contains("deadband_offset"),
                "the error names the invalid parameter: {err}"
            );
        }
    }

    #[test]
    fn actor_registry_ideal_thermostat_rejects_invalid_hysteresis() {
        let registry = ActorRegistry::new();
        for hysteresis_c in [-0.1, 10.1, f64::INFINITY, f64::NAN] {
            let config = ActorConfig::new("Thermostat", "IdealThermostat")
                .with_param("target", ConfigValue::Text("MainHVAC".into()))
                .with_param("hysteresis_c", ConfigValue::Float(hysteresis_c));
            let err = registry
                .create(config)
                .err()
                .expect("hysteresis_c must be finite and within the ideal thermostat's band range");
            assert!(
                err.to_string().contains("hysteresis_c"),
                "the error names the invalid parameter: {err}"
            );
        }
    }

    #[test]
    fn actor_registry_ideal_thermostat_rejects_invalid_deadband() {
        let registry = ActorRegistry::new();
        for deadband_c in [-0.1, 10.1, f64::INFINITY, f64::NAN] {
            let config = ActorConfig::new("Thermostat", "IdealThermostat")
                .with_param("target", ConfigValue::Text("MainHVAC".into()))
                .with_param("deadband_c", ConfigValue::Float(deadband_c));
            let err = registry
                .create(config)
                .err()
                .expect("deadband_c must be finite and within the ideal thermostat's band range");
            assert!(
                err.to_string().contains("deadband_c"),
                "the error names the invalid parameter: {err}"
            );
        }
        for valid in [0.0, 1.5, 10.0] {
            let config = ActorConfig::new("Thermostat", "IdealThermostat")
                .with_param("target", ConfigValue::Text("MainHVAC".into()))
                .with_param("deadband_c", ConfigValue::Float(valid));
            registry
                .create(config)
                .expect("valid ideal deadband_c values must construct");
        }
    }

    #[test]
    fn actor_registry_create_occupant() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Resident1", "Occupant");

        let actor = registry.create(config).expect("create actor");
        assert_eq!(actor.name(), "Resident1");
    }

    #[test]
    fn actor_registry_create_dr_compliance() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR1", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true));

        let actor = registry.create(config).expect("create actor");
        assert_eq!(actor.name(), "DR1");
    }

    #[test]
    fn actor_registry_create_dr_compliance_with_targets_and_actions() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR2", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param("hvac_target", ConfigValue::Text("name:MainHVAC".into()))
            .with_param(
                "hvac_action",
                ConfigValue::Text("SetpointAdjust:2.0".into()),
            )
            .with_param(
                "load_targets",
                ConfigValue::Text(
                    "end_use:plug_loads:LoadCurtailment:0.5;name:EV:PowerLimit:5000W".into(),
                ),
            );

        let mut actor = registry
            .create(config)
            .expect("create dr compliance with targets");
        assert_eq!(actor.name(), "DR2");

        // Verify registry-constructed actor exposes telemetry and produces correct
        // initial state through the Actor trait interface. Full dispatch-path
        // verification requires set_dr_level() which is on DrCompliance, not Actor;
        // the direct-construction test below (dispatch_with_targets_and_dr_level)
        // covers the dispatch logic. See Known Limitations: T-1937 (ActorFactory
        // context) would enable dwelling-level validation of registry-constructed
        // actors end-to-end.
        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "no signals expected at Normal DR level"
        );

        let telemetry = actor
            .telemetry()
            .expect("DrCompliance must expose telemetry");
        assert_eq!(
            telemetry.get("signals_count"),
            Some(0.0),
            "signals_count must be 0 after Normal DR decide with no prior dispatch state"
        );
        assert_eq!(
            telemetry.get("dr_level"),
            Some(0.0),
            "dr_level must be Normal (0.0) after construction"
        );
        assert_eq!(
            telemetry.get("dr_active"),
            Some(0.0),
            "dr_active must be 0 after construction"
        );
        assert_eq!(
            telemetry.get("targets_configured"),
            Some(3.0),
            "targets_configured must be 3 (1 HVAC + 2 load targets); \
             verifies that config parsing wired targets into the actor"
        );
    }

    #[test]
    fn actor_registry_create_dr_compliance_invalid_hvac_target_format() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR3", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param("hvac_target", ConfigValue::Text("bad_format".into()));

        let result = registry.create(config);
        assert!(
            result.is_err(),
            "registry creation should fail for invalid hvac_target format"
        );
        match &result {
            Err(HaresError::Control(msg)) => {
                assert!(
                    msg.contains("invalid dispatch target") || msg.contains("must start with"),
                    "error should describe format requirements, got: {msg}"
                );
            }
            _ => panic!("expected Control error"),
        }
    }

    #[test]
    fn actor_registry_create_dr_compliance_invalid_hvac_action_format() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR4", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param("hvac_target", ConfigValue::Text("name:HVAC".into()))
            .with_param("hvac_action", ConfigValue::Text("UnknownAction".into()));

        let result = registry.create(config);
        assert!(
            result.is_err(),
            "registry creation should fail for invalid hvac_action"
        );
        match &result {
            Err(HaresError::Control(msg)) => {
                assert!(
                    msg.contains("unknown DrAction") || msg.contains("valid actions"),
                    "error should list valid actions, got: {msg}"
                );
            }
            _ => panic!("expected Control error"),
        }
    }

    #[test]
    fn actor_registry_create_dr_compliance_invalid_load_target_format() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR5", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param(
                "load_targets",
                ConfigValue::Text("invalid:missing:parts".into()),
            );

        let result = registry.create(config);
        assert!(
            result.is_err(),
            "registry creation should fail for invalid load_targets prefix"
        );
        match &result {
            Err(HaresError::Control(msg)) => {
                assert!(
                    msg.contains("load target prefix must be 'name' or 'end_use'"),
                    "error should identify bad prefix, got: {msg}"
                );
            }
            _ => panic!("expected Control error"),
        }
    }

    #[test]
    fn actor_registry_create_dr_compliance_empty_hvac_target_name() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR6", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param("hvac_target", ConfigValue::Text("name:".into()));

        let result = registry.create(config);
        assert!(
            result.is_err(),
            "registry creation should fail for empty equipment name in hvac_target"
        );
        match &result {
            Err(HaresError::Control(msg)) => {
                assert!(
                    msg.contains("non-empty equipment name"),
                    "error should mention non-empty requirement, got: {msg}"
                );
            }
            _ => panic!("expected Control error"),
        }
    }

    #[test]
    fn actor_registry_create_dr_compliance_empty_hvac_target_end_use() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("DR7", "DrCompliance")
            .with_param("always_comply", ConfigValue::Bool(true))
            .with_param("hvac_target", ConfigValue::Text("end_use:".into()));

        let result = registry.create(config);
        assert!(
            result.is_err(),
            "registry creation should fail for empty end_use in hvac_target"
        );
        match &result {
            Err(HaresError::Control(msg)) => {
                assert!(
                    msg.contains("non-empty end-use string"),
                    "error should mention non-empty requirement, got: {msg}"
                );
            }
            _ => panic!("expected Control error"),
        }
    }

    #[test]
    fn actor_registry_create_dr_compliance_dispatch_with_targets_and_dr_level() {
        use crate::actors::DrCompliance;
        use hares_types::DRLevel;

        let mut actor = DrCompliance::new("DR8")
            .with_compliance_model(AlwaysComply)
            .with_hvac_target(DispatchTarget::ByName(Arc::from("HVAC")))
            .with_hvac_action(DrAction::off())
            .with_load_target(
                DispatchTarget::ByEndUse(EndUse::PLUG_LOADS),
                DrAction::curtail(0.5),
            );

        actor.set_dr_level(DRLevel::Critical);

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(
            requests.len(),
            2,
            "should dispatch 2 signals: 1 HVAC TurnOff + 1 plug load curtailment"
        );

        let has_hvac = requests.iter().any(|r| {
            matches!(&r.target, DispatchTarget::ByName(n) if &**n == "HVAC")
                && matches!(
                    &r.signal,
                    hares_types::ControlSignal::ModeOverride {
                        mode: hares_types::OperatingMode::Off
                    }
                )
        });
        assert!(has_hvac, "HVAC TurnOff not dispatched");

        let has_plug = requests.iter().any(|r| {
            matches!(&r.target, DispatchTarget::ByEndUse(eu) if *eu == EndUse::PLUG_LOADS)
                && matches!(
                    &r.signal,
                    hares_types::ControlSignal::LoadFraction { fraction: f }
                    if (f - 0.5).abs() < 0.01
                )
        });
        assert!(has_plug, "plug loads curtailment not dispatched");
    }

    #[test]
    fn actor_registry_create_unknown_type_returns_error() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Test", "UnknownType");

        let result = registry.create(config);
        assert!(result.is_err());
        match result {
            Err(HaresError::Control(msg)) => {
                assert!(msg.contains("unknown actor type"));
            }
            _ => panic!("expected Control error"),
        }
    }
    #[test]
    fn actor_registry_get_returns_factory() {
        let registry = ActorRegistry::new();
        assert!(registry.get("IdealThermostat").is_some());
        assert!(registry.get("UnknownType").is_none());
    }

    #[test]
    fn actor_registry_create_occupant_with_occupancy_column() {
        let registry = ActorRegistry::new();
        let occupancy_column = vec![0.0, 1.0, 0.0];
        let config = ActorConfig::new("Resident1", "Occupant")
            .with_param(
                "occupancy_column",
                ConfigValue::FloatArray(occupancy_column),
            )
            .with_param("lighting_target", ConfigValue::Text("Indoor Lights".into()));
        let mut actor = registry.create(config).expect("create occupant");
        assert_eq!(actor.name(), "Resident1");

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();

        // Step 0: presence_schedule[0] = Away (threshold 0.0 → Away)
        // + lighting target with off_when_away → ModeOverride(Off) dispatched
        actor.decide(&env, &mut requests);
        assert!(!requests.is_empty(), "step 0 (Away) should emit signals");
        let has_off = requests.iter().any(|r| {
            matches!(
                r.signal,
                hares_types::ControlSignal::ModeOverride {
                    mode: hares_types::OperatingMode::Off
                }
            )
        });
        assert!(has_off, "step 0 (Away) must emit ModeOverride Off");

        // Step 1: presence_schedule[1] = Home (transition Away→Home)
        // Factory configures off_when_away only, not on_when_home, so no signal expected
        requests.clear();
        actor.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "step 1 (Home transition, on_when_home not configured) should emit no signals"
        );

        // Step 2: presence_schedule[2] = Away (transition Home→Away)
        // off_when_away triggers again
        requests.clear();
        actor.decide(&env, &mut requests);
        assert!(
            !requests.is_empty(),
            "step 2 (Away transition) should emit signals"
        );
        let has_off_again = requests.iter().any(|r| {
            matches!(
                r.signal,
                hares_types::ControlSignal::ModeOverride {
                    mode: hares_types::OperatingMode::Off
                }
            )
        });
        assert!(
            has_off_again,
            "step 2 (Away transition) must emit ModeOverride Off"
        );

        // Telemetry: presence_changes should be 3 (Home→Away, Away→Home, Home→Away)
        let telemetry = actor.telemetry().expect("actor must have telemetry");
        let changes = telemetry.get("presence_changes").unwrap_or(0.0);
        assert!(
            (changes - 3.0).abs() < 1e-9,
            "presence_changes must be 3.0 (three transitions); got {changes}"
        );
    }

    #[test]
    fn actor_registry_create_occupant_without_occupancy_column_falls_back_to_default() {
        let registry = ActorRegistry::new();
        let config = ActorConfig::new("Resident2", "Occupant");
        let actor = registry.create(config).expect("create occupant");
        assert_eq!(actor.name(), "Resident2");
    }

    #[test]
    fn actor_registry_occupant_empty_occupancy_column_all_away() {
        let registry = ActorRegistry::new();
        let occupancy_column = vec![0.0, 0.0, 0.0];
        let config = ActorConfig::new("Resident3", "Occupant")
            .with_param(
                "occupancy_column",
                ConfigValue::FloatArray(occupancy_column),
            )
            .with_param("lighting_target", ConfigValue::Text("Lights".into()));
        let mut actor = registry.create(config).expect("create occupant");
        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();

        // All away — each step should emit ModeOverride Off
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1, "step 0 Away must emit 1 signal");

        requests.clear();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1, "step 1 Away must emit 1 signal");

        requests.clear();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1, "step 2 Away must emit 1 signal");

        let telemetry = actor.telemetry().expect("actor must have telemetry");
        let changes = telemetry.get("presence_changes").unwrap_or(0.0);
        assert!(
            (changes - 1.0).abs() < 1e-9,
            "presence_changes must be 1.0 (only default Home→Away transition); got {changes}"
        );
    }

    #[test]
    fn actor_registry_occupant_all_home_no_transitions() {
        let registry = ActorRegistry::new();
        let occupancy_column = vec![1.0, 1.0, 1.0];
        let config = ActorConfig::new("Resident4", "Occupant").with_param(
            "occupancy_column",
            ConfigValue::FloatArray(occupancy_column),
        );
        let mut actor = registry.create(config).expect("create occupant");
        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();

        actor.decide(&env, &mut requests);
        assert!(
            requests.is_empty(),
            "no signals expected when always home with no targets"
        );

        let telemetry = actor.telemetry().expect("actor must have telemetry");
        let changes = telemetry.get("presence_changes").unwrap_or(0.0);
        assert!(
            (changes - 0.0).abs() < 1e-9,
            "presence_changes must be 0.0 (no transitions); got {changes}"
        );
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    /// Every built-in's minimal valid config: the required parameters
    /// only, exactly as the factories require them.
    fn builtin_minimal_configs() -> Vec<(&'static str, ActorConfig)> {
        vec![
            (
                "IdealThermostat",
                ActorConfig::new("t", "IdealThermostat")
                    .with_param("target", ConfigValue::Text("Gas Furnace".into())),
            ),
            ("Occupant", ActorConfig::new("resident", "Occupant")),
            (
                "EvDriver",
                ActorConfig::new("driver", "EvDriver")
                    .with_param("target", ConfigValue::Text("EV1".into()))
                    .with_param("seed", ConfigValue::Float(42.0)),
            ),
            ("DrCompliance", ActorConfig::new("dr", "DrCompliance")),
            (
                "BatteryManagement",
                ActorConfig::new("bms", "BatteryManagement")
                    .with_param("target", ConfigValue::Text("BAT1".into()))
                    .with_param("steps_per_day", ConfigValue::Float(96.0)),
            ),
            (
                "SafetyMonitor",
                ActorConfig::new("monitor", "SafetyMonitor"),
            ),
        ]
    }

    /// An unknown parameter is refused naming the key, the actor type and
    /// the declared names, for every built-in: the typo keeps its default
    /// no more. RED at the defaulted base, where the same configs armed
    /// the actors with the silent defaults.
    #[test]
    fn actor_registry_refuses_an_unknown_parameter_naming_the_schema() {
        for (actor_type, config) in builtin_minimal_configs() {
            let config = config.with_param("hysteresys_c", ConfigValue::Float(2.0));
            let err = ActorRegistry::new()
                .create(config)
                .err()
                .unwrap_or_else(|| panic!("{actor_type}: the typo must be refused"));
            let message = err.to_string();
            assert!(
                message.contains("hysteresys_c") && message.contains(actor_type),
                "{actor_type}: the error names the key and the actor type: {message}"
            );
        }
    }

    /// A wrong-typed value is refused naming the parameter, the expected
    /// type and the value: the audit's exact case, a string setpoint
    /// arming no thermostat at all.
    #[test]
    fn actor_registry_refuses_a_wrong_typed_parameter() {
        let config = ActorConfig::new("t", "IdealThermostat")
            .with_param("target", ConfigValue::Text("Gas Furnace".into()))
            .with_param("heating_c", ConfigValue::Text("21".into()));
        let err = ActorRegistry::new()
            .create(config)
            .err()
            .expect("the string setpoint is refused");
        let message = err.to_string();
        assert!(
            message.contains("heating_c") && message.contains("a float") && message.contains("21"),
            "the error names the parameter, the expected type and the value: {message}"
        );
    }

    /// A required parameter's absence is refused at `create`, naming the
    /// actor and the parameter, for every declared-required pair.
    #[test]
    fn actor_registry_refuses_a_missing_required_parameter() {
        let cases: Vec<ActorConfig> = vec![
            ActorConfig::new("t", "IdealThermostat"),
            ActorConfig::new("driver", "EvDriver").with_param("seed", ConfigValue::Float(42.0)),
            ActorConfig::new("driver2", "EvDriver")
                .with_param("target", ConfigValue::Text("EV1".into())),
            ActorConfig::new("bms", "BatteryManagement")
                .with_param("steps_per_day", ConfigValue::Float(96.0)),
            ActorConfig::new("bms2", "BatteryManagement")
                .with_param("target", ConfigValue::Text("BAT1".into())),
        ];
        for config in cases {
            let actor_type = config.actor_type.clone();
            let err = ActorRegistry::new()
                .create(config)
                .err()
                .unwrap_or_else(|| panic!("{actor_type}: the missing parameter must be refused"));
            let message = err.to_string();
            assert!(
                message.contains("requires"),
                "{actor_type}: the error names the required parameter: {message}"
            );
        }
    }

    /// The EvDriver's schema declares every SI behavior parameter its
    /// factory reads (`EvDriverParams::from_registry_config`, the set
    /// docs/python.md publishes): a documented value arms the actor
    /// instead of being refused as an unknown key. RED at the schema's
    /// first cut, where the behavior set was absent.
    #[test]
    fn ev_driver_schema_covers_the_documented_si_parameters() {
        let mut config = ActorConfig::new("driver", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(42.0));
        for (name, value) in [
            ("event_day_ratio", 0.7),
            ("daily_drive_distance_mean_m", 40_000.0),
            ("fuel_economy_j_per_m", 671.08),
            ("capacity_j", 288_000_000.0),
            ("max_charge_w", 7_200.0),
            ("average_speed_m_per_s", 13.4),
            ("range_anxiety_distance_m", 32_000.0),
            ("away_charge_fraction", 0.5),
            ("away_charge_power_w", 6_600.0),
        ] {
            config = config.with_param(name, ConfigValue::Float(value));
        }
        let params = crate::actors::ev_driver::EvDriverParams::from_registry_config(&config)
            .expect("the documented SI parameters build the driver's params");
        assert_eq!(params.event_day_ratio, 0.7);
        assert_eq!(params.capacity_j, 288_000_000.0);
        assert_eq!(params.away_charge_power_w, 6_600.0);
        ActorRegistry::new()
            .create(config)
            .expect("the documented SI parameters pass the schema");
    }

    /// A schema-complete config still arms the actor: the schemas are the
    /// declared contract, not a refusal of the built-ins' own parameters.
    #[test]
    fn actor_registry_creates_every_builtin_from_its_schema() {
        for (actor_type, config) in builtin_minimal_configs() {
            let registry = ActorRegistry::new();
            registry
                .create(config)
                .unwrap_or_else(|err| panic!("{actor_type}: the minimal config must arm: {err}"));
        }
    }
}
