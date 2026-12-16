//! Dwelling orchestrator: integrates environment, equipment, solvers, and output.

mod autosize;
pub mod blueprint;
mod bus_topology;
mod checkpointing;
pub use checkpointing::PreparedDwellingRestore;
pub(crate) mod conversions;
mod dispatcher;
mod envelope_lut;
mod loop_allocator;
mod premise_zip;
mod recording;
mod roster;
mod solver_builder;
mod step_pipeline;
mod synthetic;
#[cfg(test)]
mod testing;
mod warmup;
mod warnings;

pub use warnings::{WarningLog, WarningLogSnapshot};

pub use premise_zip::PremiseZip;

use dispatcher::{ACTOR_DISPATCH_BOUND, ControlDispatcher, EndUseReach, addressed_by_end_use};
#[cfg(feature = "profiling")]
use step_pipeline::ProfilePhase;
use step_pipeline::StepPipeline;
use warmup::WarmupRunner;

pub use blueprint::SiteOffsetResolution;
pub use blueprint::site_offset;
pub use blueprint::site_offset_cached_with_diagnostics;
pub use blueprint::site_offset_from_inputs;
pub use blueprint::{CustomEquipmentFactory, DwellingBlueprint, DwellingBlueprintBuilder};
pub use conversions::{building_to_zone_inputs, stage_rank};
pub use envelope_lut::{
    BoundaryConversion, building_to_boundary_inputs, convert_building_boundaries,
};

/// The repo's shipped `defaults/` tree, carried inside the Python package
/// at `python/hares/defaults/` (the packaged copy the wheel ships and the
/// one directory test and synthetic setups load a defaults store from:
/// the single helper). A setup whose dwelling needs the shipped defaults
/// names this path, never a missing or working-directory-relative file.
pub fn shipped_defaults_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults")
}

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;
#[cfg(feature = "profiling")]
use std::time::Instant;

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDateTime, Timelike};
use hares_control::{DispatchRequest, DispatchTarget, PriceSignal, PriorityTier};
#[cfg(any(debug_assertions, feature = "observe_detailed"))]
use hares_envelope::EnvelopeDiagnostics;
use hares_envelope::{
    ElectricalSolver, FluidSolver, FluidSolverConfig, HumiditySolver, ThermalSolver,
};
use hares_equipment::{
    ActorSeed, BatteryLutType, BypassDownstreamLoad, ConfigPayload, Equipment, EquipmentConfig,
    EquipmentRegistry, EquipmentSiteExportAllowances, OcvTable, RegularGridInterpolator,
    SetpointReconciliation, UNegTable,
};
use hares_input::{
    Building, DefaultsSource, Destination, InputSource, PvPanelDefaults, SetpointSource,
    SimulationConfig, WeatherInput,
};
use hares_output::DEFAULT_SETPOINT_DEADBAND_C;
use hares_output::callback::{BatchCallback, CallbackAttachment};
#[cfg(test)]
use hares_output::{
    COMPRESSOR_POWER_KW_SUFFIX, DEFROST_STATE_SUFFIX, ELECTRIC_POWER_SUFFIX,
    EV_CHARGING_LEVEL_SUFFIX, EV_CONNECTION_STATE_SUFFIX, MIN_OFF_TIME_SUFFIX, MIN_ON_TIME_SUFFIX,
    PV_DC_POWER_SUFFIX, PV_IRRADIANCE_SUFFIX, RETURN_TEMP_SUFFIX, SPEED_SUFFIX,
    SUPPLY_AIR_TEMP_SUFFIX, SUPPLY_TEMP_SUFFIX, end_use_electric_power_column,
};
use hares_output::{MetricsCalculator, StreamingRecorder};

use hares_physics::constants::{
    OCCUPANT_CONVECTIVE_FRACTION, OCCUPANT_LATENT_GAIN_W, OCCUPANT_RADIATIVE_FRACTION,
    OCCUPANT_SENSIBLE_GAIN_W, SECONDS_PER_HOUR,
};
use hares_physics::pv_sizing::RoofInfo;
use hares_tariff::{BillingPeriodSummary, TariffEvaluator};
#[cfg(test)]
use hares_types::ElectricPower;
use hares_types::rng::RngStream;
use hares_types::{
    ALL_FUEL_TYPES, BmsMode, BusId, ChargingStrategy, ControlSignal, DomainSolver,
    ElectricalService, ElectricalSummary, EndUse, EnvironmentState, EquipmentId, ExecutionStage,
    GridState, HaresError, HealthEvent, OperatingMode, PortContribution, PortDeclaration,
    PortSlots, ScheduleSource, ThermalAccumulator, ThermalCategory, Warning, ZoneId, ZoneMap,
    ZoneRole, ZoneState, telemetry_keys as tk, validate_core_contract,
};
use hares_types::{
    ControlCapabilities, CoreOutput, validate_port_core_electrical_consistency,
    validate_port_core_thermal_consistency,
};
#[cfg(test)]
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use serde_json::{Map, Value};

use crate::actors::{
    BatteryManagementActor, BmsParams, EvDriverActor, EvDriverParams, SolverFeedbackActor,
};
use crate::derive_dwelling_rng_scenario;
use crate::environment::EnvironmentInitOptions;
#[cfg(feature = "profiling")]
use crate::health::{ActorTiming, ActorTimings};
use crate::health::{RejectionGate, RunHealth};
use crate::invariants::InvariantChecker;
use crate::invariants::check_basement_lighting_foundation;
use crate::observation::{
    ObservationKind, ObservationPlan, ObservationSource, ObservationSurface, SetpointSide,
    fractional_hour,
};
use crate::result::{
    BuildInfo, EquipmentProvenance, Provenance, ReportOutput, ReportResult, RunMetrics, RunResult,
    ScriptRecord, TariffRecord,
};
use crate::rng::SeededStream;
use crate::rng::{advance_dwelling_rng, derive_sub_rng, ev_driver_stream};
use crate::scheduler::{ExecutionPhase, StepScheduler};
use crate::telemetry::{BusTelemetry, DwellingTelemetry, ObservationWarnOnce};
use crate::{Actor, ActorInterest, EnvironmentManager, SimClock};

#[cfg(feature = "observe")]
use crate::diagnostics::DiagnosticAccumulator;
#[cfg(all(feature = "observe", debug_assertions))]
use crate::observer::MoistureZoneInvariant;
#[cfg(feature = "observe")]
use crate::observer::{
    DispatchedSignal, MoistureInvariantCapture, ObserverBuffer, SameTierConflict, StepSnapshot,
};
#[cfg(feature = "observe")]
use crate::observer_capture;
use roster::{RosterCaches, is_live_telemetry_name};

use conversions::{
    apply_humidity_update_to_zones, apply_thermal_update_to_zones, chrono_to_std_duration,
    merged_equipment_config, required_datetime, required_duration, required_path,
    validate_equipment_override_keys, validate_wildcard_override,
};
#[cfg(test)]
use hares_output::recording::{
    build_output_column_index, build_output_row_bindings, enrich_schema_with_telemetry_units,
};
#[cfg(any(feature = "profiling", test))]
use hares_types::alloc_count::thread_allocations;
use recording::StepRecordInputs;
use solver_builder::build_default_solvers;
#[cfg(feature = "profiling")]
use synthetic::current_process_hwm_kb;
use synthetic::{
    SyntheticTomlConfig, build_synthetic_building, build_synthetic_schedule,
    build_synthetic_weather, synthetic_natural_ventilation_control,
};

/// The admitted grid-frequency override band, in Hz.
///
/// The band spans both nominal frequencies' governing event ranges with
/// transient headroom: a 60 Hz system's under-frequency load-shedding band
/// (57.0 to 60.5 Hz) and a 50 Hz system's (47.5 to 52.0 Hz) sit well
/// inside [40, 80] Hz, and the band still rejects the unit-mixup and
/// corruption classes (zero, negative, a 10x slip, NaN, infinity) the
/// voltage override's validation rejects. Anything outside is not a grid
/// frequency a premise simulation should be fed; the setter refuses it
/// naming the band, and the HELICS boundary counts it and never applies
/// it.
const GRID_FREQUENCY_HZ_MIN: f64 = 40.0;
const GRID_FREQUENCY_HZ_MAX: f64 = 80.0;

/// The accepted grid-voltage override band, shared by `set_grid_voltage`
/// and [`crate::checkpoint::FleetDwellingRuntimeState::validate`]: exactly
/// `0.0` (a utility outage) or a finite per-unit voltage in `[0.5, 1.5]`,
/// the band the HELICS voltage contract admits.
pub(crate) fn valid_grid_voltage_override(voltage_pu: f64) -> bool {
    voltage_pu == 0.0 || (voltage_pu.is_finite() && (0.5..=1.5).contains(&voltage_pu))
}

/// The accepted grid-frequency override band, shared by `set_frequency`
/// and [`crate::checkpoint::FleetDwellingRuntimeState::validate`]: a finite
/// value in `[40, 80]` Hz.
pub(crate) fn valid_grid_frequency_override(frequency_hz: f64) -> bool {
    frequency_hz.is_finite()
        && (GRID_FREQUENCY_HZ_MIN..=GRID_FREQUENCY_HZ_MAX).contains(&frequency_hz)
}

/// Bus voltage [pu] formed by an island-capable source during a utility
/// outage. The minimal islanding model assumes the grid-forming source
/// regulates the bus at nominal; no island power-flow or droop physics is
/// modeled (see `GridState::island_bus_voltage_pu`).
const ISLAND_BUS_NOMINAL_VOLTAGE_PU: f64 = 1.0;

/// Unserved-load threshold [W] above which islanded operation emits a
/// scenario-signal warning. 50 W sits above numerical residue and standby
/// noise but below any real appliance draw.
const ISLAND_UNSERVED_WARN_THRESHOLD_W: f64 = 50.0;

/// Minimum timestep resolution at which PV re-evaluation and BMS staleness
/// diagnostics have meaningful impact.  5 min matches the EnergyPlus minimum
/// `TimeStep` for sub-hourly simulation.
const PV_RE_EVAL_MIN_STEP_SECS: f64 = 300.0;

/// The identity a spec's random stream is keyed by: its HPXML
/// SystemIdentifier id, else the instance name its caller gave it, else its
/// class name. Two event loads with the same identity are rejected at
/// assembly rather than told apart by their order.
fn rng_identity(spec: &hares_input::EquipmentSpec) -> String {
    spec.system_id
        .as_ref()
        .or(spec.instance_name.as_ref())
        .unwrap_or(&spec.name)
        .clone()
}

fn create_equipment_from_config(
    registry: &EquipmentRegistry,
    config: EquipmentConfig,
) -> Result<Box<dyn Equipment>> {
    let name = config.name.clone();
    let ochre_class = config.ochre_class.clone();
    registry.create(&ochre_class, config).map_err(|err| {
        HaresError::Equipment(format!(
            "equipment '{}' (class '{}') create failed: {err}",
            name, ochre_class,
        ))
    })
}

/// Initialize one assembled equipment item with the dwelling's resolved
/// electrical service.
///
/// The service is handed over immediately before [`Equipment::init`] (the
/// order is the contract: an equipment that reads it during initialization
/// must see it), and it is resolved once from the simulation config's grid
/// service and shared by every item. The service never reaches the shared
/// grid state: it is a per-equipment input, not a runtime field.
fn initialize_equipment(
    eq: &mut dyn Equipment,
    service: ElectricalService,
    config: &EquipmentConfig,
    env: &EnvironmentState,
) -> Result<()> {
    eq.set_electrical_service(service);
    eq.init(config, env)?;
    // Every equipment that declares an electrical port must stamp the
    // configured bus onto it (see `stamp_electrical_bus`): a forgotten
    // stamp would silently wire the equipment to the main bus and gate it
    // on the wrong voltage. Development builds catch the omission here
    // rather than at a step that gates on the wrong bus.
    debug_assert!(
        !eq.ports()
            .iter()
            .any(|decl| decl.port_type == hares_types::PortType::Electrical)
            || eq.electrical_bus_id() == config.electrical_bus_id,
        "equipment '{}' declares an electrical port on {} but its config wires it to {}: \
         init did not stamp the configured bus",
        config.name,
        eq.electrical_bus_id(),
        config.electrical_bus_id,
    );
    Ok(())
}

/// The zone-to-role map for equipment auto-routing: semantic roles
/// (Indoor, Garage, Basement, etc.) to concrete `ZoneId`s derived from the
/// building's sorted zone list. The last zone of a role wins, the same rule
/// `hares_input`'s `appliance_site` resolves an appliance's zone by, so the
/// two never name different zones for one role.
fn zone_role_map(building: &hares_input::Building) -> ZoneMap {
    let mut map = ZoneMap::new();
    for (idx, zone) in building.zones.iter().enumerate() {
        let id = ZoneId(u16::try_from(idx + 1).unwrap_or(u16::MAX));
        match &zone.zone_type {
            hares_input::hpxml::ZoneType::Conditioned => {
                map.insert(ZoneRole::Indoor, id);
            }
            hares_input::hpxml::ZoneType::Garage => {
                map.insert(ZoneRole::Garage, id);
            }
            hares_input::hpxml::ZoneType::Foundation => {
                map.insert(ZoneRole::Basement, id);
                map.insert(ZoneRole::Crawlspace, id);
            }
            hares_input::hpxml::ZoneType::Attic => {
                map.insert(ZoneRole::Attic, id);
            }
            // Not modelled thermal zones, intentionally excluded from ZoneMap.
            hares_input::hpxml::ZoneType::Outdoor
            | hares_input::hpxml::ZoneType::Ground
            | hares_input::hpxml::ZoneType::Adjacent => {}
            hares_input::hpxml::ZoneType::Other(_) => {}
        }
    }
    // A conditioned foundation merged into the conditioned space (a
    // finished basement) has no zone of its own: its role is served by
    // the conditioned zone, so equipment and loads named for it
    // ("Basement Lighting", an HPWH's location) route there. OS-HPXML
    // merges every conditioned location into the one conditioned space
    // (geometry.rb `create_or_get_space`, 1704-1716).
    if building.conditioned_foundation_merged
        && let Some(indoor) = map.get(ZoneRole::Indoor)
    {
        map.insert(ZoneRole::Basement, indoor);
        map.insert(ZoneRole::Crawlspace, indoor);
    }
    map
}

/// The initialization config a host equipment receives: its own descriptor
/// identity, the dwelling's building id, its declared electrical bus, and
/// (for an equipment that draws from one) a stable random stream keyed on
/// its name. The zone map is the building's zone-role resolution, so the
/// equipment's initialization sees the same zone routing a built-in does.
fn host_equipment_config(
    eq: &dyn Equipment,
    zone_map: ZoneMap,
    bldg_id: i64,
    rng_seed: [u8; 32],
) -> EquipmentConfig {
    let desc = eq.descriptor();
    let mut config = EquipmentConfig::with_payload(
        desc.name.clone(),
        desc.equipment_type.to_string(),
        ConfigPayload::default(),
    );
    config.zone_map = Some(zone_map);
    config.bldg_id = bldg_id;
    config.electrical_bus_id = eq.electrical_bus_id();
    if eq.uses_rng_stream() {
        config.rng_stream = Some(RngStream::event_load(rng_seed, &desc.name));
    }
    config
}

/// Checks an equipment's pending error immediately after a non-`Result`
/// trait hook (`prepare_control`, `update_control`, or
/// `reset_stochastic_state`): a host equipment that failed inside one
/// recorded it here, so the engine latches the run's end and returns before
/// any unrelated work follows. A free function rather than a `Dwelling`
/// method so a caller holding a borrow of one roster field can still latch
/// `terminal_error`, which is a disjoint field.
fn check_pending_host_error(
    eq: &mut dyn Equipment,
    terminal: &mut Option<HaresError>,
) -> Result<()> {
    let Some(err) = eq.take_pending_error() else {
        return Ok(());
    };
    *terminal = Some(err.clone());
    Err(err)
}

/// Rejects a host equipment whose name keys a reserved random stream or one
/// already assigned to the live roster. `replace_name` exempts only the
/// evictee, so replacing a stochastic equipment in kind keeps its stream.
fn ensure_host_rng_stream_free(
    eq: &dyn Equipment,
    existing: &[Box<dyn Equipment>],
    replace_name: Option<&str>,
    rng_seed: [u8; 32],
) -> Result<()> {
    if !eq.uses_rng_stream() {
        return Ok(());
    }
    let name = &eq.descriptor().name;
    if name.starts_with(hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX)
        || name == hares_types::rng::SCENARIO_SAMPLER_IDENTITY
    {
        return Err(HaresError::Dwelling(format!(
            "host equipment '{name}' carries a reserved stream identity: the \
             schedule diversity's and the scenario sampler's identities are \
             theirs alone; give the equipment a different name"
        )));
    }
    let stream = RngStream::event_load(rng_seed, name);
    if let Some(other) = existing.iter().find(|other| {
        replace_name.is_none_or(|replaced| other.descriptor().name != replaced)
            && other
                .rng_stream_state()
                .is_some_and(|state| state.seed == stream.seed && state.stream == stream.stream)
    }) {
        return Err(HaresError::Dwelling(format!(
            "host equipment '{name}' and equipment '{}' map to the same random \
             stream; give each a unique random-stream identity",
            other.descriptor().name
        )));
    }
    Ok(())
}

/// Initializes one host equipment: builds its config, hands over the resolved
/// electrical service immediately before `init`, and runs `init`. The assembly
/// and the direct add/replace seam share this, so both observe the same
/// identity, config, and service contract.
fn initialize_host_equipment(
    eq: &mut dyn Equipment,
    zone_map: ZoneMap,
    bldg_id: i64,
    rng_seed: [u8; 32],
    service: ElectricalService,
    env: &EnvironmentState,
) -> Result<()> {
    let config = host_equipment_config(eq, zone_map, bldg_id, rng_seed);
    initialize_equipment(eq, service, &config, env)
}

/// Entrance-1 unassigned-id rejection, diagnosing *why* the sentinel
/// `EquipmentId(0)` reached the door: the constitution's loud-errors rule
/// requires the error to name the field, the value received, and the
/// expected form — "its config channel did not deliver one" is true only
/// for the absent case, and misdirects a user who wrote a malformed value
/// (or an explicit 0) to delete the field instead of correcting it.
/// Re-uses the assignment pass's classifier
/// (`hares_input::hpxml::equipment::explicit_equipment_id`) so the diagnosis
/// and the pass's leave-untouched decision can never disagree.
fn unassigned_equipment_id_rejection(spec: &hares_input::EquipmentSpec, name: &str) -> HaresError {
    use hares_input::hpxml::equipment::{ExplicitEquipmentId, explicit_equipment_id};
    let prefix = format!(
        "equipment '{name}' has an unassigned equipment id (0): ids are \
         assigned by the dwelling assembly and are not configurable; "
    );
    match explicit_equipment_id(spec) {
        ExplicitEquipmentId::Malformed(value) => HaresError::Equipment(format!(
            "{prefix}its config channel delivered a malformed equipment_id \
             ({value}) — equipment_id must be a non-negative integer within \
             u32 range; correct or remove the field"
        )),
        ExplicitEquipmentId::Valid(0) => HaresError::Equipment(format!(
            "{prefix}its config channel explicitly delivered the unassigned \
             sentinel equipment_id 0; remove the field"
        )),
        ExplicitEquipmentId::Valid(delivered) => HaresError::Equipment(format!(
            "{prefix}its config channel delivered equipment_id {delivered} but \
             its constructor did not apply it — the equipment's `Equipment` \
             implementation ignores the identity config channel"
        )),
        ExplicitEquipmentId::Absent => {
            HaresError::Equipment(format!("{prefix}its config channel did not deliver one"))
        }
    }
}

/// Core result type for dwelling operations.
pub type Result<T> = std::result::Result<T, HaresError>;

/// Stable config contract between fleet runners and a single dwelling orchestrator.
///
/// The config serializes: a dwelling's pickle carries the config the
/// dwelling rebuilds from (the checkpoint deliberately does not: the
/// restore is always over a dwelling rebuilt from the caller's current
/// inputs, and the pickle's rebuild is that same path).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DwellingConfig {
    /// The dwelling's HPXML document: a path, or in-memory content.
    pub hpxml: InputSource,
    /// The dwelling's schedule source. `None` requests a schedule generated
    /// from the default profiles; `Some(source)` requests the CSV at the
    /// path or in memory. A set source that cannot be read is a
    /// construction error naming it: a mistyped path must never silently
    /// run on a generated schedule's different occupancy and loads.
    pub schedule: Option<InputSource>,
    /// The dwelling's weather file: a path (format detected from the file)
    /// or in-memory content with the format given.
    pub weather: WeatherInput,
    /// The defaults tree: a required directory plus per-file replacements.
    /// The default schedule profiles load from it; an equipment with no
    /// schedule column and no HPXML schedule fractions takes its default
    /// profile from there, and a missing or unreadable tree is a
    /// construction error naming the path. No caller falls back to a
    /// working-directory guess.
    pub defaults: DefaultsSource,
    /// The run's settings: everything the config carries but its inputs.
    pub settings: DwellingSettings,
}

/// The dwelling's settings: [`DwellingConfig`] less its four input
/// sources. Two configs whose settings agree and whose inputs are the same
/// files or the same content build the same dwelling.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DwellingSettings {
    pub sim_config: SimulationConfig,
    pub overrides: Option<serde_json::Value>,
    pub bldg_id: i64,
    /// HPXML data-quality patches from external metadata (e.g. ResStock).
    /// Fields supplement or correct HPXML-parsed data when the source
    /// document contains missing or invalid values.
    /// `None` for direct HPXML use where no external metadata is available.
    pub patches: Option<hares_input::HpxmlDataPatches>,
}

/// The dwelling keys as the input schema publishes them: the fields a
/// caller supplies to build one dwelling, its inputs and settings
/// together.
impl hares_types::DescribeFields for DwellingConfig {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldSchema, ValueType};
        vec![
            FieldSchema {
                name: "hpxml".to_string(),
                value_type: ValueType::String,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the dwelling's HPXML document: a path, or content text or bytes".to_string(),
                ),
            },
            FieldSchema {
                name: "schedule".to_string(),
                value_type: ValueType::String,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the schedule CSV: a path or content; None requests the schedule generated \
                     from the default profiles"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "weather".to_string(),
                value_type: ValueType::String,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the weather file: a path (the format detected) or content with its format"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "defaults".to_string(),
                value_type: ValueType::String,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the defaults tree: a directory, with optional per-file replacements"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "settings".to_string(),
                value_type: ValueType::Object,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the dwelling's settings: the sim config, the overrides, the building id, \
                     the warm-up duration and the HPXML patches"
                        .to_string(),
                ),
            },
        ]
    }
}

/// The settings' fields as the input schema publishes them.
impl hares_types::DescribeFields for DwellingSettings {
    fn fields() -> Vec<hares_types::FieldSchema> {
        use hares_types::{FieldSchema, ValueType};
        vec![
            FieldSchema {
                name: "sim_config".to_string(),
                value_type: ValueType::Object,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some("the run's SimulationConfig".to_string()),
            },
            FieldSchema {
                name: "overrides".to_string(),
                value_type: ValueType::Object,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the override map keyed by the wildcard ('all' or '*'), an equipment \
                     class or assembled instance name, or a reserved 'envelope' or \
                     'natural_ventilation' key; equipment layers apply in the order \
                     wildcard < class < instance, and every entry's fields come from the \
                     input schema's override_classes entry for that key"
                        .to_string(),
                ),
            },
            FieldSchema {
                name: "bldg_id".to_string(),
                value_type: ValueType::Integer,
                unit: None,
                default: serde_json::json!(0),
                bounds: None,
                description: Some("the building id the RNG streams derive from".to_string()),
            },
            FieldSchema {
                name: "patches".to_string(),
                value_type: ValueType::Object,
                unit: None,
                default: serde_json::Value::Null,
                bounds: None,
                description: Some(
                    "the HPXML data-quality patches (number_of_bedrooms), from external \
                     metadata"
                        .to_string(),
                ),
            },
        ]
    }
}

impl DwellingSettings {
    /// The settings of a config whose inputs are the four sources the
    /// caller parsed: every non-input field moves. The warm-up lives on
    /// the sim config's `warmup` field.
    #[must_use]
    pub fn new(
        sim_config: SimulationConfig,
        overrides: Option<serde_json::Value>,
        bldg_id: i64,
        patches: Option<hares_input::HpxmlDataPatches>,
    ) -> Self {
        Self {
            sim_config,
            overrides,
            bldg_id,
            patches,
        }
    }

    /// Insert a validated natural-ventilation override into this settings'
    /// override map under [`hares_input::NATURAL_VENTILATION_OVERRIDE_KEY`].
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] when the key is already present (a caller
    /// must not silently overwrite a declared policy), the override map is
    /// not an object, or the config does not serialize.
    pub fn with_natural_ventilation(
        mut self,
        config: &hares_input::NaturalVentilationControlConfig,
    ) -> Result<Self> {
        self.set_natural_ventilation_override(Some(config))?;
        Ok(self)
    }

    /// Insert (or clear, with `None`) the natural-ventilation override in
    /// place. The single insertion mechanism shared by
    /// [`Self::with_natural_ventilation`] and
    /// `DwellingBlueprintBuilder::set_natural_ventilation`.
    pub(crate) fn set_natural_ventilation_override(
        &mut self,
        config: Option<&hares_input::NaturalVentilationControlConfig>,
    ) -> Result<()> {
        // Build the new map without taking the old one: a rejected edit must
        // leave the caller's existing overrides intact.
        let mut root = match self.overrides.as_ref() {
            Some(serde_json::Value::Object(map)) => map.clone(),
            Some(other) => {
                return Err(HaresError::Dwelling(format!(
                    "the override map must be an object to set the '{}' override, got {other}",
                    hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
                )));
            }
            None => serde_json::Map::new(),
        };
        match config {
            Some(config) => {
                let value = serde_json::to_value(config).map_err(|err| {
                    HaresError::Dwelling(format!(
                        "the '{}' override does not serialize: {err}",
                        hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
                    ))
                })?;
                if root.contains_key(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY) {
                    return Err(HaresError::Dwelling(format!(
                        "the '{}' override is already set on these settings",
                        hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
                    )));
                }
                root.insert(
                    hares_input::NATURAL_VENTILATION_OVERRIDE_KEY.to_string(),
                    value,
                );
            }
            None => {
                root.remove(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY);
            }
        }
        // Clearing the last key returns the map to its canonical absent
        // state, so a settings that never carried an override stays
        // `None` and an old export round-trips bitwise.
        self.overrides = if root.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(root))
        };
        Ok(())
    }

    /// The generated-schedule span these settings request: the sim
    /// config's start, duration and step. One derivation, shared by the
    /// config path's schedule generation and the calibration surface's
    /// per-period regeneration.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when the step does not fit a positive duration.
    pub fn schedule_generation(&self) -> Result<hares_input::ScheduleGeneration> {
        Ok(hares_input::ScheduleGeneration {
            start: self.sim_config.start_time,
            duration: self.sim_config.duration,
            interval: conversions::chrono_to_std_duration(self.sim_config.time_res)?,
        })
    }
}

/// Wall-clock breakdown of one dwelling's `run_timestep` work, behind the
/// `profiling` feature. The eleven phase fields partition every completed
/// step exactly: each phase is the sum of spans closed by `Instant::now()`
/// readings taken at the step's phase boundaries, so their sum equals
/// `step_total` (no residual). Like every field, they accumulate over the
/// run's steps. `memory_high_water_kb` is the one exception: it is read
/// from the process once, when `profiling_summary()` is called, so the
/// per-step work pays for no `/proc` reads. The hot-path allocation fields
/// are `None` unless the binary installed the workspace's counting
/// allocator. `per_actor` is not a twelfth phase: it is the run-total
/// breakdown *within* the `actors` phase, one entry per registered actor
/// in registration order, whose totals sum to that phase exactly because
/// each entry's span is the same phase-clock difference the phase gets.
#[cfg(feature = "profiling")]
#[derive(Debug, Clone, Default)]
pub struct DwellingProfilingSummary {
    pub environment: StdDuration,
    pub control: StdDuration,
    pub ideal_capacity: StdDuration,
    pub actors: StdDuration,
    pub dispatch: StdDuration,
    pub equipment: StdDuration,
    pub envelope: StdDuration,
    pub invariants: StdDuration,
    pub state_snapshot: StdDuration,
    pub output: StdDuration,
    pub accounting: StdDuration,
    pub step_total: StdDuration,
    /// The process's peak resident set size in KiB, read once when
    /// `profiling_summary()` is called. `None` off Linux, or when the read
    /// or parse fails there: never a zero that would read as a measurement.
    pub memory_high_water_kb: Option<u64>,
    /// Sum over the run's steps of the hot path's per-step allocation
    /// deltas, counted on the stepping thread. `None` when the binary did
    /// not install `hares_types::alloc_count::CountingAllocator`.
    pub hot_path_allocations: Option<u64>,
    /// Steps whose hot path allocated at least once. `None` when the
    /// binary did not install `hares_types::alloc_count::CountingAllocator`.
    pub hot_path_alloc_violations: Option<u64>,
    /// Per-actor totals over the run (`health::ActorTiming`): one entry per
    /// registered actor in registration order, filled from the dwelling's
    /// `ActorTimings` store when `profiling_summary()` is called.
    pub per_actor: Vec<ActorTiming>,
    /// The run's finalisation time: the billing finalisation and every
    /// recorder's flush, close and publish, timed once around the first
    /// finalising call, outside `step_total`. `None` until that call has
    /// run, so a summary taken mid-run never shows a zero that reads as a
    /// measurement; a later finalising call leaves the first call's
    /// measurement.
    pub finish: Option<StdDuration>,
}

#[cfg(feature = "profiling")]
impl DwellingProfilingSummary {
    /// Adds one closed span to its phase. A phase may be closed more than
    /// once per step; its spans are summed.
    fn add_span(&mut self, phase: ProfilePhase, span: StdDuration) {
        let field = match phase {
            ProfilePhase::Environment => &mut self.environment,
            ProfilePhase::Control => &mut self.control,
            ProfilePhase::IdealCapacity => &mut self.ideal_capacity,
            ProfilePhase::Actors => &mut self.actors,
            ProfilePhase::Dispatch => &mut self.dispatch,
            ProfilePhase::Equipment => &mut self.equipment,
            ProfilePhase::Envelope => &mut self.envelope,
            ProfilePhase::Invariants => &mut self.invariants,
            ProfilePhase::StateSnapshot => &mut self.state_snapshot,
            ProfilePhase::Output => &mut self.output,
            ProfilePhase::Accounting => &mut self.accounting,
        };
        *field += span;
    }
}

/// Total combustion input across every fuel the output schema's historical
/// gas meters carry. Electric port contributions use the electric total.
fn total_combustion_fuel_w(ports: &PortSlots) -> f64 {
    ALL_FUEL_TYPES
        .iter()
        .copied()
        .filter(|fuel| hares_output::fuel_reports_gas_power_column(*fuel))
        .map(|fuel| ports.fuel.get(fuel))
        .sum()
}

/// Single-step observable output.
///
/// A caller that steps in a loop reuses one result and lets the step
/// write it in place (`run_timestep_into`), so the loop's steady state
/// allocates nothing for it; `step()` returns a fresh value per call.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepResult {
    /// The step row's own time: the naive local wall clock at the step's
    /// interval start, the value the output frame's `Time` column carries
    /// (a `Timestamp(Millisecond, None)` of these wall-clock
    /// milliseconds). The site's standard-time UTC offset, the output
    /// schema metadata's `hares:utc_offset_s`, recovers the instant.
    pub timestamp: NaiveDateTime,
    pub net_electric_power_w: f64,
    pub zone_temperatures_c: Vec<(ZoneId, f64)>,
    /// Thermal energy delivered to the zone by HVAC heating equipment (W, positive).
    pub hvac_heating_w: f64,
    /// Thermal energy removed from the zone by HVAC cooling equipment (W, positive = heat removed).
    pub hvac_cooling_w: f64,
    /// Total combustion fuel consumption across all equipment (W), carried
    /// by the public API's historical gas channel.
    pub gas_power_w: f64,
}

fn compute_equipment_execution_order(equipment: &[&dyn Equipment]) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..equipment.len()).collect();
    indices.sort_by_key(|&idx| stage_rank(equipment[idx].descriptor().stage));
    indices
}

fn compute_equipment_dispatch_targets(equipment: &[&dyn Equipment]) -> Vec<DispatchTarget> {
    equipment
        .iter()
        .map(|eq| DispatchTarget::ByName(Arc::from(eq.descriptor().name.as_str())))
        .collect()
}

/// What actors read about each equipment when they check a roster change
/// and when their bindings resolve.
fn actor_equipment<'a>(equipment: &[&'a dyn Equipment]) -> Vec<crate::ActorEquipment<'a>> {
    equipment
        .iter()
        .map(|eq| crate::ActorEquipment {
            descriptor: eq.descriptor(),
            electrical_bus_id: eq.electrical_bus_id(),
            backed_buses: eq.backed_buses(),
            bypass_mode: eq.bypass_mode(),
            thermostat_axes: eq.thermostat_axes(),
            pack_preconditioning: eq.pack_preconditioning(),
        })
        .collect()
}

/// A spec that owns a PV array: a standalone `PV` panel or a hybrid
/// `Battery`'s nested `dc_pv` block. Assembly's three passes (surface
/// registration, roof attachment, roof shading) read one owner's DC-side
/// config through the shared [`hares_equipment::PvHarvestSpec`], so a hybrid
/// assembles exactly as standalone PV does.
enum PvOwnerConfig {
    /// A standalone `PV` panel's top-level config.
    Standalone(Box<hares_equipment::PvConfig>),
    /// A hybrid battery's nested DC array config.
    Hybrid(Box<hares_equipment::DcPvConfig>),
}

impl PvOwnerConfig {
    /// The borrowed DC-side config view the three passes share.
    fn harvest_spec(&self) -> hares_equipment::PvHarvestSpec<'_> {
        match self {
            Self::Standalone(config) => config.as_harvest_spec(),
            Self::Hybrid(config) => config.as_harvest_spec(),
        }
    }

    /// The roof boundary this owner's array is bound to, if any.
    fn attached_boundary_id(&self) -> Option<u32> {
        match self {
            Self::Standalone(config) => config.attached_boundary_id,
            Self::Hybrid(config) => config.attached_boundary_id,
        }
    }

    /// Whether the owner is a multi-array system. A multi-array system's
    /// arrays carry their own attachments and are never auto-attached.
    fn is_multi_array(&self) -> bool {
        match self {
            Self::Standalone(config) => config.arrays.is_some(),
            Self::Hybrid(config) => config.arrays.is_some(),
        }
    }

    /// The typed-config JSON path the roof attachment lands on: the
    /// top-level `attached_boundary_id` for standalone PV, the nested
    /// `dc_pv.attached_boundary_id` for a hybrid battery.
    fn attachment_path(&self) -> &'static [&'static str] {
        match self {
            Self::Standalone(_) => &[],
            Self::Hybrid(_) => &["dc_pv"],
        }
    }

    /// The owner as diagnostics name it, naming the equipment and, for a
    /// hybrid, the nested block its array lives in.
    fn describe(&self, name: &str) -> String {
        match self {
            Self::Standalone(_) => format!("PV '{name}'"),
            Self::Hybrid(_) => format!("Battery '{name}' dc_pv"),
        }
    }
}

/// Resolve a spec's PV-owning config, if it has one: the standalone `PV`
/// class, or a `Battery` whose merged config carries a `dc_pv` block. The
/// merged config is the same one equipment construction and `init` read, so
/// the surfaces, attachments and shading assembly registers cannot diverge
/// from what the equipment initialises from.
fn resolve_pv_owner(
    spec: &hares_input::EquipmentSpec,
    overrides: &Value,
) -> Result<Option<PvOwnerConfig>> {
    match spec.name.as_str() {
        "PV" => Ok(Some(PvOwnerConfig::Standalone(Box::new(
            conversions::merged_equipment_config(spec, overrides)?
                .require_typed::<hares_equipment::PvConfig>("PV")?,
        )))),
        "Battery" => {
            let config = conversions::merged_equipment_config(spec, overrides)?
                .require_typed::<hares_equipment::BatteryConfig>("Battery")?;
            Ok(config
                .dc_pv
                .map(|dc_pv| PvOwnerConfig::Hybrid(Box::new(dc_pv))))
        }
        _ => Ok(None),
    }
}

/// The owner name a spec's surfaces, attachments and warnings name: its
/// instance name when it has one, else its class name.
fn pv_owner_name(spec: &hares_input::EquipmentSpec) -> &str {
    spec.effective_instance_name()
}

/// Register each PV owner's irradiance orientations as environment surfaces
/// so Perez irradiance is computed for them. PV orientations use quantised
/// surface IDs that differ from the sequential envelope boundary IDs; a
/// bifacial array's opposite-facing rear surface is registered beside its
/// front so the harvest reads a real irradiance row for every surface.
fn register_pv_surfaces(
    specs: &[hares_input::EquipmentSpec],
    env: &mut EnvironmentManager,
    overrides: &Value,
) -> Result<()> {
    for spec in specs {
        let Some(owner) = resolve_pv_owner(spec, overrides)? else {
            continue;
        };
        for orientation in owner
            .harvest_spec()
            .irradiance_orientations(pv_owner_name(spec))?
        {
            env.register_pv_orientation(orientation)?;
        }
    }
    Ok(())
}

/// Whether a key path through an override object names
/// `attached_boundary_id`: the top-level field for standalone PV, the nested
/// `dc_pv` block for a hybrid battery. An explicit `null` names it too: the
/// caller detached the array and automatic attachment must not override it.
fn object_path_names_attachment(object: &Map<String, Value>, path: &[&str]) -> bool {
    let mut current = object;
    for key in path {
        match current.get(*key).and_then(Value::as_object) {
            Some(next) => current = next,
            None => return false,
        }
    }
    current.contains_key("attached_boundary_id")
}

/// Whether the override layers that reach the equipment explicitly name the
/// owner's `attached_boundary_id`, binding a roof or detaching with `null`.
/// A caller that named it has taken control of the roof binding, so
/// automatic attachment must neither overwrite the binding nor warn that no
/// roof matched. The layer key is checked rather than the merged value: an
/// explicit `null` merges to `None`, indistinguishable from an absent key.
fn override_sets_attached_boundary_id(
    overrides: &Value,
    spec: &hares_input::EquipmentSpec,
    path: &[&str],
) -> Result<bool> {
    let Value::Object(root) = overrides else {
        return Ok(false);
    };
    let layers = hares_input::hpxml::override_layers_for_spec(root, spec)?;
    Ok(layers
        .all_ascending()
        .any(|(_, layer)| object_path_names_attachment(layer, path)))
}

/// Whether the spec's typed overrides name the owner's
/// `attached_boundary_id` through the same path the override layers use.
fn typed_overrides_name_attachment(spec: &hares_input::EquipmentSpec, path: &[&str]) -> bool {
    object_path_names_attachment(&spec.typed_overrides, path)
}

/// The mutable JSON object at `path`, creating intermediate objects on the
/// way. `None` when a value already on the path is not an object.
fn ensure_object_path<'a>(
    value: &'a mut Value,
    path: &[&str],
) -> Option<&'a mut Map<String, Value>> {
    let Value::Object(map) = value else {
        return None;
    };
    match path.split_first() {
        None => Some(map),
        Some((key, rest)) => {
            let child = map
                .entry((*key).to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            ensure_object_path(child, rest)
        }
    }
}

/// The error a spec with no typed config raises when it must carry a roof
/// attachment.
fn no_typed_config(display: &str) -> HaresError {
    HaresError::Dwelling(format!(
        "{display}: no typed config to record the roof attachment in"
    ))
}

/// Record an auto-attached roof boundary on the owner's typed config JSON:
/// the top-level `attached_boundary_id` for standalone PV, the nested
/// `dc_pv.attached_boundary_id` for a hybrid battery. The nested object is
/// created when an override introduced the `dc_pv` block (the base config of
/// an AC battery carries none), so the write-back survives the merge that
/// later applies the override's `dc_pv` fields.
fn record_roof_attachment(
    spec: &mut hares_input::EquipmentSpec,
    path: &[&str],
    roof_index: u32,
    display: &str,
) -> Result<()> {
    let typed = spec
        .typed_config
        .as_mut()
        .ok_or_else(|| no_typed_config(display))?;
    let ConfigPayload::Typed { data, .. } = &mut typed.payload else {
        return Err(no_typed_config(display));
    };
    let target = ensure_object_path(data, path).ok_or_else(|| {
        HaresError::Dwelling(format!(
            "{display}: its typed config cannot carry the roof attachment \
             (a path segment is not an object)"
        ))
    })?;
    let value = Value::from(roof_index);
    match target.get("attached_boundary_id") {
        Some(existing) if existing == &value => Ok(()),
        Some(existing) => Err(HaresError::Dwelling(format!(
            "{display}: already attached to boundary {existing} and cannot \
             also attach to {value}"
        ))),
        None => {
            target.insert("attached_boundary_id".to_string(), value);
            Ok(())
        }
    }
}

/// Collector area per watt of DC nameplate capacity: 2 m² of collector per
/// 420 W panel. The source is recorded in `docs/PHYSICS_DECISIONS.md`
/// (PV roof coverage).
pub const COLLECTOR_AREA_PER_W: f64 = 2.0 / 420.0;

/// Auto-attach PV arrays to the closest matching roof boundary by
/// orientation. The roof's orientation is the one the envelope registered
/// for that roof's solar gains (the environment's surface geometry: tilt,
/// azimuth, the omnidirectional flag), so the roof a PV is matched to and
/// the roof surface whose solar its coverage scales agree; the PV code
/// holds no orientation of its own and no constant stands in for a missing
/// value. The attachment is recorded on the resolved PV's typed config,
/// never a JSON key.
///
/// Matching rule: a roof with an azimuth matches a PV within 15° of
/// azimuth and 10° of tilt, the closest by summed difference. An
/// equidistant match picks the first roof in boundary order: the
/// candidates scan in the building's boundary order and a running best
/// is replaced only on a strictly smaller sum. An
/// omnidirectional roof (no azimuth) has no azimuth to compare, because
/// the envelope averages its solar gain over every azimuth, so it matches
/// by tilt alone: every PV within 10° of its tilt attaches to it, whatever
/// the PV's azimuth, and their coverages sum on that roof. A PV that
/// matches no roof attaches to none, and the run's warning log names it
/// and the nearest roof's azimuth (when it has one) and tilt differences.
fn attach_pv_to_roofs(
    specs: &mut [hares_input::EquipmentSpec],
    building: &Building,
    geometry: &[crate::environment::SurfaceGeometry],
    warnings: &mut WarningLog,
    overrides: &Value,
) -> Result<()> {
    use hares_input::hpxml::building::BoundaryType;

    // The roof candidates as the envelope registered them: the surface
    // geometry is index-aligned with the building's boundaries and each
    // entry's `surface_id` is the boundary index, the id the environment
    // scales the roof's solar by.
    struct Roof<'a> {
        /// The boundary index, the surface id the environment scales the
        /// roof's solar by.
        index: u32,
        id: &'a str,
        tilt_deg: f64,
        azimuth_deg: Option<f64>,
    }
    let roofs: Vec<Roof<'_>> = building
        .boundaries
        .iter()
        .enumerate()
        .filter(|(_, b)| b.boundary_type == BoundaryType::Roof)
        .filter_map(|(idx, b)| {
            let geom = geometry.get(idx)?;
            Some(Roof {
                index: geom.surface_id,
                id: b.id.as_str(),
                tilt_deg: geom.tilt_deg,
                azimuth_deg: if geom.omni_directional {
                    None
                } else {
                    Some(geom.azimuth_deg)
                },
            })
        })
        .collect();

    /// The azimuth difference on the circle, in [0, 180].
    fn azimuth_difference(a: f64, b: f64) -> f64 {
        let d = (a - b).abs().rem_euclid(360.0);
        d.min(360.0 - d)
    }

    for spec in specs.iter_mut() {
        let Some(owner) = resolve_pv_owner(spec, overrides)? else {
            continue;
        };
        // A multi-array owner is not attached automatically: each array's
        // own `attached_boundary_id` attaches it. The single-element case is
        // included: `array_orientations` still yields one orientation, so
        // without this guard it would auto-attach.
        if owner.is_multi_array() {
            continue;
        }
        let path = owner.attachment_path();
        // A typed config's present binding, or a caller that named
        // `attached_boundary_id` in either typed-override channel (a specific
        // roof or an explicit `null` detachment), has taken control of the
        // roof binding. Automatic attachment must neither overwrite it nor
        // warn that no roof matched.
        if owner.attached_boundary_id().is_some()
            || typed_overrides_name_attachment(spec, path)
            || override_sets_attached_boundary_id(overrides, spec, path)?
        {
            continue;
        }
        let owner_name = pv_owner_name(spec);
        let [orientation] = owner.harvest_spec().array_orientations(owner_name)?[..] else {
            continue;
        };
        let pv_name = owner_name.to_string();
        let display = owner.describe(&pv_name);
        let pv_az = orientation.azimuth_deg;
        let pv_tilt = orientation.tilt_deg;

        // The candidates: oriented roofs within both tolerances,
        // omnidirectional roofs within the tilt tolerance alone.
        let mut best: Option<(&Roof<'_>, f64)> = None;
        for roof in &roofs {
            let tilt_diff = (roof.tilt_deg - pv_tilt).abs();
            if tilt_diff > 10.0 {
                continue;
            }
            let azimuth_diff = match roof.azimuth_deg {
                Some(az) if azimuth_difference(az, pv_az) > 15.0 => continue,
                Some(az) => azimuth_difference(az, pv_az),
                // An omnidirectional roof has no azimuth to compare: the
                // envelope averages its solar gain over every azimuth.
                None => 0.0,
            };
            let sum = azimuth_diff + tilt_diff;
            if best.is_none_or(|(_, best_sum)| sum < best_sum) {
                best = Some((roof, sum));
            }
        }

        tracing::debug!(
            pv = %pv_name,
            pv_azimuth_deg = pv_az,
            pv_tilt_deg = pv_tilt,
            attached = best.is_some(),
            roof = best.map(|(roof, _)| roof.id),
            roof_azimuth_diff_deg = best.and_then(|(roof, _)| roof.azimuth_deg)
                .map(|az| azimuth_difference(az, pv_az)),
            roof_tilt_diff_deg = best.map(|(roof, _)| (roof.tilt_deg - pv_tilt).abs()),
            "PV attachment decision: the roof's registered orientation against \
             the array's"
        );

        let Some((roof, _)) = best else {
            // The nearest roof by the summed difference, for the warning's
            // differences: an omnidirectional roof contributes no azimuth
            // difference (it has none to compare).
            let nearest = roofs.iter().min_by(|a, b| {
                let diff = |r: &Roof<'_>| {
                    r.azimuth_deg
                        .map_or(0.0, |az| azimuth_difference(az, pv_az))
                        + (r.tilt_deg - pv_tilt).abs()
                };
                diff(a)
                    .partial_cmp(&diff(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let message = match nearest {
                Some(roof) => match roof.azimuth_deg {
                    Some(az) => format!(
                        "{display} attaches to no roof: the nearest roof \
                         '{}' is {:.1}° away in azimuth and {:.1}° away in tilt",
                        roof.id,
                        azimuth_difference(az, pv_az),
                        (roof.tilt_deg - pv_tilt).abs()
                    ),
                    None => format!(
                        "{display} attaches to no roof: the nearest roof \
                         '{}' has no azimuth to compare and is {:.1}° away in tilt",
                        roof.id,
                        (roof.tilt_deg - pv_tilt).abs()
                    ),
                },
                None => format!("{display} attaches to no roof: the building has no roof"),
            };
            warnings.push_from(&spec.name, message);
            continue;
        };

        // The attachment lands on the resolved owner's typed config: the
        // equipment reads it at init and the coverage step reads it back, so
        // no JSON key carries it.
        record_roof_attachment(spec, path, roof.index, &display)?;
    }
    Ok(())
}

/// Compute PV panel coverage on attached roofs and register shading with the
/// environment. Reduces incident solar on envelope surfaces proportionally.
///
/// The capacity and the attachment are read from the resolved PV's typed
/// config (the single-array path's top-level fields, the multi-array
/// path's per-array ones); a roof whose summed coverage exceeds 1 is an
/// assembly error naming the roof, its area and the PVs on it, and the
/// coverage registers on the surface id the environment scales (the
/// envelope's registered surface geometry's id for that roof).
fn register_pv_roof_shading(
    specs: &[hares_input::EquipmentSpec],
    building: &Building,
    geometry: &[crate::environment::SurfaceGeometry],
    env: &mut EnvironmentManager,
    overrides: &Value,
) -> Result<()> {
    let mut attachments: Vec<(u32, f64)> = Vec::new();
    let mut pv_names_by_roof: std::collections::HashMap<u32, Vec<String>> =
        std::collections::HashMap::new();

    for spec in specs {
        let Some(owner) = resolve_pv_owner(spec, overrides)? else {
            continue;
        };
        let pv_name = owner.describe(pv_owner_name(spec));
        // The attached (roof boundary index, collector capacity) pairs this
        // spec contributes: the multi-array path carries both per array, the
        // single-array path at the top level. `PvHarvestSpec::roof_attachments`
        // is the one extraction assembly and runtime reconciliation share.
        for (bid, capacity_w) in owner.harvest_spec().roof_attachments() {
            let Some(boundary) = building.boundaries.get(bid as usize) else {
                return Err(HaresError::Dwelling(format!(
                    "{pv_name} attaches to boundary {bid} which does not exist; the \
                     roof's area is required to register its shading coverage"
                )));
            };
            if boundary.boundary_type != hares_input::hpxml::building::BoundaryType::Roof {
                return Err(HaresError::Dwelling(format!(
                    "{pv_name} attaches to boundary {bid} ('{}'), which is not a roof; \
                     roof shading requires a roof boundary",
                    boundary.id
                )));
            }
            let geom = geometry.get(bid as usize).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "{pv_name} attaches to boundary {bid} whose \
                         surface the environment did not register"
                ))
            })?;
            let roof_area = geom.area_m2;
            if !(roof_area.is_finite() && roof_area > 0.0) {
                return Err(HaresError::Dwelling(format!(
                    "{pv_name} attaches to roof '{}' whose area is not positive \
                     ({} m²); the roof's area is required to register its \
                     shading coverage",
                    boundary.id, roof_area
                )));
            }
            attachments.push((bid, capacity_w));
            pv_names_by_roof
                .entry(bid)
                .or_default()
                .push(pv_name.clone());
        }
    }

    // The shared derivation computes the coverage map exactly as runtime
    // reconciliation will, so the initial shading cannot diverge from the
    // shading a later roster change restores.
    let coverage_by_roof = env.derive_pv_roof_coverage(&attachments);

    // A roof whose summed coverage exceeds 1 is an assembly error naming
    // the roof, its area and the PVs on it: the array cannot shade more
    // surface than the roof has, and the run must not hide the
    // over-subscription behind a clamp.
    for (bid, coverage) in &coverage_by_roof {
        if *coverage <= 1.0 {
            continue;
        }
        let boundary = building.boundaries.get(*bid as usize).ok_or_else(|| {
            HaresError::Dwelling(format!(
                "PV attaches to boundary {bid} which does not exist"
            ))
        })?;
        return Err(HaresError::Dwelling(format!(
            "roof '{}' ({} m²) carries PV collector area above its area: the \
             PVs on it are {} and their summed coverage is {}; the array \
             cannot shade more surface than the roof has",
            boundary.id,
            boundary.area_m2,
            pv_names_by_roof
                .get(bid)
                .map(|names| names.join(", "))
                .unwrap_or_default(),
            coverage
        )));
    }

    for (boundary_idx, coverage) in coverage_by_roof {
        let Some(geom) = geometry.get(boundary_idx as usize) else {
            continue;
        };
        tracing::debug!(
            surface_id = geom.surface_id,
            roof_boundary = boundary_idx,
            coverage,
            "PV roof coverage registered on the surface the environment scales"
        );
        env.set_pv_roof_coverage(geom.surface_id, coverage);
    }
    Ok(())
}

/// Verify that every zone referenced by a port declaration exists in the
/// environment model. Equipment targeting a nonexistent zone would silently
/// orphan its contributions — reject it at construction time instead.
fn validate_equipment_zones(
    decls: &[PortDeclaration],
    env_zone_ids: &HashSet<ZoneId>,
) -> Result<()> {
    for decl in decls {
        if let Some(zone) = decl.zone
            && !env_zone_ids.contains(&zone)
        {
            return Err(HaresError::Dwelling(format!(
                "equipment declares port for zone {zone:?} \
                     which does not exist in the environment model"
            )));
        }
    }
    Ok(())
}

/// Verify that an equipment declares a stage the step loops run. The
/// envelope-resolution stage belongs to the domain solvers: no loop steps
/// equipment there, so such an equipment would silently never run.
fn validate_equipment_stage(eq: &dyn Equipment) -> Result<()> {
    let desc = eq.descriptor();
    if desc.stage == ExecutionStage::EnvelopeResolution {
        return Err(HaresError::Dwelling(format!(
            "equipment '{}' declares ExecutionStage::EnvelopeResolution, which is \
             reserved for the domain solvers; equipment steps in the Independent, \
             Electrical or Thermal stage",
            desc.name
        )));
    }
    Ok(())
}

/// Verify that every fluid-loop port declaration references a loop ID that was
/// allocated to equipment via [`loop_allocator::allocate_loop_ids`].
///
/// A fluid port with an unallocated loop ID indicates an equipment constructor
/// that hardcoded a loop ID instead of using its typed config — the
/// contribution would be orphaned with no corresponding accumulator in the
/// fluid solver.
fn validate_equipment_loops(
    decls: &[PortDeclaration],
    allocated_loop_ids: &HashSet<u16>,
) -> Result<()> {
    for decl in decls {
        if let Some(loop_id) = decl.loop_id
            && !allocated_loop_ids.contains(&loop_id.0)
        {
            return Err(HaresError::Dwelling(format!(
                "equipment declares fluid port for loop {loop_id:?} \
                     which has not been allocated to any equipment spec"
            )));
        }
    }
    Ok(())
}

/// The snapshot path's per-site allocation accumulators, compiled only in
/// this crate's own test build: the step path brackets each site with
/// `thread_allocations()` reads and adds the difference to the site's
/// field. `dwelling_snapshot_allocation_free_after_first_step` asserts
/// every field grows by zero on every step after the first; the
/// `state_snapshot_phase` accumulator is bracketed around the whole
/// profiling phase of the same name instead of one site, and
/// `state_snapshot_phase_allocation_free_after_first_step` asserts it
/// the same way against a reused step-result buffer. The
/// `stage_rank_scratch` accumulator brackets the equipment phase's
/// stage-rank scratch site, and
/// `stage_rank_scratch_allocation_free_after_first_step` asserts it the
/// same way.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SnapshotAllocations {
    /// The extracted per-equipment snapshot body, once per equipment.
    snapshot_equipment: u64,
    /// The schedule and mains slot writes inside `update_in_place`.
    update_in_place_slots: u64,
    thermal_set_from: u64,
    humidity_set_from: u64,
    electrical_set_from: u64,
    fluid_set_from: u64,
    /// Every custom slot's `set_custom`, once per installed solver.
    custom_set_from: u64,
    /// The equipment phase's stage-rank scratch: the per-step buffer the
    /// three phase loops push the stepped ranks into for the
    /// stage-ordering invariant.
    stage_rank_scratch: u64,
    /// The humidity alpha telemetry's per-step rebuild: the map the
    /// humidity update applies to the zones' semi-implicit alphas with,
    /// removed from and reinserted into `equipment_telemetry` with a
    /// fresh format-built key per zone per step.
    humidity_alpha_rebuild: u64,
    /// The whole `state_snapshot` phase, from its clock entry to its
    /// handoff to `output`: the equipment snapshot, the per-zone delivery
    /// vectors and the step result's zone temperatures.
    state_snapshot_phase: u64,
}

#[cfg(test)]
impl SnapshotAllocations {
    /// The per-site totals as an ordered list a test can diff by name.
    fn totals(&self) -> [(&'static str, u64); 9] {
        [
            ("snapshot_equipment", self.snapshot_equipment),
            ("update_in_place_slots", self.update_in_place_slots),
            ("thermal_set_from", self.thermal_set_from),
            ("humidity_set_from", self.humidity_set_from),
            ("electrical_set_from", self.electrical_set_from),
            ("fluid_set_from", self.fluid_set_from),
            ("custom_set_from", self.custom_set_from),
            ("stage_rank_scratch", self.stage_rank_scratch),
            ("humidity_alpha_rebuild", self.humidity_alpha_rebuild),
        ]
    }
}

/// The snapshot path's bracketed sites.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
enum SnapshotAllocSite {
    SnapshotEquipment,
    ThermalSetFrom,
    HumiditySetFrom,
    ElectricalSetFrom,
    FluidSetFrom,
    /// The equipment phase's stage-rank scratch, not the snapshot path.
    StageRankScratch,
    /// The humidity alpha telemetry's per-step rebuild, in the humidity
    /// update's zone application.
    HumidityAlphaRebuild,
    /// The whole `state_snapshot` phase, not one site.
    StateSnapshotPhase,
}

#[cfg(test)]
impl Dwelling {
    /// The snapshot path's per-site allocation totals, with the
    /// environment manager's slot-write accumulator folded in.
    fn snapshot_allocation_totals(&self) -> SnapshotAllocations {
        let mut totals = self.snapshot_allocations;
        totals.update_in_place_slots = self.environment.slot_write_allocations;
        totals
    }

    /// Adds the allocations the counting allocator saw between `before`
    /// and now to `site`'s accumulator. Both reads are `None` when no
    /// binary installed the allocator, and then nothing is recorded.
    fn record_snapshot_allocations(&mut self, before: Option<u64>, site: SnapshotAllocSite) {
        if let (Some(before), Some(after)) = (before, thread_allocations()) {
            let delta = after.saturating_sub(before);
            let accumulators = &mut self.snapshot_allocations;
            match site {
                SnapshotAllocSite::SnapshotEquipment => {
                    accumulators.snapshot_equipment += delta;
                }
                SnapshotAllocSite::ThermalSetFrom => accumulators.thermal_set_from += delta,
                SnapshotAllocSite::HumiditySetFrom => accumulators.humidity_set_from += delta,
                SnapshotAllocSite::ElectricalSetFrom => accumulators.electrical_set_from += delta,
                SnapshotAllocSite::FluidSetFrom => accumulators.fluid_set_from += delta,
                SnapshotAllocSite::StageRankScratch => {
                    accumulators.stage_rank_scratch += delta;
                }
                SnapshotAllocSite::HumidityAlphaRebuild => {
                    accumulators.humidity_alpha_rebuild += delta;
                }
                SnapshotAllocSite::StateSnapshotPhase => {
                    accumulators.state_snapshot_phase += delta;
                }
            }
        }
    }
}

/// The observe build's per-site allocation accumulators (the row's
/// witnesses): the sites the observe feature gates, bracketed on the
/// step path and read by the dwelling's test module. Separate from
/// [`SnapshotAllocations`]: those sites exist only under the observe
/// feature, and that record's totals are asserted in the default build.
#[cfg(all(test, feature = "observe"))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ObserveAllocations {
    /// The pre-step port snapshot buffer's writes: the step-start fill
    /// and the per-equipment re-writes after each equipment's step.
    port_snapshot_buf: u64,
    /// The observed dispatch passes' captures: the signals Vec and the
    /// merge target's buffers, cleared and refilled per step.
    dispatch_capture_buf: u64,
    /// The actor telemetry keys' per-step collect into the recycled
    /// snapshot slot.
    actor_telemetry_keys: u64,
    /// The per-equipment pre-step port captures written into the
    /// recycled observations (the census's B2).
    equipment_pre_ports: u64,
    /// The two equipment-phase captures' port snapshots refilled at the
    /// assembly (the census's B5).
    phase_captures: u64,
    /// The environment capture refilled in place (the census's B7).
    environment_capture: u64,
    /// The solver capture refilled in place (the census's B8).
    solver_capture: u64,
    /// The zone-update capture refilled in place (the census's B10).
    zone_update_capture: u64,
}

#[cfg(all(test, feature = "observe"))]
impl ObserveAllocations {
    /// Adds the allocations the counting allocator saw between `before`
    /// and now to `site`'s accumulator. Both reads are `None` when no
    /// binary installed the allocator, and then nothing is recorded.
    /// The method takes the accumulator alone (not the dwelling) so a
    /// bracket inside a live borrow of another field stays a disjoint
    /// field path.
    fn record(&mut self, before: Option<u64>, site: ObserveAllocSite) {
        if let (Some(before), Some(after)) = (before, thread_allocations()) {
            let delta = after.saturating_sub(before);
            match site {
                ObserveAllocSite::PortSnapshotBuf => self.port_snapshot_buf += delta,
                ObserveAllocSite::DispatchCaptureBuf => self.dispatch_capture_buf += delta,
                ObserveAllocSite::ActorTelemetryKeys => self.actor_telemetry_keys += delta,
                ObserveAllocSite::EquipmentPrePorts => self.equipment_pre_ports += delta,
                ObserveAllocSite::PhaseCaptures => self.phase_captures += delta,
                ObserveAllocSite::EnvironmentCapture => self.environment_capture += delta,
                ObserveAllocSite::SolverCapture => self.solver_capture += delta,
                ObserveAllocSite::ZoneUpdateCapture => self.zone_update_capture += delta,
            }
        }
    }
}

/// The observe build's bracketed sites.
#[cfg(all(test, feature = "observe"))]
#[derive(Clone, Copy, Debug)]
enum ObserveAllocSite {
    PortSnapshotBuf,
    DispatchCaptureBuf,
    ActorTelemetryKeys,
    EquipmentPrePorts,
    PhaseCaptures,
    EnvironmentCapture,
    SolverCapture,
    ZoneUpdateCapture,
}

/// Top-level single-dwelling simulation orchestrator.
pub struct Dwelling {
    pub bldg_id: i64,
    /// Set when the dwelling panicked during [`step()`](Self::step) and must
    /// never be stepped again.  A `failed` dwelling is permanently excluded
    /// from fleet simulation; its state may be inconsistent.
    pub failed: bool,
    /// The blueprint the dwelling was built from: the shared parsed-input
    /// handles and the frozen state every build of the blueprint clones.
    blueprint: Arc<DwellingBlueprint>,
    /// The resolved-parameter read-back: the parameters the physics
    /// actually uses, computed at assembly after defaults, autosizing and
    /// overrides and before warm-up, and never mutated afterwards. Read
    /// through [`Dwelling::resolved_model`] and returned by
    /// `DwellingBlueprint::validate`.
    resolved: crate::resolved::ResolvedModel,
    /// The post-autosize stage tables of the DX equipment, keyed by display
    /// name: the read-only inspection surface [`Dwelling::hvac_stage_table`]
    /// serves. Derived at assembly from the post-autosize specs, so it
    /// holds the autosized ladder while leaving `ResolvedModel` and the
    /// checkpoint schema untouched.
    hvac_stage_tables: HashMap<String, hares_input::HvacStageTable>,
    equipment: Vec<Box<dyn Equipment>>,
    equipment_id_by_name: HashMap<String, EquipmentId>,
    /// Next never-reused equipment id for `add_equipment` /
    /// `replace_equipment` auto-assignment. Monotonic: advanced past every
    /// id that enters the equipment vector (assembly-assigned or
    /// caller-explicit), never decremented — `remove_equipment` frees no
    /// ids. Guarantees auto-assignment can never collide with an id already
    /// in the vector.
    next_equipment_id: u32,
    /// Private: the dwelling's port, zone and equipment caches are built
    /// against this solver's geometry, so it is read through
    /// [`Self::thermal_solver`] and changed only by the dwelling.
    thermal_solver: ThermalSolver,
    pub humidity_solver: HumiditySolver,
    pub electrical_solver: ElectricalSolver,
    pub fluid_solver: FluidSolver,
    pub clock: SimClock,
    pub environment: EnvironmentManager,
    pub ports: PortSlots,
    /// Pre-allocated snapshot buffer for equipment port rollback and the
    /// per-equipment thermal consistency delta. On each equipment step the
    /// current `ports` state is copied into this buffer (reusing existing Vec
    /// capacities) via [`PortSlots::copy_into`]. If the step fails, `ports` and
    /// `rollback_ports` are swapped (O(1), no allocation) to restore the
    /// pre-step state. Initialised from the same port declarations as `ports`
    /// so capacities always match.
    rollback_ports: PortSlots,
    /// The per-equipment enforcement block's switch: when true, each
    /// equipment's step captures the pre-step rollback ports and the step's
    /// success branch runs the core-output contract, port/core electrical,
    /// and HVAC thermal consistency checks. Construction enables the
    /// block; the only caller that clears it is the validation bench's
    /// comparison arm, through [`Dwelling::set_step_validation_enabled`].
    /// Nothing in the crate reads the flag for any other purpose and no
    /// run path resets it.
    step_validation_enabled: bool,
    /// Per equipment, index-aligned with `equipment`: whether its step in
    /// the latest timestep failed and was rolled back. Such an equipment
    /// delivered nothing that step, so the consistency checks skip it and
    /// every recorded output reports no flow for it.
    step_failed: Vec<bool>,
    /// Per equipment, index-aligned with `equipment`: consecutive failed
    /// steps through the latest timestep, held against
    /// `SimulationConfig::max_consecutive_step_failures`.
    consecutive_step_failures: Vec<u32>,
    /// The error that ended the run in the middle of a step (the failure
    /// budget exceeded). Equipment earlier in that step already stepped, so
    /// the step cannot be retried: every later step returns this error
    /// without stepping anything.
    terminal_error: Option<HaresError>,
    /// One streaming recorder per report, in `reports` order. Empty when no
    /// report is configured: nothing is recorded and no file is written.
    pub recorders: Vec<StreamingRecorder>,
    /// The run's metrics accumulator, present exactly when the run
    /// requested metrics: built at the roster plan from the catalogue's
    /// fixed metrics input plan, fed per step from the row plan's producer
    /// slots in `record_step`. A run without the request holds `None` and
    /// pays nothing for the metrics.
    metrics_calculator: Option<MetricsCalculator>,
    /// The batch callback attached through [`Dwelling::attach_callback`],
    /// the source of truth: the named report's recorder every roster plan
    /// rebuild produces while the run is fresh gets a clone, so a roster
    /// change before the first recorded row keeps the attachment.
    attached_callback: Option<CallbackAttachment>,
    pub rng: ChaCha8Rng,
    /// The built-in actors holding a dwelling-derived random stream,
    /// recorded when a roster change installs them (an EV driver's stream
    /// index is the actor's own to report through `rng_stream_state`):
    /// [`Self::reseed`] re-derives exactly these, beside the dwelling's
    /// own stream and every event-load equipment's
    /// ([`Equipment::uses_rng_stream`]), each at its start.
    seeded_stream_actors: Vec<String>,
    /// Bounded warning buffer (first [`WarningLog::CAPACITY`] messages kept,
    /// overflow counted) — see [`Dwelling::take_warnings`].
    pub warnings: WarningLog,
    /// Reused scratch for the per-step warning drain: a step in which no
    /// equipment warns allocates nothing.
    warning_scratch: Vec<Warning>,
    /// The step's executed-actor set, the debug-only EveryStep check's
    /// scratch: cleared per step before the scheduler loop fills it, so
    /// a debug build's steady state allocates nothing for the set
    /// either. Debug-only: the check it feeds is a debug assertion.
    #[cfg(debug_assertions)]
    executed_actors_scratch: std::collections::HashSet<usize>,
    /// Reused scratch for the humidity update's per-zone telemetry keys:
    /// the zone's `humidity_semi_implicit_alpha_zone_N` key builds in the
    /// scratch (cleared, refilled) instead of a fresh `format!` per zone
    /// per step, so the step's steady state allocates nothing. The key
    /// text is a pure function of the zone id; nothing outside the call
    /// reads the scratch. The scratch is written only on a cache miss or a
    /// rejected value; a steady-state finite hit resolves the slot from the
    /// caches below.
    humidity_alpha_key_scratch: String,
    /// Per-zone slot caches for the humidity solver's semi-implicit alpha
    /// telemetry, aligned with `latest_env.zones` across steps. The zone id
    /// rides with each cache, so a reordered or replaced zone list (a
    /// checkpoint restore) resets the cache instead of writing the slot of
    /// the zone that used to occupy the position.
    humidity_alpha_caches: conversions::ZoneAlphaTelemetryCaches,
    /// Reused scratch for the step's runtime stage-rank sequence: the
    /// ranks the step's three equipment phase loops push, which the
    /// stage-ordering invariant (`check_equipment_step_order`) reads at
    /// the end of the equipment phase. The buffer persists across steps
    /// so the steady state allocates nothing (the follow-up census's
    /// site); it is cleared at the one place that fills it, before the
    /// step's first push, so the check reads only this step's ranks.
    ///
    /// That clear-at-use is the buffer's whole invalidation story, and it
    /// is airtight at every equipment-set mutation point because the
    /// buffer is write-only scratch within a step and fully re-derived
    /// before every read:
    /// - Construction holds it empty (`Vec::new()`); the first step's
    ///   clear is a no-op and the pushes fill it.
    /// - Every roster change funnels through the roster's single
    ///   `install_roster_caches` funnel (`add_equipment`,
    ///   `remove_equipment`, `replace_equipment`, the actor changes):
    ///   none of them reads or restores this buffer, and the next step's
    ///   equipment phase clears it before the first push, so a rank
    ///   recorded under a departed roster cannot reach the check (the
    ///   proof lives in `install_roster_caches`).
    /// - A checkpoint restore never rebuilds the roster (`load_checkpoint`
    ///   validates the checkpoint's equipment against the dwelling's live
    ///   roster; `restore_building_state` leaves the equipment set to the
    ///   fresh build), and the buffer is not checkpoint state; the next
    ///   step re-derives it from scratch before the check reads it (the
    ///   proof lives in `load_checkpoint`).
    /// - Mid-step reentrancy does not exist: the phase loops hand each
    ///   equipment only `&latest_env` and `&mut ports`, never
    ///   `&mut Dwelling`, so no nested step can observe the buffer
    ///   half-filled.
    stepped_stage_ranks: Vec<u8>,
    /// The coordinated site pipeline's per-step scratch: the roster indices
    /// and prepared AC availabilities of the standalone PV sources for the
    /// step's proportional export allocation, the site phase tag per
    /// equipment step for the monotonic ordering check, and the per-equipment
    /// pre-actor storage-deferral snapshot (`site_deferred_storage`) used to
    /// hold battery-capable devices out of Phase 2 until Phase 4. Cleared and
    /// refilled each coordinated step; never checkpointed and never read on
    /// the legacy path.
    site_pv_indices: Vec<usize>,
    site_pv_availabilities_w: Vec<f64>,
    site_execution_phases: Vec<u8>,
    site_deferred_storage: Vec<bool>,
    /// Per-equipment HPXML setpoint reconciliation records, keyed by instance name.
    /// Populated during `from_config()` / `from_preparsed()` from the typed configs
    /// attached to each `EquipmentSpec`.
    pub setpoints_reconciled_by_equipment: HashMap<String, Option<Vec<SetpointReconciliation>>>,

    /// Roof geometry extracted from HPXML at construction time.
    pub roof_info: RoofInfo,
    /// Wall azimuths from HPXML, for PV sizing fallback orientation.
    pub wall_azimuths: Vec<f64>,
    /// Site latitude from HPXML, for PV sizing.
    pub latitude_deg: Option<f64>,
    /// Facility type from HPXML, for roof shape inference.
    pub facility_type: Option<String>,
    /// PV panel defaults loaded from `defaults/pv/*.toml`, keyed by file stem.
    /// Populated during `from_preparsed` so PV sizing call sites can resolve
    /// panel specifications when the caller provides no explicit overrides.
    /// The PV panel defaults map, shared by reference: the parsed defaults
    /// tree's map, one `Arc` per parse, read by every build of every
    /// blueprint the tree's handle feeds.
    pub pv_panel_defaults: Arc<HashMap<String, PvPanelDefaults>>,

    control_dispatcher: ControlDispatcher,
    price_signal: PriceSignal,
    /// The applied-price marker: set by every explicit price
    /// application (`set_price_signal` and its per-field
    /// `update_price_signal`, reached by the fleet's broadcasts and the
    /// HELICS price topics), consumed by the step that follows.
    /// The precedence rule's state: the operator's hand wins for the one
    /// step it landed on, the tariff's background feed governs the rest.
    /// Not checkpoint state: a restored run re-applies its prices through
    /// the setters, the same external-input rule the stored signal and
    /// the grid overrides follow.
    price_signal_applied: bool,
    tariff_evaluator: Option<TariffEvaluator>,
    billing_summaries: Vec<BillingPeriodSummary>,
    prior_electrical_summary: ElectricalSummary,
    /// The zone vector published by assembly before the first solver step.
    /// A no-warm-up step-0 checkpoint needs this exact vector: the thermal
    /// snapshot intentionally steady-state initialises unconditioned zones,
    /// which is not the same pre-step environment.
    initial_environment_zones: Vec<ZoneState>,
    latest_env: EnvironmentState,
    /// The finished run's result, `Some` from the first `finish()` on:
    /// every later `finish()` returns the same Arc, and a step past it is
    /// a typed error.
    run_result: Option<Arc<RunResult>>,
    /// The electric tariff attached with `set_tariff`, recorded for the
    /// run's provenance and its replay export.
    tariff_record: Option<TariffRecord>,
    /// The scenario script driving the run, recorded for the run's
    /// provenance and its replay export: the driver behind the external
    /// inputs the script's events applied.
    script: Option<ScriptRecord>,
    /// Why the run cannot be exported for exact replay, each category
    /// once in the order first seen, recorded the first time the change
    /// happened.
    replay_blockers: Vec<hares_types::ReplayBlocker>,
    custom_domain_solvers: Vec<Box<dyn DomainSolver>>,
    /// The custom domain slot handle of each installed solver, in the
    /// same order: resolved once at installation, read every step.
    custom_solver_slots: Vec<hares_types::CustomDomainSlot>,
    /// Pre-allocated DomainUpdate buffers for each built-in solver, reused per step.
    thermal_update_buf: hares_types::DomainUpdate,
    humidity_update_buf: hares_types::DomainUpdate,
    electrical_update_buf: hares_types::DomainUpdate,
    fluid_update_buf: hares_types::DomainUpdate,
    /// Pre-allocated DomainUpdate buffers for custom domain solvers, one per solver.
    custom_update_bufs: Vec<hares_types::DomainUpdate>,
    /// The snapshot path's per-site allocation accumulators; test build only.
    #[cfg(test)]
    snapshot_allocations: SnapshotAllocations,
    /// The observe build's per-site allocation accumulators (the row's
    /// witnesses: the port snapshot buffer's writes, the observed
    /// dispatch captures, the actor telemetry keys' collect); test build
    /// with the observe feature only.
    #[cfg(all(test, feature = "observe"))]
    observe_allocations: ObserveAllocations,
    #[cfg(debug_assertions)]
    test_panic_on_step: bool,
    #[cfg(debug_assertions)]
    test_assert_panic_on_step: bool,
    /// Test-only: causes the next thermal invariant check in
    /// [`check_step_invariants`](Self::check_step_invariants) to receive deliberately
    /// broken balance terms, forcing `InvariantViolation { check_name: "thermal_balance" }`.
    #[cfg(any(test, debug_assertions))]
    test_thermal_invariant_failure: bool,
    /// Test-only: causes the HVAC delivered-energy non-negativity invariant
    /// checks in [`check_step_invariants`](Self::check_step_invariants) to receive a
    /// deliberately negative `hvac_heating_w` and `hvac_cooling_w`, forcing
    /// `NegativeDeliveredEnergy`.
    #[cfg(any(test, debug_assertions))]
    test_hvac_negative_energy_failure: bool,
    /// Test-only: watts per step the energy-closure accumulation adds to the
    /// conduction term without any gains-side counterpart, the uncounted
    /// loss the report's discrimination witness injects. The invariant check
    /// never sees the perturbation (the run completes clean), so the report
    /// alone must surface it.
    #[cfg(any(test, debug_assertions))]
    test_closure_uncounted_loss_w: f64,
    /// Everything the step path reads that derives from the equipment and
    /// actor rosters, installed as a whole by each roster change.
    roster: RosterCaches,
    /// The site's standard-time UTC offset in seconds, written into every
    /// report schema's metadata as `hares:utc_offset_s` at the recorder
    /// freeze: the one key the schema builders cannot know, the sign the
    /// fleet's time alignment applies to recover an instant from the Time
    /// column's naive local wall clock.
    utc_offset_s: i32,
    /// Schedule column index for the occupancy time series, or `None` if the
    /// schedule does not include an occupancy column.
    occupancy_column_idx: Option<usize>,
    /// Scale factor applied to the raw occupancy schedule fraction (0–1) to
    /// convert it to a person count.  Equals `number_of_occupants` from the
    /// Occupancy equipment spec (defaults to 1.0 when unspecified).
    occupancy_scale: f64,
    prev_humidity_ratios: Vec<(ZoneId, f64)>,
    /// Run-total health counters (port rollbacks, rejected control signals,
    /// clamped actions, curve-index clamps, warm-up outcome). Every event is
    /// recorded unconditionally in every build profile; the totals are never
    /// reset per step.
    health: RunHealth,
    /// Warn-once latch for the discarded-state-energy warning: the run's
    /// first counted event has warned. An explicit flag, not the counter's
    /// zero: the signed counter legitimately returns to exactly 0.0 across
    /// canceling failures, and keying the latch on that zero re-warned a
    /// later event. Not part of `RunHealth`'s serialized form (the
    /// checkpoint schema and the golden snapshots carry that shape), so it
    /// does not survive a checkpoint boundary; its loss costs at most one
    /// repeated warning after a restore, never a counter value.
    warned_discarded_state: bool,
    /// Actor decision-makers that emit control signals each timestep.
    /// Actors execute in the order determined by the scheduler plan
    /// (phase ordinal, then within-phase priority, then registration order).
    /// Signals are dispatched by PriorityTier.
    actors: Vec<Box<dyn Actor>>,
    /// Per-timestep actor execution plan. Actors register for phases and
    /// the scheduler builds a deterministic execution order. The plan is
    /// rebuilt when actors are added or removed.
    scheduler: StepScheduler,
    /// Names of actors that were auto-registered from equipment seeds.
    /// Used to evict stale built-in actors when set_tariff() triggers rebuild.
    auto_registered_actor_names: HashSet<String>,
    /// Offset (from `RNG_STREAM_EV_DRIVER_BASE`) of the RNG stream the next
    /// built-in EV driver receives. It never moves back: each driver built
    /// takes the next stream (a driver rebuilt with new prices keeps its
    /// own), and the checkpoint carries it, so no two live built-in drivers
    /// share one.
    next_ev_driver_stream: u64,
    /// Pre-allocated buffer for actor dispatch requests, reused each step.
    actor_dispatch_buf: Vec<DispatchRequest>,
    /// Solver feedback actor: bridges thermal solver to IdealHvac equipment.
    /// Stored separately (not in actors Vec) so dwelling can call collect_and_solve().
    solver_feedback_actor: SolverFeedbackActor,
    /// The step's resolved natural-ventilation HVAC interlock bit: whether
    /// operable windows close for indoor space-conditioning this step. Set by
    /// the scheduled-actor leg (Step 1c/1d/1e) and the conditional Step 2c
    /// reconciliation, read by the Step 4 envelope integration so the
    /// airflow solve and the delivered capacity share one window state.
    step_close_windows_for_hvac: bool,
    /// The step's HVAC-delivery-call determination (any indoor HVAC unit
    /// called or will deliver). Feeds the observe-gated natural-ventilation
    /// telemetry only.
    step_hvac_delivery_call: bool,
    /// Per-step scratch: the Step 1c indoor-HVAC call and ideal-target
    /// snapshot, compared against the Step 2a committed state to trigger the
    /// Step 2c reconciliation. Reused across steps; never checkpointed.
    hvac_interlock_snapshot: Vec<step_pipeline::HvacInterlockSnapshot>,
    /// Previous-step zone temperatures for ActorInterest::ZoneTemperatureDelta.
    /// Empty on the very first step (all interests trigger).
    prev_zone_temps: HashMap<ZoneId, f64>,
    /// Zone temperatures from the step before the previous step (step N-2).
    /// Used by interest_triggered as a one-step-lagged comparison target so the
    /// delta reflects an actual per-step change rather than comparing
    /// latest_env (not yet updated by the Step 4 envelope solve when
    /// ActorDecide runs at Step 1e-1f) against prev_zone_temps (same source).
    prior_zone_temps: HashMap<ZoneId, f64>,
    /// Previous-step price signal for ActorInterest::PriceSignalChange.
    prev_price_signal: PriceSignal,
    /// Previous-step equipment operating modes for ActorInterest::EquipmentModeChange.
    prev_equipment_modes: HashMap<EquipmentId, Option<OperatingMode>>,
    /// Numerical invariant checker, allocated once and reused each step.
    invariant_checker: InvariantChecker,
    /// Pre-allocated scratch buffer for conditioned zone temps in check_step_invariants.
    invariant_conditioned_temps: Vec<f64>,
    /// Pre-allocated scratch buffer for unconditioned zone temps in check_step_invariants.
    invariant_unconditioned_temps: Vec<f64>,
    /// Pre-allocated scratch buffer for tank node temps in check_step_invariants.
    invariant_tank_temps: Vec<f64>,
    /// Pre-computed tank node telemetry keys, avoiding format!() per step.
    tank_node_keys: Vec<String>,
    /// Pre-allocated scratch buffer for infiltration latent by zone in check_step_invariants.
    invariant_infiltration_latent: Vec<(ZoneId, f64)>,
    /// Pre-allocated scratch maps for semi-implicit infiltration coupling data.
    invariant_infiltration_m_dot: HashMap<ZoneId, f64>,
    invariant_infiltration_w_outdoor: HashMap<ZoneId, f64>,
    /// Whether the dwelling is running a warm-up convergence loop.
    /// Drives warm-up-specific accounting (e.g. daily peak accumulation for
    /// warm-up residuals); enforcement is NOT relaxed during warm-up.
    is_warming_up: bool,
    /// HVAC delivery of the step just simulated, in delivered-energy
    /// magnitudes (heating ≥ 0 W into zones, cooling ≥ 0 W removed). Updated
    /// every step by `run_timestep`; the warm-up loop accumulates these into
    /// daily peaks for `WarmupResiduals`.
    step_hvac_heating_w: f64,
    step_hvac_cooling_w: f64,
    /// Per-zone HVAC delivery of the step just simulated, the per-zone
    /// values behind the `HVAC Heating Delivered - {zone} (W)` and
    /// `HVAC Cooling Delivered - {zone} (W)` columns (delivered-energy
    /// magnitudes). Updated every step by `run_timestep` from the thermal
    /// port accumulators before they zero; the warm-up loop accumulates
    /// these into per-zone daily peaks for the load criteria.
    step_hvac_heating_by_zone: Vec<(ZoneId, f64)>,
    step_hvac_cooling_by_zone: Vec<(ZoneId, f64)>,
    /// Per-zone moisture invariant capture data from `check_moisture`.
    /// Populated by check_step_invariants; consumed by the observer push
    /// when both debug_assertions and `observe` are active.
    #[cfg(all(feature = "observe", debug_assertions))]
    invariant_moisture_capture: Vec<MoistureZoneInvariant>,
    /// Set to `true` when `load_checkpoint` restores state. The first
    /// post-restore `run_timestep` checks that `equipment_core` is populated
    /// for every equipment instance, then resets this flag to `false`.
    restored_from_checkpoint: bool,
    /// Per-zone conditioning status, aligned with `latest_env.zones` order.
    /// `true` = conditioned (HVAC-served), `false` = unconditioned (attic, garage, etc.).
    zone_is_conditioned: Vec<bool>,
    /// Islanded-operation imbalance accounting, recomputed every step after
    /// the electrical solver resolves net grid power. While islanded there is
    /// no service connection, so any residual net flow at the "meter" is a
    /// power-balance violation the island sources could not resolve:
    /// `island_unserved_w` is the load the island sources failed to cover
    /// (would-be phantom import, `net_active_w().max(0.0)`); 0.0 when not
    /// islanded. The checkpoint carries both values, so the between-steps
    /// reads of a restored run are the written run's. See
    /// docs/outage-behavior.md.
    island_unserved_w: f64,
    /// Surplus generation the island could not absorb (would-be phantom
    /// export, `(-net_active_w()).max(0.0)`); 0.0 when not islanded. Carried
    /// by the checkpoint beside `island_unserved_w`.
    island_excess_w: f64,
    /// The per-island-component imbalance of the step, in the topology's
    /// canonical component order: `(island_unserved_w, island_excess_w)` per
    /// component. All zeros when the utility is up. The per-component
    /// output columns and the checkpoint read it, so the aggregate
    /// `island_unserved_w`/`island_excess_w` are their sum. Reused in place,
    /// so a steady-state step allocates nothing.
    island_component_imbalance: Vec<(f64, f64)>,
    /// Whether this run has already raised the islanded unserved-load
    /// warning. Per dwelling, so per run: the warning is a scenario signal
    /// whose first occurrence in a run is recorded in the run's warning
    /// log, and a fresh run (a dwelling rebuilt from its blueprint, as
    /// `reset_with_seed` builds) warns again instead of inheriting the
    /// previous run's consumed gate. Not part of the checkpoint: a restored
    /// run may record the same warning once more (the record's content is
    /// unchanged beyond that duplicate, the `warned_discarded_state` bound).
    island_unserved_warned: bool,
    /// Backed sub-buses the topology has already warned about for having no
    /// loads attached. Per dwelling, so a bus warns at most once across the
    /// roster changes of one run. Not checkpointed: a restored run may warn
    /// once more, which is harmless.
    warned_empty_backed_buses: Vec<BusId>,
    /// The run's grid-frequency override, the value `set_frequency`
    /// stored. Composed into the environment's grid state beside the
    /// voltage override: `set_grid_voltage` must never overwrite a set
    /// frequency (the declared service frequency is the fallback when no
    /// override was given, never an overwrite). Not checkpointed, matching
    /// the voltage override's treatment: the overrides are run
    /// configuration the driving scenario re-applies after a restore.
    grid_frequency_override_hz: Option<f64>,
    /// The run's grid-voltage override, the value `set_grid_voltage`
    /// stored. Composed onto the declared `sim_config.grid` beside the
    /// frequency override, so `set_frequency` never overwrites a set
    /// voltage and a voltage call never clobbers the declared service
    /// frequency. Not checkpointed, like the frequency override.
    grid_voltage_override_pu: Option<f64>,
    /// The observation dispatch's per-run warn-once gates (the
    /// actor-telemetry fallbacks): the run's own state, fresh with the
    /// dwelling, never a process global shared across runs or threads.
    observation_warn_once: ObservationWarnOnce,
    /// Output config retained for schema rebuilds when equipment changes.
    reports: Vec<hares_input::ReportSpec>,
    /// Whether the run requested the diagnostics report: the diagnostics
    /// variables join the schema and the row plan, and the per-step
    /// diagnostics recording runs. Without it the run pays nothing for
    /// them.
    diagnostics: bool,
    output_chunk_size: usize,
    /// Simulation config retained for output-schema rebuilds when equipment
    /// changes: the incremental metrics calculator re-initializes against
    /// the rebuilt schema.
    sim_config: SimulationConfig,
    /// The input records the parse read, carried to the run's provenance.
    /// `None` when the dwelling was built from pre-parsed data whose files
    /// the parse did not read (the synthetic TOML dwellings).
    inputs: Option<hares_input::InputRecords>,
    #[cfg(feature = "profiling")]
    profiling: DwellingProfilingSummary,
    /// Run-total per-actor scheduler-entry timings (one slot per registered
    /// actor, rebuilt by every roster change with the actor list);
    /// read once by `profiling_summary()`, never cleared per step.
    #[cfg(feature = "profiling")]
    actor_timings: ActorTimings,
    #[cfg(feature = "observe")]
    observer_buf: Option<ObserverBuffer>,
    /// The observe build's pre-step port snapshot: one persistent buffer
    /// the step's per-equipment diffs read and re-write in place. The
    /// step fills it once at the step start (the first observed step
    /// allocates its Vecs; every step after reuses them through
    /// [`PortSlots::copy_into`]) and re-writes it after every
    /// equipment's step, so the per-equipment port re-clones are gone.
    #[cfg(feature = "observe")]
    port_snapshot_buf: PortSlots,
    /// Per-actor telemetry key lists, cached at the actor's first
    /// observed push: the key set is frozen at the telemetry's seal, so
    /// the collected list is a pure function of frozen state and its Arc
    /// clones per step. An unsealed telemetry never caches (its key set
    /// could still grow). Parallel to `actors`; rebuilt when the actor
    /// count changes.
    #[cfg(feature = "observe")]
    actor_key_cache: Vec<Option<crate::observer::ActorTelemetryKeys>>,
    /// Accumulates per-step data for post-hoc diagnostic checks (unmet hours,
    /// short-cycling, freezing excursions, simultaneous heating/cooling).
    /// Evaluated at end-of-run by `run_post_hoc_checks()`.
    #[cfg(feature = "observe")]
    diagnostic_accum: Option<DiagnosticAccumulator>,
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    envelope_diagnostics: EnvelopeDiagnostics,
    /// The run's clamp census: the counted physics clamps the run
    /// applied, per site, drained per step from the recording thread's
    /// tally. The census's scope is the per-step value clamps whose
    /// clamped result is delivered; the excluded classes and their
    /// members are the Hardening 18 entry's scope table. Diagnostics
    /// only: the census surfaces through the dwelling's `clamp_census`
    /// accessor, never the run result's health totals or the output
    /// frames.
    #[cfg(feature = "observe")]
    clamp_census: hares_types::clamp_census::ClampCensus,
}

/// Borrowed view of per-step actor-interest filter state passed to
/// `Dwelling::interest_triggered`. Groups the shift-register zone-temp maps,
/// the previous price signal, equipment mode snapshot, and the equipment
/// metadata needed to resolve `DispatchTarget` references into a single
/// argument so the hot-loop call site stays readable.
struct InterestFilterState<'a> {
    /// Step N-1 zone temperatures (used as first-step sentinel for PriceSignalChange).
    prev_zone_temps: &'a HashMap<ZoneId, f64>,
    /// Step N-2 zone temperatures (used for the actual ZoneTemperatureDelta comparison).
    prior_zone_temps: &'a HashMap<ZoneId, f64>,
    prev_price_signal: &'a PriceSignal,
    prev_equipment_modes: &'a HashMap<EquipmentId, Option<OperatingMode>>,
    equipment_id_by_name: &'a HashMap<String, EquipmentId>,
    equipment: &'a [Box<dyn Equipment>],
}

/// Borrowed paths of the ResStock-style input files for the
/// [`Dwelling::from_hpxml`] constructor family, grouped so the constructors
/// take one coherent source bundle.
pub struct HpxmlInputs<'a> {
    pub hpxml_path: &'a Path,
    pub schedule_path: &'a Path,
    pub weather_path: &'a Path,
}

impl Dwelling {
    /// Builds a dwelling from HPXML + schedule/weather paths and simulation config.
    ///
    /// The one construction path: the blueprint is parsed and frozen once
    /// (every input parsed exactly once), then the dwelling builds from
    /// it. Two configs sharing an input file or file content share the
    /// parse through the blueprint's handles.
    pub fn from_config(config: DwellingConfig) -> Result<Self> {
        let blueprint = DwellingBlueprint::from_config(config)?;
        blueprint.build()
    }

    /// Builds a dwelling directly from ResStock-style input files.
    ///
    /// The dwelling reads the defaults tree at `defaults`: an equipment
    /// whose schedule source is missing otherwise (no schedule column, no
    /// HPXML fractions) takes its default profile from there.
    ///
    /// The built config carries no reports: nothing is recorded and no file
    /// is written unless a report is requested.
    #[allow(clippy::too_many_arguments)]
    pub fn from_hpxml(
        hpxml_path: &Path,
        schedule_path: &Path,
        weather_path: &Path,
        start_time: DateTime<FixedOffset>,
        time_res: Duration,
        duration: Duration,
        overrides: Option<Value>,
        defaults: &Path,
    ) -> Result<Self> {
        Self::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path,
                schedule_path,
                weather_path,
            },
            start_time,
            time_res,
            duration,
            overrides,
            Vec::new(),
            defaults.to_path_buf(),
        )
    }

    /// [`Self::from_hpxml`] with the run's reports, for callers that read
    /// the run's frames or files.
    ///
    /// `defaults_path` feeds `DwellingConfig.defaults`: the default
    /// schedule profiles load from there, and equipment whose schedule source
    /// is missing otherwise (no schedule column, no HPXML fractions) errors.
    /// The BEopt example schedule this constructor family is tested with does
    /// not name every mapped column, so the warmup regression passes the
    /// repo's shipped defaults directory.
    pub fn from_hpxml_with_reports(
        inputs: HpxmlInputs<'_>,
        start_time: DateTime<FixedOffset>,
        time_res: Duration,
        duration: Duration,
        overrides: Option<Value>,
        reports: Vec<hares_input::ReportSpec>,
        defaults_path: PathBuf,
    ) -> Result<Self> {
        let HpxmlInputs {
            hpxml_path,
            schedule_path,
            weather_path,
        } = inputs;
        let sim_config = SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time,
            duration,
            time_res,
            reports,
            diagnostics: false,
            metrics: false,
            output_chunk_size: 10_000,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: hares_input::SiteLocationOverride::default(),
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::default(),
            strict_envelope_lut: false,
        };

        let config = DwellingConfig {
            hpxml: InputSource::Path(hpxml_path.to_path_buf()),
            schedule: Some(InputSource::Path(schedule_path.to_path_buf())),
            weather: WeatherInput::Path(weather_path.to_path_buf()),
            defaults: DefaultsSource::directory(defaults_path),
            settings: DwellingSettings::new(sim_config, overrides, 0, None),
        };
        Self::from_config(config)
    }

    /// OCHRE-compatible constructor from kwargs.
    pub fn from_ochre_kwargs(kwargs: HashMap<String, Value>, defaults: &Path) -> Result<Self> {
        let hpxml_path = required_path(&kwargs, "hpxml_file")?;
        let schedule_path = required_path(&kwargs, "hpxml_schedule_file")?;
        let weather_path = required_path(&kwargs, "weather_file")?;
        let start_time = required_datetime(&kwargs, "start_time")?;
        let time_res = required_duration(&kwargs, "time_res")?;
        let duration = required_duration(&kwargs, "duration")?;
        let overrides = kwargs.get("Equipment").cloned();

        Self::from_hpxml(
            &hpxml_path,
            &schedule_path,
            &weather_path,
            start_time,
            time_res,
            duration,
            overrides,
            defaults,
        )
    }

    /// Constructor for synthetic TOML dwelling definitions (BESTEST-style inputs).
    pub fn from_toml_config(path: &Path) -> Result<Self> {
        Self::from_toml_config_with_reports(path, None)
    }

    /// Constructor for synthetic TOML dwelling definitions with optional
    /// output-write override.
    pub fn from_toml_config_with_reports(
        path: &Path,
        reports_override: Option<Vec<hares_input::ReportSpec>>,
    ) -> Result<Self> {
        Self::from_toml_config_with_interior_lwr_method_inner(
            path,
            reports_override,
            hares_envelope::InteriorLwrMethod::StarMesh,
        )
    }

    /// The residual-attribution study's explicit interior-LWR construction:
    /// the same synthetic-TOML path, building the named method instead of
    /// the production StarMesh selection. Feature `experimental-scriptf`
    /// only: no production constructor, config field, schema surface or
    /// TOML key reaches this path, the production default is the
    /// solver-builder's StarMesh constant in every build configuration,
    /// and a run built here is experiment-only (the study's arms record
    /// it; no production number moves).
    ///
    /// # Errors
    ///
    /// [`HaresError`] exactly as `from_toml_config_with_reports` returns,
    /// plus nothing: the method selection adds no validation of its own.
    #[cfg(feature = "experimental-scriptf")]
    pub fn from_toml_config_with_interior_lwr_method(
        path: &Path,
        reports_override: Option<Vec<hares_input::ReportSpec>>,
        method: hares_envelope::InteriorLwrMethod,
    ) -> Result<Self> {
        Self::from_toml_config_with_interior_lwr_method_inner(path, reports_override, method)
    }

    /// The synthetic-TOML construction both the production wrapper and the
    /// study's experimental constructor share, with the interior-LWR
    /// method the assembly bakes in passed through. Without the
    /// `experimental-scriptf` feature the method is dropped at the
    /// builder: the production selection is the solver-builder's constant.
    fn from_toml_config_with_interior_lwr_method_inner(
        path: &Path,
        reports_override: Option<Vec<hares_input::ReportSpec>>,
        method: hares_envelope::InteriorLwrMethod,
    ) -> Result<Self> {
        let toml_str = std::fs::read_to_string(path)
            .map_err(|err| HaresError::Io(format!("failed to read TOML config: {err}")))?;
        // Removed keys are rejected before deserialising, from the removed-keys
        // table every surface consults: the file's top level is the dwelling
        // table (its own message naming the surface), its [simulation] table
        // a simulation config (the same message the Python keyword surface
        // raises for the same key).
        let table: toml::Table = toml::from_str(&toml_str)
            .map_err(|err| HaresError::Io(format!("failed to parse TOML config: {err}")))?;
        hares_input::check_removed_toml_keys(
            &table,
            hares_input::KeyScope::DwellingTable,
            "the dwelling table",
        )
        .map_err(|err| HaresError::Io(err.to_string()))?;
        let sim_table = table
            .get("simulation")
            .and_then(|v| v.as_table())
            .ok_or_else(|| HaresError::Io("TOML config has no [simulation] table".to_string()))?;
        for key in sim_table.keys() {
            if let Some(message) =
                hares_input::removed_key_message(hares_input::KeyScope::SimulationConfig, key)
            {
                return Err(HaresError::Io(message));
            }
        }
        // The synthetic [event_load] table's keys are checked against the
        // removed-keys table before the deserialisation, so the old power
        // spellings name their replacements instead of failing as unknown
        // fields (the equipment raw-key scope, the rows the event load's
        // own boundary reads).
        if let Some(event_load) = table.get("event_load").and_then(|v| v.as_table()) {
            for key in event_load.keys() {
                if let Some(message) = hares_input::removed_key_message(
                    hares_input::KeyScope::EquipmentConfig,
                    &format!("EventBasedLoad.{key}"),
                ) {
                    return Err(HaresError::Io(message));
                }
            }
        }
        let mut config: SyntheticTomlConfig = toml::from_str(&toml_str)
            .map_err(|err| HaresError::Io(format!("failed to parse TOML config: {err}")))?;
        if let Some(reports) = reports_override {
            config.simulation.reports = reports;
        }
        config
            .simulation
            .validate()
            .map_err(|err| HaresError::Io(err.to_string()))?;

        let schedule_result = build_synthetic_schedule(&config)?;
        let hpxml_building = build_synthetic_building(
            &config,
            schedule_result.event_window_schedule_col,
            schedule_result.event_probability_schedule_col,
            schedule_result.ventilation_flow_schedule_col,
        )?;
        let weather = build_synthetic_weather(&config, path)?;
        // The `[natural_ventilation]` table, resolved into the canonical
        // control config and stored under the reserved override key so the
        // synthetic path shares the HPXML assembly and read-back exactly. A
        // canonical `overrides.natural_ventilation` beside the table is a
        // conflicting declaration, rejected rather than silently overridden.
        let natural_ventilation = synthetic_natural_ventilation_control(
            &config,
            schedule_result.natural_ventilation_schedule_col,
        )?;
        if natural_ventilation.is_some()
            && config
                .overrides
                .as_ref()
                .and_then(|root| root.get(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY))
                .is_some()
        {
            return Err(HaresError::Dwelling(format!(
                "the synthetic [natural_ventilation] table and overrides.{} are mutually \
                 exclusive; declare one",
                hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
            )));
        }
        let mut settings = DwellingSettings::new(
            config.simulation.clone(),
            config.overrides.clone(),
            config.building_id.unwrap_or(0),
            None,
        );
        if let Some(control) = &natural_ventilation {
            settings.set_natural_ventilation_override(Some(control))?;
        }
        let dwelling_config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(path.to_path_buf()),
            // The synthetic schedule is built below from the TOML definition
            // and handed to the builder directly; the config's schedule
            // source is never read on this path.
            schedule: None,
            weather: hares_input::WeatherInput::Path(path.to_path_buf()),
            // The defaults field is never read on this path: the inputs
            // below are assembled from parts around the empty handle, so
            // the field records the empty base no file is read from.
            defaults: hares_input::DefaultsSource::directory(PathBuf::new()),
            settings,
        };

        // The synthetic dwelling's inputs are fully explicit: its envelope
        // defines its own layer stack and its schedule carries its own
        // columns, so no defaults store is consulted. The empty store is
        // declared here, the typed way: no setup reaches an empty
        // store through a missing file: a defaults load failure is an
        // error naming the path.
        let effective_zone = hpxml_building.climate_zone_iecc.clone();
        let inputs = hares_input::ParsedInputs::from_parts_with_zone(
            Arc::new(hares_input::ParsedHpxml::from_building(hpxml_building)),
            Arc::new(hares_input::ParsedSchedule::from_series(
                schedule_result.schedule,
            )),
            Arc::new(hares_input::ParsedWeather::from_series(weather)),
            Arc::new(hares_input::ParsedDefaults::empty()),
            effective_zone,
        );
        let builder = DwellingBlueprintBuilder::new(inputs, dwelling_config.settings.clone())?;
        // The method override exists only behind the study's feature; the
        // production path freezes the builder's StarMesh default (the
        // solver-builder's selection, untouched).
        #[cfg(feature = "experimental-scriptf")]
        let builder = {
            let mut builder = builder;
            builder.experimental_interior_lwr_method = method;
            builder
        };
        #[cfg(not(feature = "experimental-scriptf"))]
        {
            let _ = method;
        }
        let blueprint = builder.freeze()?;
        build_from_blueprint(&blueprint)
    }

    /// PV panel defaults loaded from `defaults/pv/*.toml`, keyed by file stem.
    /// Returns an empty map when no panel specs were loaded.
    pub fn pv_panel_defaults(&self) -> &HashMap<String, PvPanelDefaults> {
        &self.pv_panel_defaults
    }

    /// The blueprint the dwelling was built from: the parsed-input handles
    /// every build of the blueprint shares (the shared parses), and the
    /// state every build clones.
    #[must_use]
    pub fn blueprint(&self) -> &Arc<DwellingBlueprint> {
        &self.blueprint
    }

    /// The resolved model, moved out: the read-back a validate-only
    /// assembly takes before the dwelling it ran on is dropped.
    pub(crate) fn into_resolved_model(self) -> crate::resolved::ResolvedModel {
        self.resolved
    }
}

/// The number of steps a 24-hour day holds at the run's resolution,
/// computed in milliseconds so a sub-second resolution is measured as
/// itself instead of truncating to zero or one second. The day divides
/// into whole steps only when the resolution is a positive whole number
/// of seconds that divides the day exactly; anything else is a
/// construction error naming the resolution. The day-over-day comparisons
/// that address a day by its step count (warm-up's convergence check, the
/// forcing horizon's warm-up floor) would read misaligned windows on any
/// other resolution.
pub(crate) fn steps_per_day_exact(time_res_ms: i64) -> Result<u64> {
    if time_res_ms <= 0 || time_res_ms % 1000 != 0 {
        return Err(HaresError::Dwelling(format!(
            "time resolution {time_res_ms} ms is not a positive whole number of seconds: \
             the day's step count must be exact"
        )));
    }
    let res_secs = u64::try_from(time_res_ms / 1000).map_err(|_| {
        HaresError::Dwelling(format!("time resolution {time_res_ms} ms is out of range"))
    })?;
    match (24u64 * 3600).checked_div(res_secs) {
        Some(steps) if steps > 0 => Ok(steps),
        _ => Err(HaresError::Dwelling(format!(
            "time resolution {res_secs} s does not divide the 24-hour day into whole steps"
        ))),
    }
}

/// The horizon rule for the shared forcing table: every step index a run
/// can read. Warm-up replays the first day and the production run restarts
/// the clock, so a warm-up run's horizon is its duration's steps and at
/// least one day's; without warm-up it is the duration's steps alone. The
/// step counts match the clock's own (`SimClock::total_steps`, and
/// `run_warmup_converged`'s per-day count). A resolution that cannot
/// divide the day into whole steps raises the construction error
/// `steps_per_day_exact` names.
fn forcing_horizon_steps(duration: Duration, time_res: StdDuration, warmup: bool) -> Result<u64> {
    let time_res_ms = i64::try_from(time_res.as_millis()).map_err(|_| {
        HaresError::Dwelling(format!(
            "time resolution {} ms is out of range",
            time_res.as_millis()
        ))
    })?;
    let steps_per_day = steps_per_day_exact(time_res_ms)?;
    let duration_steps =
        u64::try_from(duration.num_milliseconds()).unwrap_or(0) / time_res_ms as u64;
    if !warmup {
        return Ok(duration_steps);
    }
    Ok(duration_steps.max(steps_per_day))
}

pub(crate) fn build_from_blueprint(bp: &Arc<DwellingBlueprint>) -> Result<Dwelling> {
    let mut warnings = WarningLog::new();
    // Construction-time warnings first, in report order: the blueprint's
    // HPXML parse warnings, then its equipment-resolution warnings. The
    // schedule-injection warnings and each equipment's `init` warnings join
    // them in the body below, in that order. The log is filled before the
    // body runs so every failure path below can emit it.
    for warning in &bp.equipment_warnings {
        warnings.push_warning(warning.clone());
    }
    let result = build_from_blueprint_inner(bp, &mut warnings);
    if let Err(err) = &result {
        // A construction failure names what broke; the accumulated
        // warnings are the context that led there. Emit each stored entry
        // (the WarningLog's own formatting) so the error never arrives
        // without its history; the success path keeps the log in the
        // dwelling instead.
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
    }
    result
}

fn build_from_blueprint_with_seed(
    bp: &Arc<DwellingBlueprint>,
    settings: &DwellingSettings,
    master_seed: u64,
) -> Result<Dwelling> {
    let mut warnings = WarningLog::new();
    for warning in &bp.equipment_warnings {
        warnings.push_warning(warning.clone());
    }
    let result = build_from_blueprint_inner_with_seed(bp, settings, master_seed, &mut warnings);
    if let Err(err) = &result {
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
    }
    result
}

fn build_from_blueprint_inner(
    bp: &Arc<DwellingBlueprint>,
    warnings: &mut WarningLog,
) -> Result<Dwelling> {
    build_from_blueprint_inner_with_seed(
        bp,
        &bp.settings,
        bp.settings.sim_config.master_seed,
        warnings,
    )
}

fn build_from_blueprint_inner_with_seed(
    bp: &Arc<DwellingBlueprint>,
    settings: &DwellingSettings,
    master_seed: u64,
    warnings: &mut WarningLog,
) -> Result<Dwelling> {
    let mut dwelling = assemble_from_blueprint_with_seed(bp, settings, master_seed, warnings)?;

    if let Some(warmup_config) = settings.sim_config.warmup.config() {
        #[cfg(feature = "observe")]
        let rng_word_pos_before = dwelling.rng.get_word_pos();
        let production_state = WarmupRunner::capture_production_state(&dwelling)?;

        match WarmupRunner::run_silent(&mut dwelling, warmup_config) {
            Err(err) => {
                // The dwelling is about to be dropped carrying the
                // accumulated warning log; emit it so this failure carries
                // the context that led here.
                for entry in dwelling.take_warnings() {
                    tracing::warn!("{entry}");
                }
                return Err(err);
            }
            #[cfg(feature = "observe")]
            Ok(iterations) => tracing::debug!(
                warmup_iterations = iterations,
                rng_word_pos_delta =
                    (dwelling.rng.get_word_pos() as i128) - (rng_word_pos_before as i128),
                "warmup complete; restoring the RNG for production-phase reproducibility"
            ),
            #[cfg(not(feature = "observe"))]
            Ok(_) => {}
        }

        WarmupRunner::restore_production_state(&mut dwelling, production_state)?;

        let clock = SimClock::new(
            bp.local_start,
            settings.sim_config.time_res,
            settings.sim_config.duration,
        );
        let mut clock = clock;
        clock.dst_rule = bp.dst_rule;
        // The weather-year rule's Feb 29 skip: the clock steps from the
        // last step of Feb 28 to Mar 1 00:00 when the day is not
        // simulated (the typical rule over a file without Feb 29
        // records), and the run's step count is the calendar steps less
        // the skipped day's.
        clock.skip_feb29 = settings
            .sim_config
            .weather_year
            .skips_feb29(&bp.inputs.weather.series());
        dwelling.clock = clock;
    } else {
        tracing::warn!(
            bldg_id = settings.bldg_id,
            "warmup is disabled: no warm-up period will run; \
             this produces biased heat-transfer predictions for heavyweight \
             construction. The default warm-up converges by the EnergyPlus \
             criteria; warmup = \"disabled\" opts out."
        );
    }

    Ok(dwelling)
}

/// The build's assembly phase: every construction-time check, the resolved
/// model computed, the equipment initialised and the built-in actors
/// registered. No warm-up and no step: `DwellingBlueprint::validate` and
/// `DwellingBlueprint::catalogue` run this alone, and the build runs its
/// warm-up on the dwelling this returns.
fn assemble_from_blueprint_with_seed(
    bp: &Arc<DwellingBlueprint>,
    settings: &DwellingSettings,
    master_seed: u64,
    warnings: &mut WarningLog,
) -> Result<Dwelling> {
    let site_location = bp.site_location;
    let local_start = bp.local_start;
    let defaults = bp.inputs.defaults.store();
    let config = settings;
    // The rng: the blueprint's own (the master seed and scenario the
    // blueprint froze with), or the seed given (the reset's), derived the
    // same way: the scenario-mixed derivation with the blueprint's own
    // scenario, the episode seed in the master-seed position.
    let rng = if master_seed == bp.settings.sim_config.master_seed {
        bp.rng.clone()
    } else {
        derive_dwelling_rng_scenario(master_seed, config.sim_config.scenario_seed, config.bldg_id)
    };
    // The input records the parse read, carried to the run's provenance:
    // the parse's own records, `None` when the parse read no file.
    let inputs = bp.input_records.clone();

    let mut equipment_specs = bp.equipment_specs.clone();
    // The random-stream identity is captured before instance naming, which
    // numbers same-class specs by their order and so is not a stable
    // identity for a random stream.
    let mut rng_identities: Vec<String> = equipment_specs.iter().map(rng_identity).collect();
    // Canonical instance names are assigned before the battery-control,
    // PV surface/roof and flue passes below, so a blueprint-added duplicate
    // spec (a second Battery) already reads as "Battery #2" when those
    // passes and the override-target validation inspect it.
    hares_input::hpxml::equipment::assign_instance_names(&mut equipment_specs);
    // The DX equipment's autosize deferral, captured index-aligned before
    // the autosizing below removes the flags: the built dwelling's stage
    // tables still report that the capacity was deferred. Schedule injection
    // below may append a spec, so both aligned vectors are extended over the
    // appended specs before construction; the specs are otherwise mutated in
    // place, never reordered, so the index alignment holds.
    let mut hvac_autosize: Vec<bool> = equipment_specs
        .iter()
        .map(hares_input::declares_autosize)
        .collect();

    let clock = SimClock::new(
        local_start,
        config.sim_config.time_res,
        config.sim_config.duration + bp.init_chrono,
    );
    let mut clock = clock;
    clock.dst_rule = bp.dst_rule;
    // The weather-year rule's Feb 29 skip, shared by production and by
    // warm-up's replay when the replay crosses the skipped date.
    clock.skip_feb29 = config
        .sim_config
        .weather_year
        .skips_feb29(&bp.inputs.weather.series());

    let mut environment = EnvironmentManager::new_shared(
        &bp.inputs.weather,
        (*bp.resampled_schedule).clone(),
        &bp.building,
        bp.time_res,
        local_start,
        &bp.site_location,
        EnvironmentInitOptions {
            dst_rule: bp.dst_rule,
            initial_rng: Some(rng.clone()),
            setpoint_deadband_c: config.sim_config.setpoint_deadband_c,
            horizon_steps: Some(forcing_horizon_steps(
                config.sim_config.duration,
                bp.time_res,
                config.sim_config.warmup.config().is_some(),
            )?),
            first_hour_interpolation: config.sim_config.first_hour_interpolation,
            weather_year: config.sim_config.weather_year,
            grid: config.sim_config.grid,
        },
    )
    .map_err(|err| HaresError::Io(format!("environment initialization failed: {err}")))?;

    // The explicitly timestamped schedule's coverage of production and any
    // warm-up replay: a file that cannot cover the half-open span is addressed
    // cyclically from its first timestamp and wraps, which the caller must
    // see once. Derive the production span from one step past the final
    // simulated step's mapped read rather than assuming the raw calendar end:
    // a run whose raw end falls within the typical-year Feb 29 skip stops
    // before that day. Warm-up
    // replays a full day's steps, so its coverage can extend past the mapped
    // production end when the replay crosses the skipped date.
    let mut production_clock = clock.clone();
    production_clock.duration = config.sim_config.duration;
    let mapped_production_end =
        production_clock.mapped_end_for_steps(production_clock.total_steps());
    let coverage_end = if bp.init_chrono > Duration::zero() {
        let replay_steps = steps_per_day_exact(config.sim_config.time_res.num_milliseconds())?;
        // Coverage ends after the last actual read, not at the next
        // advanceable clock position. When Feb 29 starts exactly after the
        // final read, the latter maps past the skipped day and would demand
        // coverage for a day the replay never reads.
        let replay_end = mapped_production_end.max(clock.mapped_end_for_steps(replay_steps));
        // The assembly clock must be able to advance every one of the
        // replay's steps: a skipped Feb 29 inside the span can leave
        // duration + init_chrono shorter than one mapped replay day, and a
        // clock that cannot hold the replay would fail a replay step once
        // `current_step >= total_steps` with
        // `Simulation("simulation already reached configured end")`. Widen
        // the horizon to the coverage span's end
        // (the time-domain analogue of `forcing_horizon_steps`' day floor
        // above); production reads a fresh clock, so nothing else moves.
        // The branch condition agrees with `forcing_horizon_steps`' warm-up
        // arm: `init_chrono` is non-zero exactly when warm-up is configured.
        let replay_span = replay_end - local_start;
        if replay_span > clock.duration {
            clock.duration = replay_span;
        }
        replay_end
    } else {
        mapped_production_end
    };
    if let Some(warning) = bp
        .resampled_schedule
        .coverage_warning(local_start, coverage_end)
    {
        warnings.push_warning(warning);
    }

    // Reused scratch for the per-equipment drains below and in the step
    // loop: a step in which no equipment warns allocates nothing.
    let mut init_warning_scratch: Vec<Warning> = Vec::new();

    // ── WH typed_config debug assertion ─────────────────────────────────
    // WH specs with autosize_water_heater = true will have typed_config = None
    // here because autosizing hasn't run yet; it runs later and rebuilds the
    // typed_config before schedule injection consumes it.
    #[cfg(debug_assertions)]
    for spec in &equipment_specs {
        if matches!(
            spec.name.as_str(),
            "Electric Resistance Water Heater"
                | "Gas Water Heater"
                | "Heat Pump Water Heater"
                | "Tankless Water Heater"
                | "Gas Tankless Water Heater"
        ) {
            let will_be_autosized = spec
                .parameters
                .get("autosize_water_heater")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !will_be_autosized {
                assert!(
                    spec.typed_config.is_some(),
                    "WH spec '{}' has no typed_config — schedule injection will panic",
                    spec.name
                );
            }
        }
    }

    // Centralized fluid loop ID allocation — must run after wiring
    // (resolve_loop_wiring, inside resolve_equipment) and before
    // equipment construction so every instance receives a unique
    // loop ID above the wired range.
    loop_allocator::allocate_loop_ids(&mut equipment_specs)?;

    // The dwelling-level override map, materialized here so PV assembly
    // reads the same post-override config equipment construction and init
    // read below.
    let override_root = config
        .overrides
        .clone()
        .unwrap_or_else(|| Value::Object(Map::new()));

    // An HPXML battery whose control cannot be resolved is a construction
    // error naming the input, not a silent default control: the merged
    // config's `bms_mode` is the one declaration assembly can see, and a
    // battery without one would idle for the whole run. Validated before the
    // PV assembly reads every battery's merged config (a hybrid's `dc_pv`
    // block), so a malformed battery still fails with its HPXML identity
    // rather than a bare typed-config error.
    conversions::validate_battery_controls(
        &equipment_specs,
        &override_root,
        &bp.inputs.hpxml.record().display(),
    )?;

    // Register PV surfaces with the environment so Perez irradiance is
    // computed for PV orientations (which may not match any envelope surface).
    register_pv_surfaces(&equipment_specs, &mut environment, &override_root)?;

    // Auto-attach PV arrays to the closest matching roof surface and
    // register shading coverage on attached roofs. The roof's orientation
    // is the one the environment registered for it, so the match and the
    // scaled surface agree.
    let surface_geometry: Vec<_> = environment.surface_geometry().to_vec();
    attach_pv_to_roofs(
        &mut equipment_specs,
        &bp.building,
        &surface_geometry,
        warnings,
        &override_root,
    )?;
    register_pv_roof_shading(
        &equipment_specs,
        &bp.building,
        &surface_geometry,
        &mut environment,
        &override_root,
    )?;

    let initial_env = environment.update(&clock, &[])?;

    // The initial zone humidity's derivation is a documented init rule, not
    // an input defect: it is captured for observability (like the AIM-2
    // coefficients), never as a run warning the consumer gates would carry
    // on every home.
    #[cfg(feature = "observe")]
    tracing::info!(
        target: "observe",
        column = "initial_zone_humidity_ratio",
        humidity_ratio = initial_env.weather.outdoor_humidity_ratio,
        "initial zone humidity ratio taken from the weather's outdoor humidity \
         ratio at initialization (the EnergyPlus zone init, \
         HeatBalanceSurfaceManager.cc:2418-2419)"
    );

    for warning in conversions::envelope_input_warnings(&bp.building)? {
        warnings.push_warning(warning);
    }
    // The envelope scales, extracted and validated at the assembly
    // boundary: the reserved `envelope` override's two factors, unit until
    // a caller names them.
    let envelope_scales = conversions::extract_envelope_scales(config.overrides.as_ref())?;
    // The natural-ventilation override, extracted and validated at the same
    // assembly boundary: the operable-window control policy the solver's
    // apertures are built under.
    let natural_ventilation =
        conversions::extract_natural_ventilation_control(config.overrides.as_ref())?;
    // The interior-LWR method: the production selection is the
    // solver-builder's StarMesh constant. The residual-attribution study's
    // explicit construction (the `experimental-scriptf` feature) may name
    // ScriptF; nothing else reaches this selection, and no config field
    // or TOML key carries it.
    #[cfg(feature = "experimental-scriptf")]
    let interior_lwr_method = bp.experimental_interior_lwr_method;
    #[cfg(not(feature = "experimental-scriptf"))]
    let interior_lwr_method = hares_envelope::InteriorLwrMethod::StarMesh;
    let solvers = build_default_solvers(
        &initial_env,
        &config.sim_config,
        solver_builder::SolverInputs {
            building: &bp.building,
            defaults: &defaults,
            weather_avgs: &bp.weather_avgs,
            equipment_specs: &equipment_specs,
            overrides: config.overrides.as_ref(),
            natural_ventilation: natural_ventilation.as_ref(),
            site_elevation_m: site_location.elevation_m,
            envelope_scales: &envelope_scales,
            interior_lwr_method,
        },
        warnings,
    )?;

    // ── Zone thermal capacitances for EBM ─────────────────────────────────
    //
    // The envelope solver's zone capacitances [J/K] injected into each
    // HVAC equipment's config before init() so the equivalent battery
    // model can compute energy state and baseline power from the
    // building's actual thermal mass. The config holds SI (J/K); the
    // HVAC core converts to its kWh/K working value once at its copy.
    let zone_cap_j_per_k: HashMap<ZoneId, f64> = solvers
        .zone_capacitances_j_k
        .iter()
        .map(|(zone_id, cap_j_k)| (*zone_id, *cap_j_k))
        .collect();

    // ── Autosize HVAC capacities at design conditions ──────────────────────
    //
    // When HPXML omits HeatingCapacity/CoolingCapacity, compute the required
    // capacity from the building's thermal envelope model at ASHRAE design
    // outdoor conditions. Uses EPW "Extremes" header (preferred) or ASHRAE 152
    // climate station lookup (fallback).
    //
    // Must run after the thermal solver is built (it needs the RC model) and
    // before equipment creation (it sets capacities on equipment specs).
    // ACCA Manual S-2017 oversizing factors applied: 1.4x heating, 1.15x cooling.
    {
        let duct_params = hares_input::hpxml::resolve_hvac::compute_duct_dse_params(
            &bp.building,
            Some(&site_location),
        )
        .map_err(|e| HaresError::Dwelling(format!("autosizing: duct DSE parameters: {e}")))?;

        let indoor_zone = solvers.thermal.config().indoor_zone_id;

        let ctx = crate::dwelling::autosize::AutosizeContext {
            design_conditions: bp.design_conditions,
            weather_lat: site_location.latitude_deg,
            weather_lon: site_location.longitude_deg,
            weather_elevation_m: site_location.elevation_m,
            duct_params,
            internal_gains_w: 0.0,
            internal_gains_latent_w: 0.0,
        };

        crate::dwelling::autosize::autosize_equipment_capacities(
            &mut equipment_specs,
            &solvers.thermal,
            &ctx,
            &bp.building,
            indoor_zone,
        )?;
    }

    // ── Autosize water heater capacities ────────────────────────────────
    //
    // When HPXML water heaters omit HeatingCapacity or TankVolume, size the
    // missing values. Electric-resistance, gas, and indirect tanks use the
    // First-Hour Rating methodology (DOE 10 CFR Part 430 Subpart B Appendix E);
    // heat pump water heaters size the compressor from effective rated COP.
    // Tank volume is sized by bedroom count when omitted.
    //
    // Runs after HVAC autosizing (no dependency between them) and before
    // equipment creation.
    {
        // FHR sizing by bedroom count is a structural property (number of
        // bedrooms), not an occupancy proxy. The occupancy-adjusted bedroom
        // count used by parse_avg_water_draw_and_bedrooms for draw estimation
        // is intentionally NOT used here so the structural count drives the
        // per-bedroom FHR values (DOE 10 CFR Part 430 App E test procedure
        // bases sizing on the dwelling, not on occupancy).
        let n_bedrooms =
            hares_input::hpxml::extract_bedroom_count(&bp.building, config.patches.as_ref())
                .map_err(|err| HaresError::Dwelling(format!("water heater autosizing: {err}")))?;
        crate::dwelling::autosize::autosize_water_heater_capacities(
            &mut equipment_specs,
            Some(n_bedrooms),
            initial_env.weather.mains_temp_c,
        )?;
    }

    // Enable ideal HVAC on the indoor zone when both heating AND cooling
    // setpoints are configured -- the thermal solver back-calculates the exact
    // load needed to maintain the setpoint at each timestep.
    let mut schedule_warnings: Vec<hares_types::Warning> = Vec::new();
    // The unavailable periods zero the schedule columns their table rows
    // apply to, at the schedule's own resolution and before any injection, so
    // the event windows, the design levels and the water heater's draw all
    // read the zeroed columns. The hot-water appliance columns zero through
    // their paired energy-use column's table row. The pre-period columns the
    // call returns hand the injection the basis OpenStudio-HPXML computes
    // its peaks from, so the period removes volume instead of spreading it
    // over the remaining days.
    let pre_period_columns = hares_input::apply_unavailable_periods(
        environment.schedule_mut(),
        &bp.building.unavailable_periods,
    )?;
    let schedule_upsample_factor = environment.schedule_upsample_factor();
    let pre_injection_len = equipment_specs.len();
    hares_input::inject_schedule_into_specs_with_pre_period(
        &mut equipment_specs,
        environment.schedule_mut(),
        pre_period_columns.as_deref(),
        schedule_upsample_factor,
        Some(&bp.inputs.defaults.profiles()),
        &defaults,
        &mut schedule_warnings,
    )?;
    // Schedule injection appends a spec (for example a Microwave column on a
    // home that declared none), so extend both vectors captured before it to
    // stay index-aligned with the final population.
    for spec in &equipment_specs[pre_injection_len..] {
        rng_identities.push(rng_identity(spec));
        hvac_autosize.push(hares_input::declares_autosize(spec));
    }
    for warning in schedule_warnings.drain(..) {
        warnings.push_warning(warning);
    }

    // occupancy_column_idx must be resolved AFTER inject_schedule_into_specs,
    // which may generate an occupancy column from HPXML extension fractions or
    // the default schedule profile when the schedule CSV lacks one.
    let occupancy_column_idx = environment.occupancy_column_idx();

    // Construction-time invariants: run in every build profile.
    {
        for warning in hares_input::check_hvac_setpoint_invariants(&equipment_specs) {
            warnings.push_warning(warning);
        }
        if let Some(warning) = hares_input::check_foundation_zone_invariant(&bp.building) {
            warnings.push_warning(warning);
        }
        let equipment_names: Vec<String> = equipment_specs.iter().map(|s| s.name.clone()).collect();
        check_basement_lighting_foundation(
            &equipment_names,
            bp.building.foundation_name.as_deref(),
        )?;
    }
    // Equipment names whose loads are handled outside the registry (e.g. directly in the
    // simulation loop) -- silently skip them rather than emitting a warning. One
    // declaration serves both the override-key validation and the construction loop.
    const HANDLED_OUTSIDE_REGISTRY: &[&str] = &["Occupancy"];

    // Loud override validation at the assembly boundary where the
    // population is known: an overrides key that matches no equipment name
    // (e.g. an HPXML SystemIdentifier) was previously a silent no-op. Runs
    // before any equipment is constructed so the build fails before
    // side effects, not partway through the population.
    validate_equipment_override_keys(&override_root, &equipment_specs, HANDLED_OUTSIDE_REGISTRY)?;

    // Read number_of_occupants from the Occupancy spec to scale the raw
    // schedule fraction (0–1) into a person count for internal heat gains.
    let has_occupancy_spec;
    let occupancy_scale = match equipment_specs.iter().find(|s| s.name == "Occupancy") {
        Some(spec) => {
            has_occupancy_spec = true;
            let val = spec.parameters.get("number_of_occupants").ok_or_else(|| {
                HaresError::Equipment(
                    "Occupancy spec is missing required key 'number_of_occupants'".into(),
                )
            })?;
            val.as_f64().ok_or_else(|| {
                HaresError::Equipment(format!(
                    "Occupancy 'number_of_occupants' must be a valid number, got: {val}"
                ))
            })?
        }
        None => {
            has_occupancy_spec = false;
            1.0
        }
    };

    // Invariant: number_of_occupants must be non-negative regardless of
    // derivation path (HPXML NumberofResidents, derived from bedrooms, or default).
    // A negative value indicates a data error in the parser or input. The
    // invariant guards physics, so it holds in release builds too:
    // in release a negative count silently gave zero occupant heat.
    if has_occupancy_spec && occupancy_scale < 0.0 {
        return Err(HaresError::Dwelling(format!(
            "Occupancy 'number_of_occupants' must be non-negative; got {}; \
             this indicates a data problem in the HPXML parser's occupant-count \
             derivation",
            occupancy_scale
        )));
    }

    // Invariant: if an Occupancy spec was configured the schedule MUST have an
    // occupancy column. `inject_schedule_into_specs` is responsible for generating
    // the column from HPXML extension fractions or the default profile when the
    // schedule CSV lacks one. Absence of both a column AND schedule fractions on the
    // spec is a data integrity error — either the defaults CSV is missing or the
    // Occupancy spec was created without any schedule data source.
    //
    // An absent Occupancy spec is valid (e.g. BESTEST unconditioned structures).
    // ASHRAE HoF 2021 Ch.18 §18.4 — occupant heat gain is a primary driver of
    // cooling load; silently zeroing it produces a systematic underestimate.
    // The invariant guards physics, so it holds in release builds too.
    if has_occupancy_spec && occupancy_column_idx.is_none() {
        let has_hpxml_fractions = equipment_specs
            .iter()
            .find(|s| s.name == "Occupancy")
            .map(|s| {
                s.parameters.contains_key("weekday_schedule_fractions")
                    || s.parameters.contains_key("weekend_schedule_fractions")
            })
            .unwrap_or(false);
        let detail = if has_hpxml_fractions {
            "Occupancy spec has HPXML extension schedule fractions but the \
             occupancy column was not generated in the schedule timeseries. \
             This is a bug in schedule_resolve::inject_occupancy_schedule — \
             the HPXML profile should have been converted to a schedule column."
        } else {
            "Occupancy spec configured but no occupancy column found in schedule \
             AND no HPXML schedule fractions available on the spec. The default \
             Occupancy profile from Default Schedule Parameters.csv may be missing \
             or unreadable."
        };
        return Err(HaresError::Dwelling(detail.into()));
    }

    // Build zone-to-role map for equipment auto-routing.
    // Maps semantic zone roles (Indoor, Garage, Basement, etc.) to concrete
    // ZoneId values derived from the sorted building zone list. The last
    // zone of a role wins: `appliance_site` in hares-input resolves an
    // appliance's zone by the same rule, so the two never name different
    // zones for one role.
    let zone_map = zone_role_map(&bp.building);

    // Invariant: after zone map construction, verify that every Attic zone's
    // `vented` flag is consistent. By default (no `<Attics>` group in HPXML),
    // attics are vented (ASHRAE 152-2004 default; OCHRE hpxml.py:635 Vented=True).
    // An unvented attic must come from an explicit `<AtticType><Attic><Vented>false`
    // declaration.
    //
    // Known limitation: this block emits observability logs but does not assert.
    // The fix at crates/hares-input/src/hpxml/building.rs (T-0206) makes the
    // `ensure_referenced_zones_exist` / `build_zone_map` divergence structurally
    // impossible — both paths now set `vented: true` for attics — so a runtime
    // assertion would never fire in practice. The `tracing::debug!` log remains as
    // a low-cost diagnostic to confirm attic zone vented status during development.
    #[cfg(debug_assertions)]
    {
        for zone in &bp.building.zones {
            if zone.zone_type == hares_input::hpxml::ZoneType::Attic {
                tracing::debug!(
                    vented = zone.vented,
                    floor_area_m2 = zone.floor_area_m2,
                    "dwelling assembly: Attic zone vented status"
                );
            }
        }
    }

    // Dwelling-assigned equipment identity: inject a unique id into each
    // spec's config channel (raw parameters / typed payload) before
    // construction, so every `EquipmentId`-keyed structure in the dwelling
    // — `equipment_core`, `equipment_id_by_name`, `prev_equipment_modes` —
    // addresses equipment individually instead of collapsing onto a single
    // shared id. Assembly-time only: blueprint callers can add specs after
    // parse, so the population is not final until here.
    hares_input::hpxml::equipment::assign_equipment_ids(&mut equipment_specs);

    let mut setpoints_reconciled_by_equipment: HashMap<
        String,
        Option<Vec<SetpointReconciliation>>,
    > = HashMap::new();

    // The wildcard override is checked against the population as it is
    // built, after autosizing gave the autosized equipment its typed config,
    // so a wildcard parameter is admitted only when some equipment built
    // below reads it.
    {
        let population: Vec<&hares_input::EquipmentSpec> = equipment_specs
            .iter()
            .filter(|s| !HANDLED_OUTSIDE_REGISTRY.contains(&s.name.as_str()))
            .collect();
        validate_wildcard_override(&override_root, &population)?;
    }

    debug_assert_eq!(
        equipment_specs.len(),
        hvac_autosize.len(),
        "the autosize flags are index-aligned with the specs"
    );
    debug_assert_eq!(
        equipment_specs.len(),
        rng_identities.len(),
        "the rng identities are index-aligned with the specs"
    );
    let registry = EquipmentRegistry::new();
    let mut equipment: Vec<Box<dyn Equipment>> = Vec::new();
    let mut equipment_by_rng_stream: HashMap<u64, (String, &str)> = HashMap::new();
    // The service every assembled equipment receives immediately before its
    // `init`: resolved once from the simulation config's grid service, so
    // each item reads the same resolved value.
    let resolved_service = config.sim_config.grid.resolved_service();
    let mut hvac_stage_tables: HashMap<String, hares_input::HvacStageTable> = HashMap::new();
    for ((spec, rng_identity), &autosize) in equipment_specs
        .iter()
        .zip(&rng_identities)
        .zip(&hvac_autosize)
    {
        if HANDLED_OUTSIDE_REGISTRY.contains(&spec.name.as_str()) {
            continue;
        }
        // One config generation per equipment: the merged config (the
        // spec's typed payload with the dwelling-level overrides applied
        // and validated against the typed struct; a blueprint-added spec's
        // own parameters landed in its payload at add time) is what the
        // constructor and `init` both read, so every constructor-time
        // decision sees the same config the step's flows follow.
        let mut merged_cfg = merged_equipment_config(spec, &override_root)?;
        if let Some(table) = hares_input::HvacStageTable::from_spec_and_effective_config(
            spec,
            &merged_cfg,
            autosize,
        )? {
            let display = spec.effective_instance_name();
            hvac_stage_tables.insert(display.to_string(), table);
        }
        // The dwelling identity the schedule-source key derivations key
        // on: the config-stable building id, attached before the
        // constructor and init both read the config, so every conversion
        // site keys its sources on this dwelling.
        merged_cfg.bldg_id = config.bldg_id;
        let mut eq = create_equipment_from_config(&registry, merged_cfg.clone())?;

        // Entrance-1 identity validation runs before `init` so an unassigned
        // id (a malformed explicit `equipment_id` the constructor stamped as
        // the sentinel, an explicit 0, or an injection write that did not
        // land) fails the build as its own error naming the defect on every
        // config channel, not as an init error attributed to whatever the
        // equipment's config otherwise rejected.
        if eq.descriptor().id.0 == 0 {
            return Err(unassigned_equipment_id_rejection(
                spec,
                &eq.descriptor().name,
            ));
        }

        setpoints_reconciled_by_equipment.insert(
            merged_cfg.name.clone(),
            merged_cfg.setpoints_reconciled.clone(),
        );
        // The merged config's surviving schedule tier against the constant
        // the override named: a knowable crossing warns at construction,
        // naming the equipment and both values (the runtime's cross-tier
        // count is the backstop for the schedule kinds this scan cannot
        // read).
        for warning in conversions::cross_tier_setpoint_warnings(&merged_cfg.name, &merged_cfg) {
            warnings.push_warning(warning);
        }
        merged_cfg.zone_map = Some(zone_map.clone());
        if eq.uses_rng_stream() {
            // The reserved stream identities are this assembly's own
            // derivations: the diversity dimensions' prefixed identities
            // and the scenario sampler's, consumed at the blueprint's
            // profile transform and the spec's sampling. An equipment
            // named into one would share that stream's keystream
            // silently, so the build refuses it, naming the identity.
            if rng_identity.starts_with(hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX)
                || rng_identity == hares_types::rng::SCENARIO_SAMPLER_IDENTITY
            {
                return Err(HaresError::Dwelling(format!(
                    "event load '{}' (identity '{rng_identity}') carries a reserved \
                     stream identity: the '{}'-prefixed and the '{}' identities are the \
                     schedule diversity's and the scenario sampler's alone; give the \
                     equipment a different HPXML SystemIdentifier id or instance name",
                    merged_cfg.name,
                    hares_types::rng::SCHEDULE_DIVERSITY_IDENTITY_PREFIX,
                    hares_types::rng::SCENARIO_SAMPLER_IDENTITY,
                )));
            }
            let rng_stream = RngStream::event_load(rng.get_seed(), rng_identity);
            if let Some((other, other_identity)) = equipment_by_rng_stream
                .insert(rng_stream.stream, (merged_cfg.name.clone(), rng_identity))
            {
                return Err(HaresError::Dwelling(format!(
                    "event loads '{other}' (identity '{other_identity}') and '{}' \
                     (identity '{rng_identity}') map to the same random stream; give \
                     each a unique HPXML SystemIdentifier id or instance name",
                    merged_cfg.name
                )));
            }
            merged_cfg.rng_stream = Some(rng_stream);
        }
        // The served zone as HVAC resolves it: the config's zone_id, else
        // the conditioned zone. Only HVAC's equivalent battery model reads
        // the capacitance.
        if let Some(zone_id) = merged_cfg
            .zone_id()?
            .or_else(|| zone_map.get(ZoneRole::Indoor))
            && let Some(&cap) = zone_cap_j_per_k.get(&zone_id)
        {
            merged_cfg.zone_capacitance_j_per_k = cap;
        }
        let init_result =
            initialize_equipment(eq.as_mut(), resolved_service, &merged_cfg, &initial_env);
        // Drain the equipment's init warnings whether init succeeded or not:
        // the warnings were raised before the failure and belong in the log.
        eq.drain_warnings(&mut init_warning_scratch);
        for warning in init_warning_scratch.drain(..) {
            warnings.push_warning(warning);
        }
        // An init failure stops construction for every equipment, HVAC or
        // not: a load the input declares must join the model or the build
        // must fail naming the equipment and the cause. Skipping a
        // non-critical failure would run the dwelling short a declared
        // load while reporting success. A parameter error already names
        // both and keeps its type.
        if let Err(err) = init_result {
            return Err(match err {
                err @ HaresError::InvalidEquipmentParameter { .. } => err,
                err => HaresError::Equipment(format!(
                    "equipment '{}' init failed: {err}",
                    merged_cfg.name
                )),
            });
        }
        equipment.push(eq);
    }

    // The host-equipment factories: invoked once per assembly, after the
    // built-in population is constructed and before the population's
    // identity validation, resolved-model readback, port planning and
    // warm-up, so a factory-created equipment receives the same
    // dwelling-assigned id, electrical service, `init`, and registration a
    // built-in does. A factory must return a fresh, uninitialized
    // equipment; the host layer's single-owner guard enforces it, and the
    // identity assignment below rejects a colliding explicit id.
    {
        let mut next_host_id = equipment
            .iter()
            .map(|eq| eq.descriptor().id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        for factory in &bp.custom_equipment_factories {
            let mut eq = factory()?;
            let name = eq.descriptor().name.clone();
            if equipment.iter().any(|e| e.descriptor().name == name) {
                return Err(HaresError::Equipment(format!(
                    "duplicate equipment name '{name}' is not allowed"
                )));
            }
            // Assign the final id before `init`, so the equipment's own
            // initialization observes its identity and never the unassigned
            // sentinel. The shared identity contract rejects a colliding
            // explicit id and verifies the write.
            next_host_id =
                roster::assign_equipment_identity(eq.as_mut(), &equipment, next_host_id, None)?;
            ensure_host_rng_stream_free(eq.as_ref(), &equipment, None, rng.get_seed())?;
            let init_result = initialize_host_equipment(
                eq.as_mut(),
                zone_map.clone(),
                config.bldg_id,
                rng.get_seed(),
                resolved_service,
                &initial_env,
            );
            // As for built-ins, a failed init's warnings still belong in the
            // construction log: they carry context the host error alone may not.
            eq.drain_warnings(&mut init_warning_scratch);
            for warning in init_warning_scratch.drain(..) {
                warnings.push_warning(warning);
            }
            if let Err(err) = init_result {
                return Err(match err {
                    // A host equipment's own init failure keeps its typed
                    // cause, so the host binding can recover the exception
                    // rather than a flattened config error.
                    err @ HaresError::HostEquipment { .. } => err,
                    err => HaresError::Equipment(format!("equipment '{name}' init failed: {err}")),
                });
            }
            equipment.push(eq);
        }
    }
    let mut equipment_id_by_name = HashMap::with_capacity(equipment.len());
    // Entrance-1 identity validation, beside the name check it mirrors: no
    // two equipment share an id, and the unassigned sentinel 0 never
    // survives into the vector. The constructor's stamp is already checked
    // before `init` in the loop above; this check guards the init
    // re-assignment sites, which take their id from the same config channel
    // and must never write the sentinel back — checked at the door, not
    // assumed, because the config channel is written by a pre-pass whose
    // landing is one config write away from being wrong.
    let mut id_first_owner: HashMap<EquipmentId, String> = HashMap::with_capacity(equipment.len());
    for eq in &equipment {
        let desc = eq.descriptor();
        if equipment_id_by_name
            .insert(desc.name.clone(), desc.id)
            .is_some()
        {
            return Err(HaresError::Equipment(format!(
                "duplicate equipment name '{}' is not allowed",
                desc.name
            )));
        }
        if desc.id.0 == 0 {
            // The pre-init check above already rejected every id-0 entrance
            // cause it can diagnose from the spec, so reaching this net means
            // an init re-assignment site wrote the sentinel despite the
            // channel delivering a valid id — an internal invariant break,
            // reported as such rather than as a config problem.
            return Err(HaresError::Equipment(format!(
                "equipment '{}' has an unassigned equipment id (0) after init: \
                 an init re-assignment site wrote the sentinel — equipment ids \
                 are assigned by the dwelling assembly and are not configurable",
                desc.name
            )));
        }
        if let Some(first_owner) = id_first_owner.insert(desc.id, desc.name.clone()) {
            return Err(HaresError::Equipment(format!(
                "duplicate equipment id {:?}: equipment '{}' and '{}' share it \
                 — every equipment in a dwelling must be individually addressable",
                desc.id, first_owner, desc.name
            )));
        }
    }
    // The never-reused id counter starts past every id that entered through
    // assembly, so post-construction `add_equipment` auto-assignment can
    // never hand out an id already in the vector.
    let next_equipment_id = equipment
        .iter()
        .map(|eq| eq.descriptor().id.0)
        .max()
        .map_or(1, |max| max.saturating_add(1));

    // The resolved-parameter read-back, computed at assembly: the built
    // equipment's own resolved values (the physics's parameters, the
    // autosized capacities included) beside the setpoint sources its spec
    // carries, the envelope's assembled boundaries and windows, the
    // infiltration inputs, the resolved AFN natural-ventilation openings and
    // their geometry provenance, the resolved site and the clock. No step and
    // no warm-up has run, so this is the model the physics will use.
    let resolved = {
        let override_root_empty = Map::new();
        let mut spec_setpoints: HashMap<&str, (Option<SetpointSource>, Option<SetpointSource>)> =
            HashMap::with_capacity(equipment_specs.len());
        for spec in &equipment_specs {
            let display = spec.effective_instance_name();
            // The read-back names the tier the engine reads: where the
            // override layers set a constant setpoint on a side, the merge
            // removed the resolution's source for that side and the
            // constant replaces it in the record.
            let layers = hares_input::hpxml::override_layers_for_spec(
                override_root.as_object().unwrap_or(&override_root_empty),
                spec,
            )?;
            let heating = match conversions::override_constant_setpoint_value(layers, "heating") {
                Some(setpoint_c) => Some(SetpointSource::OverrideConstant { setpoint_c }),
                None => spec.heating_setpoint_source.clone(),
            };
            let cooling = match conversions::override_constant_setpoint_value(layers, "cooling") {
                Some(setpoint_c) => Some(SetpointSource::OverrideConstant { setpoint_c }),
                None => spec.cooling_setpoint_source.clone(),
            };
            spec_setpoints.insert(display, (heating, cooling));
        }
        let equipment_read_back = equipment
            .iter()
            .map(|eq| {
                let desc = eq.descriptor();
                let (heating, cooling) = spec_setpoints
                    .get(desc.name.as_str())
                    .unwrap_or(&(None, None));
                crate::resolved::ResolvedEquipment {
                    name: desc.name.clone(),
                    id: desc.id,
                    end_use: desc.end_use.clone(),
                    parameters: eq.resolved_parameters(),
                    heating_setpoint: heating.clone(),
                    cooling_setpoint: cooling.clone(),
                }
            })
            .collect();
        let crate::resolved::ResolvedEnvelope {
            boundaries: resolved_boundaries,
            windows: resolved_windows,
        } = solvers.resolved_envelope;
        let step_secs = conversions::duration_to_u32_secs(config.sim_config.time_res)?;
        crate::resolved::ResolvedModel {
            equipment: equipment_read_back,
            boundaries: resolved_boundaries,
            windows: resolved_windows,
            infiltration: solvers.resolved_infiltration.clone(),
            natural_ventilation: solvers.resolved_natural_ventilation.clone(),
            site: bp.site_location,
            // Filled after assembly finishes (including actor
            // registration), so every construction-time warning is in
            // report order.
            warnings: Vec::new(),
            clock: crate::resolved::ResolvedClock {
                start: local_start.naive_local(),
                utc_offset_s: (bp.site_location.utc_offset_h * 3600.0).round() as i32,
                time_res_s: step_secs,
                // The run's simulated step count: the calendar steps
                // less every skipped Feb 29's steps (the weather-year
                // rule's Feb 29 skip).
                steps: {
                    let calendar_steps = u64::try_from(config.sim_config.duration.num_seconds())
                        .unwrap_or(0)
                        / u64::from(step_secs);
                    if config
                        .sim_config
                        .weather_year
                        .skips_feb29(&bp.inputs.weather.series())
                    {
                        let end = config.sim_config.start_time + config.sim_config.duration;
                        let skipped_secs =
                            crate::clock::skipped_feb29_seconds(config.sim_config.start_time, end);
                        calendar_steps.saturating_sub(
                            u64::try_from(skipped_secs / i64::from(step_secs)).unwrap_or(0),
                        )
                    } else {
                        calendar_steps
                    }
                },
            },
        }
    };

    let mut declarations: Vec<PortDeclaration> = Vec::new();
    for eq in &equipment {
        validate_equipment_stage(eq.as_ref())?;
        declarations.extend_from_slice(eq.ports());
    }

    let env_zone_ids: HashSet<ZoneId> = initial_env.zones.iter().map(|z| z.id).collect();
    validate_equipment_zones(&declarations, &env_zone_ids)?;
    environment.set_ambient_locations(equipment.iter().filter_map(|eq| eq.ambient_location()))?;

    let mut allocated_loop_ids = loop_allocator::collect_allocated_loop_ids(&equipment_specs)?;
    // Sentinel loop IDs always valid — well-known addresses used by
    // equipment as sentinels when no typed config is available (0) or
    // for the shared DHW demand loop (u16::MAX - 1).
    allocated_loop_ids.insert(0); // LoopId::default() — fallback for raw-config equipment
    allocated_loop_ids.insert(hares_equipment::DHW_DEMAND_LOOP.0);
    validate_equipment_loops(&declarations, &allocated_loop_ids)?;

    let (roof_info, wall_azimuths) = hares_input::pv_sizing::extract_roof_info(&bp.building);
    let latitude_deg = bp.building.site.latitude_deg;
    let facility_type = bp.building.residential_facility_type.clone();
    let solver_feedback_actor = SolverFeedbackActor::new();

    let init_humidity_ratios: Vec<(ZoneId, f64)> = solvers
        .humidity
        .humidity_ratios
        .iter()
        .map(|(&z, &w)| (z, w))
        .collect();

    let mut dwelling = Dwelling {
        bldg_id: config.bldg_id,
        blueprint: Arc::clone(bp),
        resolved,
        hvac_stage_tables,
        failed: false,
        restored_from_checkpoint: false,
        // The site's standard-time offset, resolved with the site location
        // (the same value the run's fixed-offset clock starts at); the
        // recorder freeze writes it into the output schemas' metadata.
        utc_offset_s: (bp.site_location.utc_offset_h * 3600.0).round() as i32,
        #[cfg(debug_assertions)]
        test_panic_on_step: false,
        #[cfg(debug_assertions)]
        test_assert_panic_on_step: false,
        #[cfg(any(test, debug_assertions))]
        test_thermal_invariant_failure: false,
        #[cfg(any(test, debug_assertions))]
        test_hvac_negative_energy_failure: false,
        #[cfg(any(test, debug_assertions))]
        test_closure_uncounted_loss_w: 0.0,
        equipment,
        equipment_id_by_name,
        next_equipment_id,
        thermal_solver: solvers.thermal,
        humidity_solver: solvers.humidity,
        electrical_solver: solvers.electrical,
        // The port tables, the fluid loop-type map, the recorder and the
        // roster caches are derived by the roster plan installed right
        // after construction.
        fluid_solver: FluidSolver::new(FluidSolverConfig::default(), &[])?,
        clock: clock.clone(),
        environment,
        ports: PortSlots::default(),
        rollback_ports: PortSlots::default(),
        step_validation_enabled: true,
        step_failed: Vec::new(),
        consecutive_step_failures: Vec::new(),
        terminal_error: None,
        recorders: Vec::new(),
        metrics_calculator: None,
        attached_callback: None,
        roster: RosterCaches::default(),
        rng,
        seeded_stream_actors: Vec::new(),
        warnings: std::mem::take(warnings),
        warning_scratch: Vec::new(),
        humidity_alpha_key_scratch: String::new(),
        humidity_alpha_caches: conversions::ZoneAlphaTelemetryCaches::default(),
        #[cfg(debug_assertions)]
        executed_actors_scratch: std::collections::HashSet::new(),
        stepped_stage_ranks: Vec::new(),
        site_pv_indices: Vec::new(),
        site_pv_availabilities_w: Vec::new(),
        site_execution_phases: Vec::new(),
        site_deferred_storage: Vec::new(),
        setpoints_reconciled_by_equipment,
        roof_info,
        wall_azimuths,
        latitude_deg,
        facility_type,
        pv_panel_defaults: defaults.pv_panel_map(),
        control_dispatcher: ControlDispatcher::default(),
        price_signal: PriceSignal::default(),
        price_signal_applied: false,
        tariff_evaluator: None,
        billing_summaries: Vec::new(),
        prior_electrical_summary: ElectricalSummary::default(),
        initial_environment_zones: initial_env.zones.clone(),
        latest_env: initial_env,
        run_result: None,
        tariff_record: None,
        script: None,
        replay_blockers: if bp.blueprint_edited {
            vec![hares_types::ReplayBlocker::BlueprintEdited]
        } else {
            Vec::new()
        },
        custom_domain_solvers: Vec::new(),
        custom_solver_slots: Vec::new(),
        thermal_update_buf: hares_types::DomainUpdate::empty(hares_types::THERMAL),
        humidity_update_buf: hares_types::DomainUpdate::empty(hares_types::HUMIDITY),
        electrical_update_buf: hares_types::DomainUpdate::empty(hares_types::ELECTRICAL),
        fluid_update_buf: hares_types::DomainUpdate::empty(hares_types::FLUID),
        custom_update_bufs: Vec::new(),
        #[cfg(test)]
        snapshot_allocations: SnapshotAllocations::default(),
        #[cfg(all(test, feature = "observe"))]
        observe_allocations: ObserveAllocations::default(),
        occupancy_column_idx,
        occupancy_scale,
        prev_humidity_ratios: init_humidity_ratios,
        health: RunHealth::default(),
        warned_discarded_state: false,
        actors: Vec::new(),
        scheduler: StepScheduler::default(),
        auto_registered_actor_names: HashSet::new(),
        next_ev_driver_stream: 0,
        actor_dispatch_buf: Vec::with_capacity(ACTOR_DISPATCH_BOUND),
        solver_feedback_actor,
        step_close_windows_for_hvac: false,
        step_hvac_delivery_call: false,
        hvac_interlock_snapshot: Vec::new(),
        prev_zone_temps: HashMap::new(),
        prior_zone_temps: HashMap::new(),
        prev_price_signal: PriceSignal::default(),
        prev_equipment_modes: HashMap::new(),
        invariant_checker: InvariantChecker::new(),
        invariant_conditioned_temps: Vec::with_capacity(bp.building.zones.len()),
        invariant_unconditioned_temps: Vec::with_capacity(bp.building.zones.len()),
        invariant_tank_temps: Vec::new(),
        tank_node_keys: (0..24).map(tk::tank_node_key).collect(),
        invariant_infiltration_latent: Vec::new(),
        invariant_infiltration_m_dot: HashMap::new(),
        invariant_infiltration_w_outdoor: HashMap::new(),
        is_warming_up: false,
        step_hvac_heating_w: 0.0,
        step_hvac_cooling_w: 0.0,
        step_hvac_heating_by_zone: Vec::new(),
        step_hvac_cooling_by_zone: Vec::new(),
        #[cfg(all(feature = "observe", debug_assertions))]
        invariant_moisture_capture: Vec::new(),
        zone_is_conditioned: if bp.building.zones.is_empty() {
            vec![true]
        } else {
            bp.building
                .zones
                .iter()
                .map(|z| z.zone_type == hares_input::hpxml::ZoneType::Conditioned)
                .collect()
        },
        island_unserved_w: 0.0,
        island_excess_w: 0.0,
        island_component_imbalance: Vec::new(),
        island_unserved_warned: false,
        warned_empty_backed_buses: Vec::new(),
        grid_frequency_override_hz: None,
        grid_voltage_override_pu: None,
        observation_warn_once: ObservationWarnOnce::default(),
        reports: config.sim_config.reports.clone(),
        diagnostics: config.sim_config.diagnostics,
        output_chunk_size: config.sim_config.output_chunk_size,
        sim_config: config.sim_config.clone(),
        inputs,
        #[cfg(feature = "profiling")]
        profiling: DwellingProfilingSummary::default(),
        #[cfg(feature = "profiling")]
        actor_timings: ActorTimings::default(),
        #[cfg(feature = "observe")]
        observer_buf: None,
        #[cfg(feature = "observe")]
        port_snapshot_buf: PortSlots::default(),
        #[cfg(feature = "observe")]
        actor_key_cache: Vec::new(),
        #[cfg(feature = "observe")]
        diagnostic_accum: None,
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        envelope_diagnostics: solvers.envelope_diagnostics,
        #[cfg(feature = "observe")]
        clamp_census: hares_types::clamp_census::ClampCensus::default(),
    };

    // The post-hoc diagnostic accumulator: part of the diagnostics report,
    // created only when the run requested it.
    #[cfg(feature = "observe")]
    if dwelling.diagnostics {
        dwelling.initialize_diagnostic_accum();
    }

    // Registering the built-in actors is the one roster plan of assembly:
    // it derives the port tables, the fluid loop-type map, the output
    // schema with its recorder and every roster cache, the same way every
    // later roster change does.
    if let Err(err) = dwelling.auto_register_actors() {
        // The dwelling is about to be dropped carrying the accumulated
        // warning log; emit it so this failure carries the context that
        // led here.
        for entry in dwelling.take_warnings() {
            tracing::warn!("{entry}");
        }
        return Err(err);
    }

    // The assembly warnings as a caller-readable value: `validate()`
    // returns the `ResolvedModel` and `Dwelling::resolved_model()` reads
    // it back, so the warnings travel on the model (the `hares-types`
    // warning contract). The read is non-destructive: the dwelling's own
    // drain (`Dwelling::take_warnings`) and run record are left untouched.
    dwelling.resolved.warnings = dwelling.warnings.pending_warnings();

    Ok(dwelling)
}

impl Dwelling {
    /// Runs the full configured horizon and finalises the run: the one
    /// result the caller reads, from the same finalisation path a stepped
    /// run takes through [`Self::finish`].
    pub fn simulate(&mut self) -> Result<Arc<RunResult>> {
        let run = self.simulate_inner();
        // A run that fails removes its partial files: nothing partial is
        // ever published under a report's target name.
        if run.is_err() {
            for recorder in &mut self.recorders {
                recorder.discard_partial();
            }
        }
        run
    }

    fn simulate_inner(&mut self) -> Result<Arc<RunResult>> {
        // One step result for the whole run: every step writes it in
        // place, so the loop's steady state allocates nothing for it
        // (the zone-temperature vector's `clone_from` reuses the
        // allocation from the first step on).
        let mut step_result = StepResult::default();
        while self.clock.current_step() < self.clock.total_steps() {
            self.run_timestep_into(self.recording_enabled(), &mut step_result)?;
        }

        // The finalisation is timed once, around the first finalising
        // call, outside `step_total`: a later finalising call finalises
        // nothing and leaves the first call's measurement, and the field
        // stays None until then (a summary taken mid-run never shows a
        // zero that reads as a measurement).
        #[cfg(feature = "profiling")]
        {
            let started = std::time::Instant::now();
            let finished = self.finish();
            if self.profiling.finish.is_none() {
                self.profiling.finish = Some(started.elapsed());
            }
            finished
        }
        #[cfg(not(feature = "profiling"))]
        self.finish()
    }

    /// Finalises the run: the billing close, the post-hoc diagnostic
    /// checks, the recorders' flush, close and publish (the final partial
    /// batch included), the run's metrics, health, warning record and
    /// provenance, in one path: the path `simulate()` takes at the end of
    /// the horizon and a stepped run takes at its own end. Idempotent: a
    /// call after the first returns the first call's result, and nothing
    /// finalises twice. A run that has stepped nothing cannot finish.
    ///
    /// # Errors
    ///
    /// `HaresError::Simulation` naming the lifecycle rule when no step has
    /// run, or when the run ended at an earlier error (the latched cause);
    /// a recorder or metrics failure carries its own cause.
    pub fn finish(&mut self) -> Result<Arc<RunResult>> {
        if let Some(result) = &self.run_result {
            return Ok(Arc::clone(result));
        }
        if self.clock.current_step() == 0 {
            return Err(HaresError::Simulation(
                "finish() before the first step: a run with nothing stepped has nothing \
                 to finalise; step() or simulate() first"
                    .to_string(),
            ));
        }
        if let Some(ended) = &self.terminal_error {
            return Err(ended.clone());
        }

        self.finalize_billing()?;

        // --- Post-hoc diagnostic checks on accumulated observer data ---
        #[cfg(feature = "observe")]
        {
            let violations = self.run_diagnostic_checks();
            if violations > 0 {
                tracing::warn!(
                    violation_count = violations,
                    "post-hoc diagnostic checks found {violations} violation(s)"
                );
            }
        }

        // The destinations' publish point: every file report's partial is
        // flushed, closed and published under its target name.
        for recorder in self.recorders.iter_mut() {
            match recorder
                .flush_and_close()
                .map_err(|err| recording::recorder_error("output close", err))
            {
                Ok(()) => {}
                // A callback error at the close (the final partial batch)
                // ends the run the way the step path does: latched, so
                // every later step returns it without stepping anything.
                Err(err) => {
                    if matches!(err, HaresError::Callback { .. }) {
                        self.terminal_error = Some(err.clone());
                    }
                    return Err(err);
                }
            }
        }
        let reports: Vec<ReportResult> = self
            .recorders
            .iter()
            .zip(self.reports.iter())
            .map(|(recorder, spec)| ReportResult {
                name: spec.name.clone(),
                output: match recorder.destination() {
                    Destination::Memory => {
                        ReportOutput::Memory(recorder.flushed_batches().to_vec())
                    }
                    Destination::Parquet { .. } | Destination::Csv { .. } => {
                        ReportOutput::File(spec.destination.path().cloned().unwrap_or_default())
                    }
                    Destination::Callback => ReportOutput::Callback,
                },
                frequency: spec.frequency,
                rows: recorder.total_rows(),
                batches_delivered: recorder.batches_built(),
            })
            .collect();

        // The run's metrics, finalized from the one path: the accumulator
        // fed per step from the row plan's producer slots. `None` when the
        // run did not request them.
        let metrics = self
            .metrics_calculator
            .take()
            .map(|calculator| {
                calculator.finish().map(RunMetrics::from).map_err(|err| {
                    HaresError::InvalidState(format!("metrics finalization failed: {err}"))
                })
            })
            .transpose()?;

        let (warnings, warnings_dropped) = {
            let (record, dropped) = self.warnings.run_record();
            (record.to_vec(), dropped)
        };
        let provenance = self.build_provenance();
        let health = self.health.clone();

        let result = Arc::new(RunResult {
            reports,
            metrics,
            health,
            warnings,
            warnings_dropped,
            provenance,
        });
        self.run_result = Some(Arc::clone(&result));
        Ok(result)
    }

    /// The run's provenance: the validated config, the building id, the
    /// site's UTC offset, and one equipment entry per equipment carrying
    /// the diagnostics preamble's records (zone mapping, zone type, OCV
    /// source and the equipment's own provenance lines). A report with the
    /// attached batch callback records the `Destination::Callback` marker
    /// for itself in the recorded config.
    fn build_provenance(&self) -> Provenance {
        let equipment = self
            .equipment
            .iter()
            .map(|eq| {
                let descriptor = eq.descriptor();
                EquipmentProvenance {
                    name: descriptor.name.clone(),
                    zone: descriptor.zone,
                    zone_type: descriptor.zone_type.clone(),
                    ocv_source: eq.ocv_source().map(str::to_string),
                    notes: eq.provenance_lines(),
                }
            })
            .collect();
        let mut config = self.sim_config.clone();
        if let Some(attachment) = &self.attached_callback
            && let Some(report) = config
                .reports
                .iter_mut()
                .find(|report| report.name == *attachment.report())
        {
            report.destination = Destination::Callback;
        }
        let settings = self.blueprint.settings.clone();
        Provenance {
            build: BuildInfo::get(),
            catalogue_digest: crate::result::catalogue_digest_bytes(&self.catalogue()),
            settings: DwellingSettings {
                sim_config: config,
                overrides: settings.overrides,
                bldg_id: self.bldg_id,
                patches: settings.patches,
            },
            site_utc_offset_s: self.clock.start_time.offset().local_minus_utc(),
            equipment,
            inputs: self.inputs.clone(),
            tariff: self.tariff_record.clone(),
            script: self.script.clone(),
            replay_blockers: self.replay_blockers.clone(),
        }
    }

    /// Records one replay-blocker category the first time it happens:
    /// each category once, in the order first seen.
    pub(crate) fn record_replay_blocker(&mut self, blocker: hares_types::ReplayBlocker) {
        if !self.replay_blockers.contains(&blocker) {
            self.replay_blockers.push(blocker);
        }
    }

    /// Runs post-hoc diagnostic checks on accumulated observer data and returns
    /// the number of violations found.
    #[cfg(feature = "observe")]
    fn run_diagnostic_checks(&mut self) -> usize {
        let Some(accum) = &self.diagnostic_accum else {
            return 0;
        };
        let zone_names: Vec<String> = self
            .latest_env
            .zones
            .iter()
            .map(|z| {
                if z.id == ZoneId(1) {
                    "Indoor".to_string()
                } else {
                    format!("Zone{}", z.id.0)
                }
            })
            .collect();
        let time_res_s = self.latest_env.time_step_secs();
        accum.run_post_hoc_checks(&zone_names, time_res_s)
    }

    /// Emit the final partial billing period (if any). Call after the last
    /// `step()` when driving the simulation step-by-step. Idempotent --
    /// a second call has no effect.
    ///
    /// # Errors
    ///
    /// A period boundary the zone cannot resolve.
    pub fn finalize_billing(&mut self) -> Result<()> {
        if let Some(ref mut evaluator) = self.tariff_evaluator {
            let tz = evaluator.simulation_start().timezone();
            let sim_end = self.clock.current_time().with_timezone(&tz);
            if let Some(summary) = evaluator.finalize(sim_end)? {
                self.billing_summaries.push(summary);
            }
        }
        Ok(())
    }

    /// Returns accumulated results gathered so far.
    #[must_use]
    pub fn sim_config(&self) -> &SimulationConfig {
        &self.sim_config
    }

    /// Test-only hook: causes the next [`step()`](Self::step) call to panic.
    /// Only available in debug_assertions builds (tests). Has no effect in release.
    #[cfg(debug_assertions)]
    pub fn set_test_panic(&mut self) {
        self.test_panic_on_step = true;
    }

    /// Test-only hook: causes the next [`step()`](Self::step) call to panic
    /// via `assert!` failure for integration testing of assert-based panics.
    #[cfg(debug_assertions)]
    pub fn set_test_assert_panic(&mut self) {
        self.test_assert_panic_on_step = true;
    }

    /// Test-only hook: causes the thermal invariant check in the next
    /// `check_step_invariants` call to receive deliberately
    /// broken balance terms, forcing `InvariantViolation { check_name: "thermal_balance" }`.
    ///
    /// Available in test builds (including plain-release test runs). Has no
    /// effect on the production simulation: the real balance terms computed
    /// by the solver are preserved.
    #[cfg(any(test, debug_assertions))]
    pub fn set_thermal_invariant_failure_for_test(&mut self) {
        self.test_thermal_invariant_failure = true;
    }

    /// Test-only: causes the next HVAC delivered-energy invariant checks to
    /// receive deliberately negative values, forcing `NegativeDeliveredEnergy`.
    /// The flag is reset to `false` after one check so the effect is scoped.
    #[cfg(any(test, debug_assertions))]
    pub fn set_hvac_negative_energy_failure_for_test(&mut self) {
        self.test_hvac_negative_energy_failure = true;
    }

    /// Test-only hook: forces `watts` of uncounted loss into the
    /// energy-closure accumulation of every later step: the report's loss
    /// term grows by `watts` with no gains-side counterpart, so the
    /// report's residual integrates exactly `watts` over the run while
    /// the per-step invariant (which the perturbation never reaches) keeps
    /// passing. Zero restores the honest read.
    #[cfg(any(test, debug_assertions))]
    pub fn set_energy_closure_uncounted_loss_for_test(&mut self, watts: f64) {
        self.test_closure_uncounted_loss_w = watts;
    }

    /// Executes exactly one simulation timestep.
    /// Steps the simulation one timestep.
    ///
    /// # Errors
    ///
    /// A step after the run finished is a typed error (the finished run's
    /// result is fixed); a step past the horizon, a latched run end, a
    /// failed dwelling or a failing step carry their own causes.
    pub fn step(&mut self) -> Result<StepResult> {
        #[cfg(debug_assertions)]
        if self.test_panic_on_step {
            panic!("test-induced panic in Dwelling::step()");
        }
        #[cfg(debug_assertions)]
        assert!(
            !self.test_assert_panic_on_step,
            "test-induced assert failure in Dwelling::step()"
        );
        if self.run_result.is_some() {
            return Err(HaresError::Simulation(
                "the run finished and cannot step further: the finished run's result is \
                 fixed; read it with finish()"
                    .to_string(),
            ));
        }
        self.run_timestep(self.recording_enabled())
    }

    /// The by-value [`Self::step`]'s body, writing the step result in
    /// place into `out`: the same checks, the same step, no fresh result
    /// per call. The internal loops that step every timestep (the Python
    /// single-step binding and the fleet's per-dwelling step loop) step
    /// through one reused result this way, so their steady state pays no
    /// zone-temperature allocation; `step()` keeps its by-value signature
    /// for every external caller.
    ///
    /// The reuse is semantics-neutral on the success path:
    /// `run_timestep_into` overwrites every field of `out` there, so a
    /// reused buffer carries nothing from the step before. On a failed
    /// step the buffer's content depends on where the step failed: an
    /// early-phase failure (a refused step, a failed solve, anything
    /// before the state-snapshot phase writes the result) leaves `out`
    /// holding the previous step's values; a failure at the output
    /// phase's `record_step` leaves it holding the current step's
    /// values, the result already written when the recorder raised. The
    /// bindings discard the buffer whenever the step errors (the caller
    /// receives the error, never the buffer), so the distinction is
    /// safe there; a caller that reads `out` after a failed step reads
    /// it at its own risk, on no contract.
    ///
    /// # Errors
    ///
    /// The same causes the by-value [`Self::step`] carries.
    pub fn step_into(&mut self, out: &mut StepResult) -> Result<()> {
        #[cfg(debug_assertions)]
        if self.test_panic_on_step {
            panic!("test-induced panic in Dwelling::step()");
        }
        #[cfg(debug_assertions)]
        assert!(
            !self.test_assert_panic_on_step,
            "test-induced assert failure in Dwelling::step()"
        );
        if self.run_result.is_some() {
            return Err(HaresError::Simulation(
                "the run finished and cannot step further: the finished run's result is \
                 fixed; read it with finish()"
                    .to_string(),
            ));
        }
        self.run_timestep_into(self.recording_enabled(), out)
    }

    /// Queues a control signal for one equipment instance by name.
    ///
    /// Priority is derived from the signal type via the central
    /// `From<&ControlSignal> for PriorityTier` mapping.
    pub fn apply_control(&mut self, name: &str, signal: ControlSignal) {
        let priority = PriorityTier::from(&signal);
        self.control_dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from(name)),
            signal,
            priority,
        });
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
    }

    /// Checks, changing nothing, that the named equipment exists and accepts
    /// `signal` in its current state: the whole of what
    /// [`Self::apply_control_validated`] checks before it queues a signal
    /// that is not an immediate state update.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when no equipment has the name; the
    /// equipment's refusal of the signal otherwise.
    pub fn check_control(&self, name: &str, signal: &ControlSignal) -> Result<()> {
        self.equipment
            .iter()
            .find(|e| e.descriptor().name == name)
            .ok_or_else(|| HaresError::Equipment(format!("equipment '{name}' not found")))?
            .validate_signal(signal)
    }

    /// The `(low, high)` band range in °C the named equipment's thermostat
    /// class holds a `deadband_c` signal to, or `None` when it takes no band.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when no equipment has the name.
    pub fn band_range_of(&self, name: &str) -> Result<Option<(f64, f64)>> {
        let equipment = self
            .equipment
            .iter()
            .find(|e| e.descriptor().name == name)
            .ok_or_else(|| HaresError::Equipment(format!("equipment '{name}' not found")))?;
        Ok(equipment
            .thermostat_band_class()
            .map(hares_types::ThermostatBandClass::range_c))
    }

    /// Validates a control signal against the named equipment's current state
    /// and queues it on success.
    ///
    /// Signals that only update connection/mode state (e.g. `EvPlugIn`) are
    /// applied eagerly so that subsequent validated signals in the same
    /// timestep see the updated state. They remain queued so that the
    /// dispatcher's telemetry capture still fires at step time; re-applying an
    /// idempotent state-assignment is safe.
    ///
    /// When `priority` is `None`, the tier is derived from the signal type via
    /// the centralised `From<&ControlSignal> for PriorityTier` mapping.
    /// When `Some(tier)`, the explicit tier is used instead — this allows
    /// external callers (e.g. Python bridges) to elevate a signal's priority
    /// (e.g. a freeze-protection `ThermalSetpoint` at `Safety`).
    ///
    /// Returns `Err` if the equipment is not found or the signal is rejected
    /// by the equipment's current state (e.g. EvDrive while plugged in).
    pub fn apply_control_validated(
        &mut self,
        name: &str,
        signal: ControlSignal,
        priority: Option<PriorityTier>,
    ) -> Result<()> {
        self.apply_control_validated_arc(Arc::from(name), signal, priority)
    }

    /// [`Self::apply_control_validated`] taking an already-shared target name,
    /// so a caller that has resolved the name once (a compiled action plan)
    /// dispatches without re-allocating it per signal.
    ///
    /// The checks, the derived priority, the elevated-priority warning and the
    /// queued request are identical to the `&str` form, which delegates here.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_control_validated`].
    pub fn apply_control_validated_arc(
        &mut self,
        name: Arc<str>,
        signal: ControlSignal,
        priority: Option<PriorityTier>,
    ) -> Result<()> {
        let is_immediate = signal.is_immediate_state_update();
        if is_immediate {
            let eq = self
                .equipment
                .iter_mut()
                .find(|e| e.descriptor().name == name.as_ref())
                .ok_or_else(|| {
                    HaresError::Equipment(format!("equipment '{}' not found", name.as_ref()))
                })?;
            eq.apply_control(&signal)?;
        } else {
            self.check_control(name.as_ref(), &signal)?;
        }
        let priority = priority.unwrap_or_else(|| PriorityTier::from(&signal));
        if matches!(priority, PriorityTier::Safety | PriorityTier::Grid) {
            tracing::warn!(
                equipment = name.as_ref(),
                priority_tier = ?priority,
                signal = ?signal,
                "Control signal with elevated priority received via non-actor path; \
                 this may indicate a manual override that should be reviewed",
            );
        }
        self.control_dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(name),
            signal,
            priority,
        });
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
        Ok(())
    }

    /// Queues a control signal by end-use category.
    ///
    /// Priority is derived from the signal type via the central
    /// `From<&ControlSignal> for PriorityTier` mapping.
    pub fn queue_end_use_control(&mut self, end_use: EndUse, signal: ControlSignal) {
        let priority = PriorityTier::from(&signal);
        self.control_dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(end_use),
            signal,
            priority,
        });
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
    }

    /// Queues a typed dispatch request.
    pub fn queue_dispatch(&mut self, request: DispatchRequest) {
        self.control_dispatcher.queue(request);
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
    }

    /// Returns the number of registered actors.
    #[must_use]
    pub fn actor_count(&self) -> usize {
        self.actors.len()
    }
}

/// Typed payload for `set_battery_lut` -- ensures the data matches the LUT type at compile time.
pub enum BatteryLutData {
    ChargingCurve(Box<RegularGridInterpolator>),
    Ocv(OcvTable),
    UNeg(UNegTable),
}

impl Dwelling {
    /// Returns a slice of equipment for read-only access.
    #[must_use]
    pub fn equipment(&self) -> &[Box<dyn Equipment>] {
        &self.equipment
    }

    /// The post-autosize stage table of the DX equipment named `name`, or
    /// `None` when no such equipment exists, it is not a DX unit the
    /// composition-time resolver owns, or it was replaced via
    /// [`Self::replace_equipment`] or added at runtime without a
    /// composition-resolved spec.
    ///
    /// `name` matches the equipment's display name (its instance name when
    /// set, its canonical name otherwise). The table is derived from the
    /// post-autosize specs with dwelling-level overrides applied at assembly,
    /// so an autosized or overridden unit reports its effective curves and
    /// capacity ladder while still flagging that capacity was deferred when
    /// autosized. The result is independent of [`Self::resolved_model`],
    /// which is left untouched.
    #[must_use]
    pub fn hvac_stage_table(&self, name: &str) -> Option<hares_input::HvacStageTable> {
        self.hvac_stage_tables.get(name).cloned()
    }

    /// The dwelling's aggregate real-power voltage response, without
    /// simulation. See [`PremiseZip`] for the full contract.
    ///
    /// The aggregate covers the equipment whose real-power ZIP genuinely
    /// governs their real power (scheduled and event loads), weighted by
    /// each one's expected mean draw over the loaded schedule data.
    /// Rule-R1 physics equipment and DER are listed in
    /// [`PremiseZip::constant_power`] instead: their real power is
    /// voltage-invariant by construction, but their *share* of total draw
    /// is knowable only by simulation, so a whole-premise %P/%V combines
    /// this aggregate with those shares.
    ///
    /// `None` when no ZIP-governing equipment has a computable positive
    /// weight; never a silent constant-power answer.
    #[must_use]
    pub fn premise_zip(&self) -> Option<PremiseZip> {
        premise_zip::aggregate_premise_zip(
            self.equipment(),
            self.environment.schedule(),
            self.environment.schedule_upsample_factor(),
            self.latest_env
                .grid
                .bus_voltage_pu(hares_types::BusId::MAIN),
        )
    }

    /// Returns per-equipment HPXML setpoint reconciliation records, keyed by
    /// instance name.  `None` entries mean the equipment had no setpoint
    /// reconciliation (no hours were widened).
    #[must_use]
    pub fn setpoints_reconciled(&self) -> &HashMap<String, Option<Vec<SetpointReconciliation>>> {
        &self.setpoints_reconciled_by_equipment
    }

    /// The resolved-parameter read-back: the parameters the physics
    /// actually uses, computed at assembly, after defaults, autosizing and
    /// overrides and before warm-up. Per equipment its resolved values
    /// (SI) and the active setpoint sources; per boundary the assembled
    /// RC network's effective R, C and layers; the resolved windows, the
    /// infiltration inputs, the resolved AFN natural-ventilation openings
    /// and their geometry provenance, the resolved site, and the assembly's
    /// construction-time warnings as caller-readable values (the same
    /// read-back `DwellingBlueprint::validate` returns). Immutable from
    /// build on: the value before the first step is the value after a
    /// full run, warnings included.
    #[must_use]
    pub fn resolved_model(&self) -> &crate::resolved::ResolvedModel {
        &self.resolved
    }

    /// Re-resolve actor equipment metadata after an in-place equipment
    /// capability change (such as attaching or clearing a charging-curve LUT).
    fn refresh_actor_equipment(&mut self) {
        let equipment_refs: Vec<&dyn Equipment> =
            self.equipment.iter().map(AsRef::as_ref).collect();
        let equipment = actor_equipment(&equipment_refs);
        for actor in &mut self.actors {
            actor.resolve_equipment(&equipment);
        }
    }

    /// Set a LUT on a battery equipment by name.
    ///
    /// For `BatteryLutType::ChargingCurve`, pass a pre-built `RegularGridInterpolator`.
    /// For `Ocv` / `UNeg`, pass validated tables.
    /// Returns `Err` if the equipment doesn't exist or doesn't support the LUT type.
    pub fn set_battery_lut(
        &mut self,
        name: &str,
        lut_type: BatteryLutType,
        lut: BatteryLutData,
    ) -> Result<()> {
        let is_charging_curve = matches!(lut_type, BatteryLutType::ChargingCurve);
        let result = {
            let eq = self
                .equipment
                .iter_mut()
                .find(|e| e.descriptor().name == name)
                .ok_or_else(|| HaresError::Equipment(format!("equipment '{}' not found", name)))?;

            match (lut_type, lut) {
                (BatteryLutType::ChargingCurve, BatteryLutData::ChargingCurve(interp)) => {
                    eq.unmark_initialized();
                    let result = eq.set_charging_curve_lut(Some(*interp));
                    eq.mark_initialized();
                    result
                }
                (BatteryLutType::Ocv, BatteryLutData::Ocv(table)) => {
                    eq.unmark_initialized();
                    let result = eq.set_ocv_table(table);
                    eq.mark_initialized();
                    result
                }
                (BatteryLutType::UNeg, BatteryLutData::UNeg(table)) => {
                    eq.unmark_initialized();
                    let result = eq.set_u_neg_table(table);
                    eq.mark_initialized();
                    result
                }
                _ => Err(HaresError::Equipment(format!(
                    "mismatched lut_type and data for equipment '{}'",
                    name
                ))),
            }
        };
        if result.is_ok() {
            if is_charging_curve {
                self.refresh_actor_equipment();
            }
            self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        }
        result
    }

    /// Clear / reset a LUT on a battery equipment by name.
    pub fn clear_battery_lut(&mut self, name: &str, lut_type: BatteryLutType) -> Result<()> {
        let is_charging_curve = matches!(lut_type, BatteryLutType::ChargingCurve);
        let result = {
            let eq = self
                .equipment
                .iter_mut()
                .find(|e| e.descriptor().name == name)
                .ok_or_else(|| HaresError::Equipment(format!("equipment '{}' not found", name)))?;

            match lut_type {
                BatteryLutType::ChargingCurve => {
                    eq.unmark_initialized();
                    let result = eq.set_charging_curve_lut(None);
                    eq.mark_initialized();
                    result
                }
                BatteryLutType::Ocv => eq.reset_ocv_table(),
                BatteryLutType::UNeg => eq.reset_u_neg_table(),
            }
        };
        if result.is_ok() {
            if is_charging_curve {
                self.refresh_actor_equipment();
            }
            self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        }
        result
    }

    /// Set a 4D charging curve LUT on an EV equipment by name.
    pub fn set_ev_charging_curve_lut(
        &mut self,
        name: &str,
        lut: RegularGridInterpolator,
    ) -> Result<()> {
        let result = {
            let eq = self
                .equipment
                .iter_mut()
                .find(|e| e.descriptor().name == name)
                .ok_or_else(|| HaresError::Equipment(format!("equipment '{}' not found", name)))?;

            eq.unmark_initialized();
            let result = eq.set_charging_curve_lut(Some(lut));
            eq.mark_initialized();
            result
        };
        if result.is_ok() {
            self.refresh_actor_equipment();
            self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        }
        result
    }

    /// Clear the charging curve LUT on an EV equipment by name.
    pub fn clear_ev_charging_curve_lut(&mut self, name: &str) -> Result<()> {
        let result = {
            let eq = self
                .equipment
                .iter_mut()
                .find(|e| e.descriptor().name == name)
                .ok_or_else(|| HaresError::Equipment(format!("equipment '{}' not found", name)))?;

            eq.unmark_initialized();
            let result = eq.set_charging_curve_lut(None);
            eq.mark_initialized();
            result
        };
        if result.is_ok() {
            self.refresh_actor_equipment();
            self.record_replay_blocker(hares_types::ReplayBlocker::EquipmentChanged);
        }
        result
    }

    /// Returns the current environment state (zone temps, weather, grid, time).
    ///
    /// Useful for initializing equipment with realistic state before the first step.
    #[must_use]
    pub fn latest_env(&self) -> &EnvironmentState {
        &self.latest_env
    }

    /// The dwelling's declared electrical buses, ascending, the main bus
    /// first. `[BusId::MAIN]` on a single-bus dwelling and every declared
    /// sub-bus otherwise. The roster-frozen topology owns the list, so a
    /// caller reads the same buses before the first step as after it (the
    /// per-step environment view fills the sub-bus state in only once the
    /// step runs).
    #[must_use]
    pub fn electrical_buses(&self) -> &[BusId] {
        self.roster.bus_topology.buses()
    }

    /// The dwelling's thermal (envelope) solver.
    #[must_use]
    pub fn thermal_solver(&self) -> &ThermalSolver {
        &self.thermal_solver
    }

    /// Load (W) the island sources failed to cover during the last islanded
    /// step (would-be phantom grid import). 0.0 when not islanded.
    #[must_use]
    pub fn island_unserved_w(&self) -> f64 {
        self.island_unserved_w
    }

    /// Surplus on-site generation (W) the island could not absorb during the
    /// last islanded step (would-be phantom grid export). 0.0 when not
    /// islanded.
    #[must_use]
    pub fn island_excess_w(&self) -> f64 {
        self.island_excess_w
    }

    /// Whether the step runs the coordinated site equipment pipeline rather
    /// than the legacy independent/electrical/thermal sequence. The two
    /// branches are mutually exclusive and share one predicate, so the
    /// equipment leg selection and the BMS PV-staleness diagnostic can never
    /// disagree about which branch ran. A legacy single-bus, non-bypass,
    /// step-lag dwelling runs the untouched legacy branch (bit-identical).
    pub(super) fn uses_coordinated_equipment_pipeline(&self) -> bool {
        self.sim_config.grid.site_export_limit_w.is_some()
            || self.roster.has_dc_coupled_pv
            || self.roster.has_sub_buses
            || self.roster.has_bypass_battery
            || self.roster.has_immediate_transfer
    }

    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub fn envelope_diagnostics(&self) -> &EnvelopeDiagnostics {
        &self.envelope_diagnostics
    }

    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    pub fn envelope_diagnostics_json(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.envelope_diagnostics)
            .map_err(|e| HaresError::Io(format!("EnvelopeDiagnostics serialization: {e}")))
    }

    /// The run's clamp census: per-site counts of the counted physics
    /// clamps the run applied (the per-step value clamps; the excluded
    /// classes are the Hardening 18 entry's scope table), drained per
    /// step. Diagnostics only: the census rides this accessor, never
    /// the health totals the frames serialize.
    #[cfg(feature = "observe")]
    #[must_use]
    pub fn clamp_census(&self) -> &hares_types::clamp_census::ClampCensus {
        &self.clamp_census
    }

    /// Stores the active price signal for equipment controllers. The
    /// application marks the step in flight: the explicitly applied price
    /// wins over the attached tariff evaluator's feed for exactly that
    /// step (the precedence rule in `docs/PHYSICS_DECISIONS.md`).
    pub fn set_price_signal(&mut self, signal: PriceSignal) {
        self.price_signal = signal;
        self.price_signal_applied = true;
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
    }

    /// Applies a price-signal update per field: a named field (`Some`)
    /// overwrites the stored one, an absent field (`None`) preserves it.
    /// This is the boundary's partial-update form (the HELICS price
    /// topics, the dict setter): an update touching one field never
    /// clears the others, so an import-price publication cannot wipe a
    /// set export price the EV's V2G and price logic reads. A signal
    /// naming at least one field marks the applied-price step exactly as
    /// `set_price_signal` does; a signal naming none applies nothing, so
    /// it neither marks the step nor records the external input (an
    /// empty update must not hand the stored signal the tariff's step).
    pub fn update_price_signal(&mut self, signal: PriceSignal) {
        if signal.electricity_price.is_none()
            && signal.export_price.is_none()
            && signal.ghg_intensity.is_none()
        {
            return;
        }
        if signal.electricity_price.is_some() {
            self.price_signal.electricity_price = signal.electricity_price;
        }
        if signal.export_price.is_some() {
            self.price_signal.export_price = signal.export_price;
        }
        if signal.ghg_intensity.is_some() {
            self.price_signal.ghg_intensity = signal.ghg_intensity;
        }
        self.price_signal_applied = true;
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
    }

    /// Returns the current price signal.
    #[must_use]
    pub fn price_signal(&self) -> &PriceSignal {
        &self.price_signal
    }

    /// Records the scenario script driving the run: the script's
    /// identity (its name and the digest over its content) rides the
    /// run's provenance and its replay export. The script engine calls
    /// this once, at the first applied event; the setters the script's
    /// events drive record the external-input replay blocker
    /// themselves.
    pub fn record_script(&mut self, name: &str, sha256: [u8; 32]) {
        self.script = Some(ScriptRecord {
            name: name.to_string(),
            sha256,
        });
    }

    /// Returns accumulated billing period summaries.
    #[must_use]
    pub fn billing_summaries(&self) -> &[BillingPeriodSummary] {
        &self.billing_summaries
    }

    /// Returns a reference to the tariff evaluator, if one is set.
    #[must_use]
    pub fn tariff_evaluator(&self) -> Option<&TariffEvaluator> {
        self.tariff_evaluator.as_ref()
    }

    /// Applies a utility grid voltage override through the environment
    /// manager. `voltage_pu == 0.0` signals a utility outage; whether the
    /// home bus stays energized is resolved per step from island-capable
    /// sources (see `GridState::bus_energized`).
    ///
    /// The override is the documented outage setter, and every load's
    /// gating keys on the voltage it stores, so the value is validated
    /// here: exactly `0.0` (the outage signal) or a finite per-unit
    /// voltage in `[0.5, 1.5]`, the band the HELICS voltage contract
    /// admits. Anything else (NaN, infinity, a negative or out-of-band
    /// value, a volts-vs-per-unit mixup) is rejected instead of landing
    /// in the grid state: a NaN override would read as energized by
    /// every per-unit comparison downstream and silently un-gate every
    /// load during an intended outage.
    ///
    /// # Errors
    ///
    /// `HaresError::Dwelling` naming the value and the accepted band when
    /// `voltage_pu` is not exactly `0.0` and not a finite value in
    /// `[0.5, 1.5]` pu.
    pub fn set_grid_voltage(&mut self, voltage_pu: f64) -> Result<()> {
        if !valid_grid_voltage_override(voltage_pu) {
            return Err(HaresError::Dwelling(format!(
                "set_grid_voltage: {voltage_pu} pu is not a valid grid voltage override: \
                 exactly 0.0 (a utility outage) or a finite value in [0.5, 1.5] pu is required"
            )));
        }
        self.install_grid_overrides(Some(voltage_pu), self.grid_frequency_override_hz);
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
        Ok(())
    }

    /// Applies a grid-frequency override through the environment manager,
    /// stored beside the voltage override: the frequency is a first-class
    /// grid input, and a later `set_grid_voltage` never overwrites it.
    ///
    /// The value is validated here: a finite frequency in [40, 80] Hz,
    /// the band that spans both nominal frequencies' governing event
    /// ranges (60 Hz UFLS 57.0-60.5, 50 Hz 47.5-52.0) with transient
    /// headroom while rejecting the unit-mixup and corruption classes.
    /// The environment's grid state carries the frequency every step
    /// (the declared service frequency when no override was given);
    /// equipment reading `GridState::frequency_hz` sees the set value at
    /// the next step. A deviation from the declared nominal frequency by
    /// more than 5.0 Hz emits a structured warning (the disturbance is
    /// accepted, but it is far enough from nominal to be worth flagging).
    ///
    /// # Errors
    ///
    /// `HaresError::Dwelling` naming the value and the accepted band when
    /// `frequency_hz` is not a finite value in [40, 80] Hz.
    pub fn set_frequency(&mut self, frequency_hz: f64) -> Result<()> {
        if !valid_grid_frequency_override(frequency_hz) {
            return Err(HaresError::Dwelling(format!(
                "set_frequency: {frequency_hz} Hz is not a valid grid frequency override: \
                 a finite value in [{GRID_FREQUENCY_HZ_MIN}, {GRID_FREQUENCY_HZ_MAX}] Hz \
                 is required"
            )));
        }
        let nominal_frequency_hz = self.sim_config.grid.frequency_hz;
        if (frequency_hz - nominal_frequency_hz).abs() > 5.0 {
            tracing::warn!(
                requested_frequency_hz = frequency_hz,
                nominal_frequency_hz,
                "grid frequency override deviates from the declared nominal service frequency"
            );
        }
        self.install_grid_overrides(self.grid_voltage_override_pu, Some(frequency_hz));
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
        Ok(())
    }

    /// Composes a grid-override pair onto the declared `sim_config.grid`.
    /// Each override field falls back to the declared service value, so a
    /// voltage call preserves a set frequency and a frequency call preserves
    /// a set voltage; the nominal frequency is always the declared service
    /// frequency, never an override.
    fn composed_grid_state(
        &self,
        voltage_override_pu: Option<f64>,
        frequency_override_hz: Option<f64>,
    ) -> GridState {
        let service = self.sim_config.grid;
        GridState {
            voltage_pu: voltage_override_pu.unwrap_or(service.voltage_pu),
            frequency_hz: frequency_override_hz.unwrap_or(service.frequency_hz),
            nominal_frequency_hz: service.frequency_hz,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        }
    }

    /// Installs a grid-override pair: stores both fields and publishes the
    /// composed state onto the environment, or clears the environment's
    /// override when neither field is set. The setters always set one field;
    /// a runtime-state restore may carry neither, and clearing the override
    /// then reproduces the run that never set one.
    fn install_grid_overrides(
        &mut self,
        voltage_override_pu: Option<f64>,
        frequency_override_hz: Option<f64>,
    ) {
        self.grid_voltage_override_pu = voltage_override_pu;
        self.grid_frequency_override_hz = frequency_override_hz;
        match self.override_grid_state(voltage_override_pu, frequency_override_hz) {
            Some(grid) => self.environment.set_grid_override(grid),
            None => self.environment.clear_grid_override(),
        }
    }

    /// The grid state to publish for an override pair: `None` when neither
    /// field is set (the override is cleared), `Some` of the composed state
    /// otherwise. Shared by the setters and the staged environment's clone,
    /// so a restored run's grid view is composed exactly as the live run's.
    fn override_grid_state(
        &self,
        voltage_override_pu: Option<f64>,
        frequency_override_hz: Option<f64>,
    ) -> Option<GridState> {
        if voltage_override_pu.is_none() && frequency_override_hz.is_none() {
            None
        } else {
            Some(self.composed_grid_state(voltage_override_pu, frequency_override_hz))
        }
    }

    /// The grid view the environment publishes for the live overrides: the
    /// composed override state, or the declared service when neither field is
    /// set. The prior-segment restore (`restore_building_state`) installs
    /// this as its between-steps view.
    fn override_composed_grid(&self) -> GridState {
        self.override_grid_state(
            self.grid_voltage_override_pu,
            self.grid_frequency_override_hz,
        )
        .unwrap_or_else(|| self.composed_grid_state(None, None))
    }

    /// Returns the active grid-frequency override, `None` when the run
    /// runs the declared service frequency (the fallback).
    #[must_use]
    pub fn grid_frequency_override_hz(&self) -> Option<f64> {
        self.grid_frequency_override_hz
    }

    /// Selects the named observation channels into a flat contiguous
    /// vector over the current telemetry snapshot. The observation
    /// dispatch's per-run warn-once gates are this dwelling's own, so a
    /// run's first actor-telemetry fallback resolution warns and a fresh
    /// run's starts fresh.
    ///
    /// # Errors
    ///
    /// The telemetry snapshot's error (see
    /// [`Self::telemetry`](Self::telemetry)), or the dispatch's unknown
    /// field error.
    pub fn observation_vec(&mut self, fields: &[&str]) -> Result<Vec<f64>> {
        let telemetry = self.telemetry()?;
        telemetry.observation_vec(fields, &mut self.observation_warn_once)
    }

    /// Validates the stepped equipment's core-output contract, landing any
    /// plausibility warnings in the run's warning log: the
    /// caller-supplied record is the dwelling's reused scratch, the
    /// warnings drain into the log stamped with the step in force, in
    /// every build.
    fn validate_equipment_contract(&mut self, idx: usize) -> Result<()> {
        self.warning_scratch.clear();
        validate_core_contract(
            self.equipment[idx].descriptor(),
            self.equipment[idx].core_output(),
            &mut self.warning_scratch,
        )?;
        for mut warning in self.warning_scratch.drain(..) {
            warning.step_index = Some(self.clock.current_step);
            self.warnings.push_warning(warning);
        }
        Ok(())
    }

    /// Returns current observable state.
    ///
    /// # Errors
    ///
    /// `HaresError::InvariantViolation` when the outdoor humidity ratio is
    /// negative, `HaresError::NanDetected` when any value feeding the
    /// snapshot (outdoor temperature, zone temperatures, equipment power,
    /// energy-balance residuals) is non-finite in every build profile.
    pub fn telemetry(&self) -> Result<DwellingTelemetry> {
        let mut zone_ids: Vec<ZoneId> = self.latest_env.zones.iter().map(|z| z.id).collect();
        zone_ids.sort_unstable();
        let zone_names: Vec<String> = zone_ids
            .iter()
            .enumerate()
            .map(|(idx, zone)| {
                if idx == 0 {
                    "Indoor".to_string()
                } else {
                    format!("Zone{}", zone.0)
                }
            })
            .collect();
        let zone_temperatures_c: Vec<f64> = zone_ids
            .iter()
            .filter_map(|zone| {
                self.latest_env
                    .zones
                    .iter()
                    .find(|z| z.id == *zone)
                    .map(|z| z.temperature_c)
            })
            .collect();

        // Per-zone energy balance residual from the thermal solver's
        // custom_payload.  The payload carries 5 floats per zone:
        // [zone_id, q_latent_w, m_dot_inf_kg_s, w_outdoor, residual_w].
        let mut energy_balance_residuals = vec![0.0; zone_ids.len()];
        if let Some(thermal_update) = self.latest_env.domains.thermal.get()
            && let Some(payload) = &thermal_update.custom_payload
        {
            let residual_map: HashMap<ZoneId, f64> = payload
                .as_chunks::<5>()
                .0
                .iter()
                .filter_map(|quint| {
                    let zone_raw = quint[0];
                    if zone_raw.is_finite() && zone_raw >= 0.0 {
                        Some((ZoneId(zone_raw as u16), quint[4]))
                    } else {
                        None
                    }
                })
                .collect();
            for (i, zone) in zone_ids.iter().enumerate() {
                energy_balance_residuals[i] = residual_map.get(zone).copied().unwrap_or(0.0);
            }
        }

        let mut setpoint_heat_c = zone_temperatures_c.clone();
        let mut setpoint_cool_c = zone_temperatures_c.clone();
        let mut equipment_names = Vec::with_capacity(self.equipment.len());
        let mut equipment_modes = Vec::with_capacity(self.equipment.len());
        let mut equipment_soc = Vec::with_capacity(self.equipment.len());
        let mut equipment_power_w = Vec::with_capacity(self.equipment.len());

        for (idx, eq) in self.equipment.iter().enumerate() {
            let co = eq.core_output();
            equipment_names.push(eq.descriptor().name.clone());
            equipment_modes.push(co.state.operating_mode.map_or(0.0, |m| m.as_code()));
            equipment_soc.push(co.state.soc.map_or(0.0, |s| s.get()));
            equipment_power_w.push(
                self.delivered_output(idx)
                    .and_then(|delivered| delivered.flows.electric_w)
                    .map_or(0.0, |e| e.net_consumption_w()),
            );

            if let Some(zone_id) = eq.descriptor().zone
                && let Some(zone_idx) = zone_ids.iter().position(|z| *z == zone_id)
                && let Some(sp) = co.state.setpoint_c
            {
                match co.state.operating_mode {
                    // Standard heating mode and all heat-pump-specific heating modes.
                    Some(
                        hares_types::OperatingMode::Heating
                        | hares_types::OperatingMode::HeatingHP
                        | hares_types::OperatingMode::HeatingER
                        | hares_types::OperatingMode::HeatingHPAndER,
                    ) => setpoint_heat_c[zone_idx] = sp,
                    Some(hares_types::OperatingMode::Cooling) => setpoint_cool_c[zone_idx] = sp,
                    _ => {}
                }
            }
        }

        // BTreeMaps keep actor and channel iteration deterministic; a
        // `Telemetry`'s own registration order is insertion order, so its
        // channels are re-collected into a sorted map rather than cloned.
        let mut actor_telemetry: std::collections::BTreeMap<
            String,
            std::collections::BTreeMap<String, f64>,
        > = std::collections::BTreeMap::new();
        let collect_channels = |tel: &hares_types::Telemetry| {
            tel.iter_all()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<std::collections::BTreeMap<String, f64>>()
        };

        // Collect solver feedback actor telemetry (always None, but included for completeness).
        if let Some(tel) = self.solver_feedback_actor.telemetry() {
            actor_telemetry.insert(
                self.solver_feedback_actor.name().to_string(),
                collect_channels(tel),
            );
        }

        for actor in &self.actors {
            if let Some(tel) = actor.telemetry() {
                actor_telemetry.insert(actor.name().to_string(), collect_channels(tel));
            }
        }

        #[cfg(feature = "observe")]
        tracing::debug!(
            step = self.clock.current_step(),
            telemetry_keys = ?actor_telemetry
                .iter()
                .map(|(name, channels)| {
                    (name.clone(), channels.keys().cloned().collect::<Vec<_>>())
                })
                .collect::<Vec<_>>(),
            "actor_telemetry keys at timestep"
        );

        // Snapshot-construction checks: typed errors in every build profile.
        // Non-finite values reach downstream consumers (RL agents,
        // monitor scripts, fleet controller) and cause silent misbehaviour
        // that is far more expensive to diagnose than the check that catches
        // it here.
        let step = self.clock.current_step();
        {
            let w = self.latest_env.weather.outdoor_humidity_ratio;
            if !w.is_finite() || w < 0.0 {
                return Err(HaresError::InvariantViolation {
                    check_name: "outdoor_humidity_ratio_non_negative".to_string(),
                    value: w,
                    tolerance: 0.0,
                });
            }
            // NaN screening on every float field before the telemetry snapshot
            // is emitted.
            self.invariant_checker.check_nan_screen(
                step,
                &[(
                    "outdoor_temp_c",
                    None,
                    self.latest_env.weather.outdoor_temp_c,
                )],
            )?;
            for (i, &t) in zone_temperatures_c.iter().enumerate() {
                if !t.is_finite() {
                    let zid = zone_ids.get(i).copied();
                    return Err(HaresError::NanDetected {
                        step_index: step,
                        zone_id: zid,
                        value_name: "zone_temperature_c".to_string(),
                    });
                }
            }
            for (i, &p) in equipment_power_w.iter().enumerate() {
                if !p.is_finite() {
                    let name = equipment_names.get(i).map(|s| s.as_str()).unwrap_or("?");
                    return Err(HaresError::NanDetected {
                        step_index: step,
                        zone_id: None,
                        value_name: format!("equipment_power_w for '{name}'"),
                    });
                }
            }
            for (i, &p) in energy_balance_residuals.iter().enumerate() {
                if !p.is_finite() {
                    let zid = zone_ids.get(i).copied();
                    return Err(HaresError::NanDetected {
                        step_index: step,
                        zone_id: zid,
                        value_name: "energy_balance_residual".to_string(),
                    });
                }
            }
            if !self.electrical_solver.net_active_w().is_finite() {
                return Err(HaresError::InvariantViolation {
                    check_name: "telemetry_total_power_w_finite".to_string(),
                    value: self.electrical_solver.net_active_w(),
                    tolerance: 0.0,
                });
            }
            if !self.electrical_solver.net_reactive_var().is_finite() {
                return Err(HaresError::InvariantViolation {
                    check_name: "telemetry_reactive_power_var_finite".to_string(),
                    value: self.electrical_solver.net_reactive_var(),
                    tolerance: 0.0,
                });
            }
        }

        // Per-bus electrical breakdown: main bus first, then each declared
        // sub-bus. Empty on a single-bus dwelling, so a legacy caller sees no
        // new surface.
        let bus_telemetry: Vec<BusTelemetry> = if self.roster.bus_topology.has_sub_buses() {
            self.roster
                .bus_topology
                .buses()
                .iter()
                .map(|&bus| BusTelemetry {
                    bus_id: bus,
                    voltage_pu: self.latest_env.grid.bus_voltage_pu(bus),
                    energized: self.latest_env.grid.bus_energized(bus),
                    islanded: self.latest_env.grid.bus_islanded(bus),
                    switchover_unserved_energy_j: self
                        .electrical_solver
                        .bus_switchover_unserved_energy_j(bus),
                })
                .collect()
        } else {
            Vec::new()
        };

        let telem = DwellingTelemetry {
            timestep_index: self.clock.current_step(),
            current_time: self.latest_env.current_time,
            zone_names,
            zone_temperatures_c,
            equipment_names,
            equipment_modes,
            equipment_soc,
            equipment_power_w,
            // The per-DER grid-code trip state, read from each
            // equipment's own telemetry snapshot (0.0 for equipment
            // without the channel: the unconfigured contract).
            equipment_der1547_tripped: self
                .equipment
                .iter()
                .map(|eq| {
                    eq.telemetry()
                        // allowed: the grid-code trip state is the equipment's published
                        // trip telemetry until the DER surface gains a typed field;
                        // the key is the shared tk:: constant.
                        .get(hares_types::telemetry_keys::DER1547_TRIPPED)
                        .unwrap_or(0.0)
                })
                .collect(),
            setpoint_heat_c,
            setpoint_cool_c,
            energy_balance_residuals,
            total_power_w: self.electrical_solver.net_active_w(),
            reactive_power_var: self.electrical_solver.net_reactive_var(),
            // The grid-facing publications (the co-simulation contract,
            // docs/cosim.md): the interchange is exactly 0.0 whenever the
            // utility is out (the breaker is open; the island's internal
            // imbalance surfaces as `island_unserved_w` / `island_excess_w`
            // and the premise balance above, never as a phantom grid
            // load), and the meter's net flow otherwise.
            grid_interchange_w: if self.latest_env.grid.grid_outage() {
                0.0
            } else {
                self.electrical_solver.net_active_w()
            },
            islanded: self.latest_env.grid.any_bus_islanded(),
            bus_voltage_pu: self
                .latest_env
                .grid
                .bus_voltage_pu(hares_types::BusId::MAIN),
            grid_frequency_hz: self.latest_env.grid.frequency_hz,
            bus_telemetry,
            switchover_unserved_energy_j: self.electrical_solver.switchover_unserved_energy_j(),
            nominal_frequency_hz: self.latest_env.grid.nominal_frequency_hz,
            island_unserved_w: self.island_unserved_w,
            island_excess_w: self.island_excess_w,
            outdoor_temp_c: self.latest_env.weather.outdoor_temp_c,
            outdoor_humidity_ratio: self.latest_env.weather.outdoor_humidity_ratio,
            schedule_row: self.latest_env.schedule_row,
            occupants_present: self.scheduled_occupants(),
            actor_telemetry,
            dwelling_failed: self.failed,
            initialized: self.clock.current_step() > 0,
        };

        Ok(telem)
    }

    /// Freezes the observation plan for `fields` against this dwelling:
    /// every field resolved once to a typed source (an outdoor scalar, a
    /// zone or equipment index, a time feature, an actor channel), the
    /// resolution `DwellingTelemetry::to_observation_vec` repeats every
    /// step. An unknown field fails here, naming it.
    ///
    /// # Errors
    ///
    /// `HaresError::Control` naming the first field that resolves to
    /// nothing this dwelling carries.
    pub fn observation_plan(&self, fields: &[String]) -> Result<ObservationPlan> {
        let mut zone_ids: Vec<ZoneId> = self.latest_env.zones.iter().map(|z| z.id).collect();
        zone_ids.sort_unstable();
        let zone_names: Vec<(String, ZoneId)> = zone_ids
            .iter()
            .enumerate()
            .map(|(idx, zone)| {
                let name = if idx == 0 {
                    "Indoor".to_string()
                } else {
                    format!("Zone{}", zone.0)
                };
                (name, *zone)
            })
            .collect();
        // The plan's equipment bindings carry the descriptor's
        // never-reused id beside the position: the live executor resolves
        // the id at read, so a roster change between the plan's build and
        // a read cannot shift a planned field onto another unit.
        let equipment: Vec<(String, EquipmentId)> = self
            .equipment
            .iter()
            .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id))
            .collect();
        // BTreeMap: the same sorted-name order the telemetry's
        // actor_telemetry map reports, so a plan's bare-name fallback
        // searches in the same order on both executors.
        let mut actor_channels: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(tel) = self.solver_feedback_actor.telemetry() {
            actor_channels.insert(
                self.solver_feedback_actor.name().to_string(),
                tel.keys().map(str::to_string).collect(),
            );
        }
        for actor in &self.actors {
            if let Some(tel) = actor.telemetry() {
                actor_channels.insert(
                    actor.name().to_string(),
                    tel.keys().map(str::to_string).collect(),
                );
            }
        }
        let surface = ObservationSurface {
            zone_names,
            equipment,
            actors: actor_channels.into_iter().collect(),
        };
        let refs: Vec<&str> = fields.iter().map(String::as_str).collect();
        let mut warned = ObservationWarnOnce::default();
        ObservationPlan::from_surface(&surface, &refs, &mut warned)
    }

    /// Writes the planned observation into `out`, allocation-free: the
    /// plan's typed sources read the dwelling's live state directly, in
    /// the plan's field order, the values and NaN handling of
    /// `DwellingTelemetry::to_observation_vec` on the same state. Before
    /// the first step (and after a checkpoint restore to step 0) every
    /// slot is NaN.
    ///
    /// # Errors
    ///
    /// `HaresError::Control` when `out`'s length is not the plan's field
    /// count, or when a planned actor channel no longer resolves (the
    /// plan froze a field the dwelling's actors no longer publish).
    pub fn observe_into(&self, plan: &ObservationPlan, out: &mut [f64]) -> Result<()> {
        if out.len() != plan.len() {
            return Err(HaresError::Control(format!(
                "the observation buffer holds {} slots for {} planned fields",
                out.len(),
                plan.len()
            )));
        }
        if self.clock.current_step() == 0 {
            out.fill(f64::NAN);
            return Ok(());
        }
        for (slot, source) in out.iter_mut().zip(plan.sources()) {
            *slot = self.observation_value(source, plan)?;
        }
        Ok(())
    }

    /// One planned field's value, read the way `telemetry()`'s snapshot
    /// builds it: the same sources, the same write order, the same
    /// last-write-wins results, with none of the allocations.
    fn observation_value(&self, source: &ObservationSource, plan: &ObservationPlan) -> Result<f64> {
        let field = source.field.as_str();
        Ok(match &source.kind {
            ObservationKind::OutdoorTemp => self.latest_env.weather.outdoor_temp_c,
            ObservationKind::OutdoorHumidityRatio => self.latest_env.weather.outdoor_humidity_ratio,
            ObservationKind::TotalPowerW => self.electrical_solver.net_active_w(),
            ObservationKind::ReactivePowerVar => self.electrical_solver.net_reactive_var(),
            ObservationKind::GridInterchangeW => {
                if self.latest_env.grid.grid_outage() {
                    0.0
                } else {
                    self.electrical_solver.net_active_w()
                }
            }
            ObservationKind::Islanded => self.latest_env.grid.islanded() as u8 as f64,
            ObservationKind::BusVoltagePu => self
                .latest_env
                .grid
                .bus_voltage_pu(hares_types::BusId::MAIN),
            ObservationKind::GridFrequencyHz => self.latest_env.grid.frequency_hz,
            ObservationKind::NominalFrequencyHz => self.latest_env.grid.nominal_frequency_hz,
            ObservationKind::ZoneTemperature { id, .. } => self.zone_temperature_c(*id)?,
            ObservationKind::SetpointHeat { id, .. } => {
                self.zone_setpoint_c(*id, SetpointSide::Heat)?
            }
            ObservationKind::SetpointCool { id, .. } => {
                self.zone_setpoint_c(*id, SetpointSide::Cool)?
            }
            ObservationKind::ZoneEnergyBalance { id, .. } => self.zone_energy_balance_w(*id),
            ObservationKind::EquipmentSoc { id, .. } => self
                .equipment_soc_by_id(*id, source.field.as_str())?
                .core_output()
                .state
                .soc
                .map_or(0.0, |s| s.get()),
            ObservationKind::EquipmentPower { id, .. } => self
                .delivered_output(self.equipment_position_by_id(*id, source.field.as_str())?)
                .and_then(|delivered| delivered.flows.electric_w)
                .map_or(0.0, |e| e.net_consumption_w()),
            ObservationKind::TimeSin => self.time_feature(false),
            ObservationKind::TimeCos => self.time_feature(true),
            ObservationKind::ScheduleRow => self
                .latest_env
                .schedule_row
                .map_or(f64::NAN, |row| row as f64),
            ObservationKind::OccupantsPresent => self.scheduled_occupants(),
            ObservationKind::ClockHour => fractional_hour(&self.latest_env.current_time),
            ObservationKind::ClockDay => self.latest_env.current_time.ordinal() as f64,
            ObservationKind::ClockStep => self.clock.current_step() as f64,
            ObservationKind::ActorDot { actor, channel } => {
                match self.actor_channel_value(actor, channel) {
                    Some(value) => value,
                    // The dot resolution missed at read time (the actor's
                    // published channel set moved under the plan): the
                    // bare search of the whole field, as the string walk
                    // fell through.
                    None => self.bare_actor_value(field, field, plan)?,
                }
            }
            ObservationKind::ActorBare { channel } => {
                self.bare_actor_value(channel, field, plan)?
            }
        })
    }

    /// A zone's temperature by id, the value the sorted snapshot reports
    /// at the zone's position.
    fn zone_temperature_c(&self, id: ZoneId) -> Result<f64> {
        self.latest_env
            .zones
            .iter()
            .find(|z| z.id == id)
            .map(|z| z.temperature_c)
            .ok_or_else(|| {
                HaresError::Control(format!(
                    "planned zone {id:?} is no longer in the dwelling's zone list"
                ))
            })
    }

    /// The roster position of the planned equipment id, the same
    /// position-into-dwelling-order the plan froze; a roster change since
    /// the plan's build is a typed error naming the planned field and the
    /// missing id, never a shifted read or an index panic.
    fn equipment_position_by_id(&self, id: EquipmentId, field: &str) -> Result<usize> {
        self.equipment
            .iter()
            .position(|eq| eq.descriptor().id == id)
            .ok_or_else(|| {
                HaresError::Control(format!(
                    "planned field `{field}`'s equipment (id {id}) is no longer \
                     in the dwelling's equipment roster"
                ))
            })
    }

    /// The planned equipment unit itself, by its never-reused id.
    fn equipment_soc_by_id(&self, id: EquipmentId, field: &str) -> Result<&dyn Equipment> {
        let position = self.equipment_position_by_id(id, field)?;
        let eq = &self.equipment[position];
        Ok(eq.as_ref())
    }

    /// The per-zone setpoint the telemetry snapshot reports: the zone
    /// temperature as the base, overridden by the LAST equipment in
    /// dwelling order whose zone matches, that holds a setpoint and runs
    /// the matching operating mode.
    fn zone_setpoint_c(&self, id: ZoneId, side: SetpointSide) -> Result<f64> {
        let mut value = self.zone_temperature_c(id)?;
        for eq in &self.equipment {
            if eq.descriptor().zone != Some(id) {
                continue;
            }
            let co = eq.core_output();
            let Some(sp) = co.state.setpoint_c else {
                continue;
            };
            let heating = matches!(
                co.state.operating_mode,
                Some(
                    hares_types::OperatingMode::Heating
                        | hares_types::OperatingMode::HeatingHP
                        | hares_types::OperatingMode::HeatingER
                        | hares_types::OperatingMode::HeatingHPAndER
                )
            );
            let cooling = matches!(
                co.state.operating_mode,
                Some(hares_types::OperatingMode::Cooling)
            );
            if matches!(side, SetpointSide::Heat) && heating {
                value = sp;
            }
            if matches!(side, SetpointSide::Cool) && cooling {
                value = sp;
            }
        }
        Ok(value)
    }

    /// The per-zone energy-balance residual the snapshot reports: the last
    /// thermal payload quintuple naming the zone wins, 0.0 when none does.
    fn zone_energy_balance_w(&self, id: ZoneId) -> f64 {
        let mut value = 0.0;
        if let Some(thermal_update) = self.latest_env.domains.thermal.get()
            && let Some(payload) = &thermal_update.custom_payload
        {
            for quint in payload.as_chunks::<5>().0 {
                let zone_raw = quint[0];
                if zone_raw.is_finite() && zone_raw >= 0.0 && ZoneId(zone_raw as u16) == id {
                    value = quint[4];
                }
            }
        }
        value
    }

    /// The `time_sin` / `time_cos` feature off the live clock.
    fn time_feature(&self, cos: bool) -> f64 {
        use chrono::Timelike;
        let t = &self.latest_env.current_time;
        let fhour = t.hour() as f64 + t.minute() as f64 / 60.0 + t.second() as f64 / 3600.0;
        let phase = 2.0 * std::f64::consts::PI * fhour / 24.0;
        if cos {
            libm::cos(phase)
        } else {
            libm::sin(phase)
        }
    }

    /// The value one actor's published telemetry holds for `channel`: the
    /// last actor registered under `actor` that publishes telemetry wins,
    /// the solver-feedback actor having been inserted first.
    fn actor_channel_value(&self, actor: &str, channel: &str) -> Option<f64> {
        let mut found: Option<&hares_types::Telemetry> = None;
        if self.solver_feedback_actor.name() == actor
            && let Some(tel) = self.solver_feedback_actor.telemetry()
        {
            found = Some(tel);
        }
        for candidate in &self.actors {
            if candidate.name() == actor
                && let Some(tel) = candidate.telemetry()
            {
                found = Some(tel);
            }
        }
        // allowed: the actor's telemetry keys are the actor's own declared
        // output channels, user-defined strings; the plan froze the
        // channel's spelling at build.
        found.and_then(|tel| tel.get(channel))
    }

    /// The bare-name fallback: the first actor in the plan's sorted-name
    /// order whose published telemetry holds `channel`.
    fn bare_actor_value(&self, channel: &str, field: &str, plan: &ObservationPlan) -> Result<f64> {
        for actor_name in plan.actor_order() {
            let mut found: Option<&hares_types::Telemetry> = None;
            if self.solver_feedback_actor.name() == actor_name.as_str()
                && let Some(tel) = self.solver_feedback_actor.telemetry()
            {
                found = Some(tel);
            }
            for candidate in &self.actors {
                if candidate.name() == actor_name.as_str()
                    && let Some(tel) = candidate.telemetry()
                {
                    found = Some(tel);
                }
            }
            // allowed: the actor's telemetry keys are the actor's own
            // declared output channels, user-defined strings; the plan
            // froze the channel's spelling at build.
            if let Some(tel) = found
                && let Some(value) = tel.get(channel)
            {
                return Ok(value);
            }
        }
        Err(HaresError::Control(format!(
            "unknown telemetry field key `{field}`"
        )))
    }

    /// Re-derives every random stream the dwelling holds from
    /// `master_seed`, with the stream indices construction uses, each at
    /// its start (word position zero): the dwelling's own stream 0, every
    /// event-load equipment's stream (its identity nonce kept, the
    /// dwelling's generator key replaced) and every built-in EV driver
    /// actor's stream recorded at the roster's last commit. Nothing else
    /// changes: the generated schedule's behavioral draws are build-time
    /// constants, not runtime streams, so a reseed does not re-draw them
    /// (the full rebuild under another seed is
    /// `DwellingBlueprint::build_with_seed`), and the reset that restores
    /// a warmed-up snapshot is `load_state` and then this, no
    /// re-construction, no second warm-up.
    ///
    /// A component the dwelling seeded whose class does not implement the
    /// trait's `reseed` fails here naming it, instead of silently keeping
    /// its old stream.
    ///
    /// # Errors
    ///
    /// `HaresError::Dwelling` when a recorded actor is gone, or a seeded
    /// component's `reseed` refuses.
    pub fn reseed(&mut self, master_seed: u64) -> Result<()> {
        // The scenario-mixed derivation with this dwelling's own declared
        // scenario, the reseed's seed in the master-seed position: the
        // gym's per-episode reset enters here, so an episode seed
        // composes with the scenario seed, and two episodes sharing an
        // episode seed under different scenarios draw disjoint streams.
        let scenario_seed = self.blueprint.settings.sim_config.scenario_seed;
        let stream_seed =
            hares_types::rng::dwelling_seed_scenario(master_seed, scenario_seed, self.bldg_id);
        // The dwelling's own stream, at its start.
        self.rng = derive_dwelling_rng_scenario(master_seed, scenario_seed, self.bldg_id);
        // Every event-load equipment's stream: the identity nonce
        // construction assigned is kept, the generator starts over.
        for eq in &mut self.equipment {
            if eq.uses_rng_stream() {
                eq.reseed(stream_seed).map_err(|err| {
                    HaresError::Dwelling(format!(
                        "reseeding equipment '{}': {err}",
                        eq.descriptor().name
                    ))
                })?;
            }
        }
        // The recorded built-in actors: the last actor registered under a
        // recorded name holds the stream (the roster's own
        // last-insert-wins rule), and it keeps that stream's nonce.
        for name in self.seeded_stream_actors.clone() {
            let actor = self
                .actors
                .iter_mut()
                .rev()
                .find(|candidate| candidate.name() == name)
                .ok_or_else(|| {
                    HaresError::Dwelling(format!(
                        "the recorded random-stream actor '{name}' is no longer in the dwelling"
                    ))
                })?;
            actor
                .reseed(stream_seed)
                .map_err(|err| HaresError::Dwelling(format!("reseeding actor '{name}': {err}")))?;
        }
        Ok(())
    }

    /// Every seeded component's random-stream state, in construction
    /// order: the dwelling's own stream first, then each event-load
    /// equipment's, then each recorded actor's. The reproducibility
    /// checks read this; a reseeded dwelling's vector equals a fresh
    /// build's construction assignment, component for component.
    pub fn seeded_streams(&self) -> Vec<SeededStream> {
        let mut out = Vec::new();
        out.push(SeededStream {
            component: "dwelling".to_string(),
            state: hares_types::rng::RngStreamState {
                seed: self.rng.get_seed(),
                stream: self.rng.get_stream(),
                word_pos: self.rng.get_word_pos(),
            },
        });
        for eq in &self.equipment {
            if let Some(state) = eq.rng_stream_state() {
                out.push(SeededStream {
                    component: format!("equipment '{}'", eq.descriptor().name),
                    state,
                });
            }
        }
        for actor in &self.actors {
            if self
                .seeded_stream_actors
                .iter()
                .any(|name| name == actor.name())
                && let Some(state) = actor.rng_stream_state()
            {
                out.push(SeededStream {
                    component: format!("actor '{}'", actor.name()),
                    state,
                });
            }
        }
        out
    }

    /// Verify one successful HVAC equipment step against its own port delta.
    /// `rollback_ports` holds the pre-equipment snapshot captured by the
    /// validation block, so summing the delta over every zone supports valid
    /// served/basement delivery without letting separate units' meter errors
    /// cancel. Only `HvacHeating` and `HvacCooling` participate; duct loss,
    /// jacket loss, dehumidification, and internal gains have separate
    /// accounting contracts.
    fn verify_equipment_thermal_consistency(&self, idx: usize) -> Result<()> {
        validate_port_core_thermal_consistency(
            self.equipment[idx].descriptor(),
            self.equipment[idx].core_output(),
            &self.rollback_ports,
            &self.ports,
            Some(self.clock.current_step()),
        )
    }

    /// Drains and returns the warnings accumulated since the previous
    /// call. The drain is bounded ([`WarningLog::CAPACITY`]); if warnings
    /// were dropped since the last drain, the final entry reports how
    /// many. The run's own record (every warning, the first
    /// [`WarningLog::CAPACITY`] of the run) is the finished run's
    /// `RunResult.warnings` and is not drained by this.
    pub fn take_warnings(&mut self) -> Vec<Warning> {
        self.warnings.take()
    }

    /// Run-total health counters for this dwelling (port rollbacks, rejected
    /// control signals, clamped actions, curve-index clamps, warm-up
    /// outcome). Recorded unconditionally in every build profile; never
    /// reset per step.
    #[must_use]
    pub fn health(&self) -> &RunHealth {
        &self.health
    }

    /// Whether an earlier failure has permanently ended this run. The
    /// Python batch bridge reads this after a detached operation to tell a
    /// latched exception apart from a nonterminal control-dispatch failure.
    #[must_use]
    pub fn has_terminal_error(&self) -> bool {
        self.terminal_error.is_some()
    }

    /// The per-equipment enforcement block's switch, the validation bench's
    /// measurement instrument: `false` skips, for this dwelling's steps,
    /// the pre-step rollback capture and the per-equipment validations
    /// (`validate_equipment_contract`,
    /// `validate_port_core_electrical_consistency`, and HVAC thermal
    /// consistency), the block the bench's
    /// comparison arm prices. The off state also forfeits the capture a
    /// failed equipment step's rollback restores from, so it is the bench's
    /// own measurement act, never a supported run mode: construction
    /// enables the block and no run path clears it.
    #[doc(hidden)]
    pub fn set_step_validation_enabled(&mut self, enabled: bool) {
        self.step_validation_enabled = enabled;
    }

    /// Adds to the run-total clamped-actions counter.
    ///
    /// # Errors
    ///
    /// A count whose run total crosses the run's health policy limit for
    /// clamped actions returns the `HealthPolicyViolation` that ends the
    /// run (the counter still lands first).
    pub fn record_clamped_actions(&mut self, count: u64) -> Result<()> {
        self.health.clamped_actions = self.health.clamped_actions.saturating_add(count);
        self.record_replay_blocker(hares_types::ReplayBlocker::ExternalInput);
        let total = self.health.clamped_actions;
        self.escalate_on_limit(
            HealthEvent::ClampedAction,
            total,
            Self::CLAMPED_ACTIONS_SOURCE,
        )
    }

    /// The source a clamped-action violation names when the count arrived
    /// through `record_clamped_actions`: the caller clips whole action
    /// vectors, so no single equipment or actor owns the clamp.
    const CLAMPED_ACTIONS_SOURCE: &'static str = "actions";

    /// The run's health policy limit for `event`, when the run-total
    /// `count` crosses it. The step index of a violation is None during
    /// warm-up (warm-up replays are not steps of the run).
    fn escalate_on_limit(&mut self, event: HealthEvent, count: u64, source: &str) -> Result<()> {
        let Some(limit) = self.sim_config.health_policy.limit_for(event) else {
            return Ok(());
        };
        if count <= limit {
            return Ok(());
        }
        let step_index = (!self.is_warming_up).then_some(self.clock.current_step);
        Err(
            self.latch_health_violation(HaresError::HealthPolicyViolation {
                event,
                step_index,
                origin: source.to_string(),
                count,
                limit,
            }),
        )
    }

    /// Latches the run ended at `violation` and returns it: the same run
    /// end the failure budget and a callback error use, so every later
    /// step returns the same error without stepping anything.
    fn latch_health_violation(&mut self, violation: HaresError) -> HaresError {
        self.terminal_error = Some(violation.clone());
        violation
    }

    /// A gate over this step's rejected-control-signal counting, with the
    /// policy's limit for it (the run total is the gate's baseline; the
    /// pass lands its own count through `end_dispatch_pass`). The limit
    /// comes through `limit_for`, the one policy-to-event mapping, so a
    /// change of event or limit cannot drift between two readers.
    fn rejection_gate(&self) -> RejectionGate {
        RejectionGate::new(
            self.health.rejected_control_signals,
            self.sim_config
                .health_policy
                .limit_for(HealthEvent::RejectedControlSignal),
        )
    }

    /// Observed counterpart of the final solver-derived reconciliation pass.
    #[cfg(feature = "observe")]
    fn dispatch_ideal_reconciliation_pass_observed_into(
        &mut self,
        signals: &mut Vec<DispatchedSignal>,
    ) -> Result<()> {
        let mut gate = self.rejection_gate();
        let dispatched = self
            .control_dispatcher
            .dispatch_ideal_reconciliation_into_observed_into(
                &mut self.equipment,
                &mut self.warnings,
                &mut gate,
                signals,
            );
        self.finish_dispatch_pass(gate, dispatched)
    }

    /// Ends one dispatch pass: the pass's count lands on the run total,
    /// and a crossing the pass recorded becomes the latched violation that
    /// ends the run naming the rejection's source.
    fn end_dispatch_pass(&mut self, gate: RejectionGate) -> Result<()> {
        let (counted, crossing) = gate.into_parts();
        self.health.rejected_control_signals += counted;
        match crossing {
            Some(crossing) => self.escalate_on_limit(
                HealthEvent::RejectedControlSignal,
                crossing.count,
                &crossing.source,
            ),
            None => Ok(()),
        }
    }

    /// One plain dispatch pass under the run's health policy.
    fn dispatch_pass(&mut self) -> Result<()> {
        let mut gate = self.rejection_gate();
        let dispatched = self.control_dispatcher.dispatch_into(
            &mut self.equipment,
            &mut self.warnings,
            &mut gate,
        );
        self.finish_dispatch_pass(gate, dispatched)
    }

    /// Apply the final ideal-capacity replacements computed from the step's
    /// committed controls. This is not a new actor decision: the controls
    /// that already won priority are inputs to these replacements.
    fn dispatch_ideal_reconciliation_pass(&mut self) -> Result<()> {
        let mut gate = self.rejection_gate();
        let dispatched = self.control_dispatcher.dispatch_ideal_reconciliation_into(
            &mut self.equipment,
            &mut self.warnings,
            &mut gate,
        );
        self.finish_dispatch_pass(gate, dispatched)
    }

    /// One observed dispatch pass under the run's health policy: the
    /// dispatched signals append to `signals` (the step's merge target,
    /// cleared once per step by its holder) and the pass's own same-tier
    /// conflicts replace the passed list's content. `Some(list)` marks the
    /// pass whose conflicts the merged capture keeps (the pre-pass's);
    /// `None` marks the passes whose conflicts record to the scan's own
    /// scratch and are discarded by the merge's own contract.
    #[cfg(feature = "observe")]
    fn dispatch_pass_observed_into(
        &mut self,
        signals: &mut Vec<DispatchedSignal>,
        conflicts: Option<&mut Vec<SameTierConflict>>,
    ) -> Result<()> {
        let mut gate = self.rejection_gate();
        let dispatched = self.control_dispatcher.dispatch_into_observed_into(
            &mut self.equipment,
            &mut self.warnings,
            &mut gate,
            signals,
            conflicts,
        );
        self.finish_dispatch_pass(gate, dispatched)
    }

    /// Lands one dispatch pass's rejection count and, when the pass aborted
    /// on a host equipment, latches the host failure so every later step runs
    /// no equipment or actor work and returns it. A count escalation that
    /// fires alongside the host failure is logged and warned rather than
    /// dropped; the host failure remains the run's cause.
    fn finish_dispatch_pass(&mut self, gate: RejectionGate, dispatched: Result<()>) -> Result<()> {
        match dispatched {
            Ok(()) => self.end_dispatch_pass(gate),
            Err(err) => {
                if let Err(count_err) = self.end_dispatch_pass(gate) {
                    tracing::error!(
                        host_error = %err,
                        count_error = %count_err,
                        "dispatch aborted by host equipment while the rejection count also escalated"
                    );
                    self.warnings.push_from(
                        "control",
                        format!(
                            "the rejection count escalated while a host equipment aborted \
                             dispatch: {count_err}"
                        ),
                    );
                }
                self.terminal_error = Some(err.clone());
                Err(err)
            }
        }
    }

    #[cfg(feature = "profiling")]
    #[must_use]
    pub fn profiling_summary(&self) -> DwellingProfilingSummary {
        let mut summary = self.profiling.clone();
        // The one field not accumulated per step: the peak resident size is
        // monotone, so a single read at summary time adds nothing to per-step
        // reads and the per-step work pays for no /proc parsing.
        summary.memory_high_water_kb = current_process_hwm_kb();
        // The run's per-actor totals, read from the run's store at summary
        // time like the high-water mark: the hot path never clones a name.
        summary.per_actor = self.actor_timings.timings().to_vec();
        summary
    }

    /// Enables the step observer with a ring buffer of the given capacity.
    ///
    /// Calling this again replaces any existing buffer and discards buffered snapshots.
    /// Also re-initialises the post-hoc diagnostic accumulator when the run
    /// requested the diagnostics report.
    #[cfg(feature = "observe")]
    pub fn enable_observer(&mut self, capacity: usize) {
        self.observer_buf = Some(ObserverBuffer::new(capacity));
        if self.diagnostics {
            self.initialize_diagnostic_accum();
        }
    }

    /// Initialises (or re-initialises) the post-hoc diagnostic accumulator from
    /// current zone and equipment state.  Call after `enable_observer()` and
    /// after any equipment add/remove that changes the equipment list.
    #[cfg(feature = "observe")]
    fn initialize_diagnostic_accum(&mut self) {
        let zone_ids: Vec<ZoneId> = self.latest_env.zones.iter().map(|z| z.id).collect();
        let equipment_names: Vec<String> = self
            .equipment
            .iter()
            .map(|eq| eq.descriptor().name.clone())
            .collect();
        let equipment_zones: Vec<Option<ZoneId>> = self
            .equipment
            .iter()
            .map(|eq| eq.descriptor().zone)
            .collect();
        self.diagnostic_accum = Some(DiagnosticAccumulator::new(
            &zone_ids,
            &self.zone_is_conditioned,
            &equipment_names,
            &equipment_zones,
        ));
    }

    /// Drains all buffered step snapshots.
    #[cfg(feature = "observe")]
    pub fn drain_observations(&mut self) -> Vec<StepSnapshot> {
        self.observer_buf
            .as_mut()
            .map(|buf| buf.drain())
            .unwrap_or_default()
    }

    /// Returns a reference to the observer buffer, if enabled.
    #[cfg(feature = "observe")]
    #[must_use]
    pub fn observer_buffer(&self) -> Option<&ObserverBuffer> {
        self.observer_buf.as_ref()
    }

    /// Pushes a warning string into the internal warning queue, from the
    /// `python` source (the injected-warning surface's producer).
    pub fn push_warning(&mut self, msg: String) {
        self.warnings.push_from("python", msg);
    }

    /// Returns the record batches the run's first `Memory` report retained
    /// so far. A run with no `Memory` report retains nothing (a file
    /// destination streams and drops its batches): the callers that read a
    /// frame fall back to the step history.
    #[must_use]
    pub fn flushed_batches(&self) -> &[arrow::record_batch::RecordBatch] {
        match self.recorders.iter().find(|recorder| recorder.is_memory()) {
            Some(recorder) => recorder.flushed_batches(),
            None => &[],
        }
    }

    /// Attaches a batch callback: the named report's recorder hands it
    /// every flushed batch of that report, in flush order, with the batch
    /// index counting from 0. The callback runs inside the flush that
    /// built the batch; an error from it fails the run at that step with
    /// [`HaresError::Callback`] and the run stays ended (every later step
    /// returns the error without stepping anything). No batch reaches the
    /// callback after the run's outputs are published (the final partial
    /// batch at close, today).
    ///
    /// The report names one of the configuration's reports; the
    /// `Callback` destination marker, when it lands, turns the attachment
    /// into the report's own declaration.
    ///
    /// # Errors
    ///
    /// An unknown report name (the configuration declares no such report),
    /// or rows already recorded (the destinations freeze with the first
    /// recorded row): a typed [`HaresError::Callback`] naming the report.
    pub fn attach_callback(
        &mut self,
        report: &str,
        callback: Box<dyn BatchCallback>,
    ) -> Result<()> {
        let report_index = self.reports.iter().position(|spec| spec.name == report);
        let report_index = report_index.ok_or_else(|| HaresError::Callback {
            report: report.to_string(),
            message: if self.reports.is_empty() {
                format!("unknown report '{report}': the configuration declares no reports")
            } else {
                let names = self
                    .reports
                    .iter()
                    .map(|spec| spec.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unknown report '{report}': the configuration declares reports {names}")
            },
        })?;
        if self.recorded_rows().is_some_and(|rows| rows > 0) {
            return Err(HaresError::Callback {
                report: report.to_string(),
                message: "rows were already recorded: the destinations freeze with the first \
                          recorded row, so attach the callback before the run starts"
                    .to_string(),
            });
        }
        let attachment = CallbackAttachment::new(report, self.bldg_id, callback);
        self.recorders[report_index].attach_callback(attachment.clone());
        self.attached_callback = Some(attachment);
        Ok(())
    }

    /// Rows written to the run's recorders over the run; `None` when no
    /// recorder was constructed (no report is configured).
    #[must_use]
    pub fn recorded_rows(&self) -> Option<usize> {
        self.recorders.first().map(StreamingRecorder::total_rows)
    }

    /// Whether this run records output: a report is configured, or the run
    /// requested metrics (whose accumulator is fed from the row plan's
    /// producer slots per step).
    fn recording_enabled(&self) -> bool {
        !self.reports.is_empty() || self.sim_config.metrics
    }

    /// Populates `latest_env.equipment_core` and `latest_env.equipment_telemetry`
    /// by snapshotting the current `core_output()` and `telemetry()` from every
    /// equipment instance. Called by `restore_building_state` so that the first
    /// post-restore step's actors see committed equipment state rather than an
    /// empty map (which would force fallback paths in SOC-dependent actors like
    /// `EvDriverActor` and `BatteryManagementActor`).
    fn snapshot_equipment_state(&mut self) {
        self.latest_env.equipment_core.clear();
        self.latest_env
            .equipment_telemetry
            .retain(|name, _| name == hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY);

        for idx in 0..self.equipment.len() {
            self.snapshot_equipment_entry(idx);
        }
    }

    /// The per-equipment snapshot body the step path and
    /// `snapshot_equipment_state` share: one equipment's core output and
    /// telemetry copied into `latest_env`. The copies are in place:
    /// `clone_from` on the existing entry overwrites the map's `f64`
    /// values and the latches, so a steady-state snapshot (every key
    /// registered at init) allocates nothing beyond a brand-new
    /// equipment's first entry.
    fn snapshot_equipment_entry(&mut self, idx: usize) {
        let eq = self.equipment[idx].as_ref();
        let desc = eq.descriptor();
        // The roster's equipment ids are index-parallel with `self.equipment`
        // (`install_roster_caches` builds them from the same vector), so the
        // id resolves positionally with no name hashing.
        let id = self.roster.equipment_ids[idx];
        // Identity desync invariant: the roster ids are rebuilt only by a
        // roster change, while equipment-side consumers read
        // `descriptor().id` live. A divergence here means some code path
        // mutated an equipment's id after registration, so every id-keyed
        // lookup would address the wrong equipment. No public API can reach
        // it; this assert catches any future internal mutator.
        debug_assert_eq!(
            id, desc.id,
            "equipment '{}' id drifted from its registered identity",
            desc.name
        );
        self.latest_env
            .equipment_core
            .insert(id, eq.core_output().clone());

        let telemetry = eq.telemetry();
        match self.latest_env.equipment_telemetry.get_mut(&desc.name) {
            Some(existing) => existing.clone_from(telemetry),
            None => {
                self.latest_env
                    .equipment_telemetry
                    .insert(desc.name.clone(), telemetry.clone());
            }
        }
    }

    /// Installs a custom domain solver and reserves its update slot in
    /// the environment state. The returned handle is the slot the
    /// solver's update is readable through after each step
    /// ([`hares_types::DomainSlots::custom`]); it is resolved once, at
    /// installation. The install records the caller-actor replay
    /// blocker: the solver is caller code the run steps with, which no
    /// replay rebuilds.
    ///
    /// # Errors
    ///
    /// Names the id when the solver's domain is one of the fixed slots,
    /// is already installed, or when the dwelling has already stepped:
    /// the step path's slot set is fixed once stepping starts.
    pub fn install_domain_solver(
        &mut self,
        solver: Box<dyn DomainSolver>,
    ) -> Result<hares_types::CustomDomainSlot> {
        let id = solver.domain_id();
        if self.clock.current_step > 0 {
            return Err(HaresError::InvalidState(format!(
                "custom domain solver for {id:?} cannot be installed after the dwelling's first step"
            )));
        }
        let slot = self.latest_env.domains.install_custom(id)?;
        self.custom_update_bufs
            .push(hares_types::DomainUpdate::empty(id));
        self.custom_solver_slots.push(slot);
        self.custom_domain_solvers.push(solver);
        self.record_replay_blocker(hares_types::ReplayBlocker::CallerActor);
        Ok(slot)
    }

    /// Accumulates occupancy-driven internal heat gains into zone thermal ports.
    ///
    /// The occupant count the schedule carries for the current step: the
    /// occupancy column's value times the resident scale, the product
    /// [`Self::apply_occupancy_gains`] deposits as gains. 0.0 when the
    /// dwelling carries no occupancy column (an intentionally unoccupied
    /// dwelling: no column, no occupants). NaN before the first step,
    /// where no schedule row has been read yet (the observation's
    /// uninitialized contract; the row is unread there). After a step,
    /// the column with an absent payload cannot occur: the step's own
    /// gains read the same payload and would have failed it.
    fn scheduled_occupants(&self) -> f64 {
        let Some(col_idx) = self.occupancy_column_idx else {
            return 0.0;
        };
        self.latest_env
            .domains
            .schedule
            .get()
            .and_then(|u| u.custom_payload.as_ref())
            .and_then(|p| p.get(col_idx))
            .map_or(f64::NAN, |fraction| fraction * self.occupancy_scale)
    }

    /// Reads the current occupancy count from the schedule payload carried in
    /// `latest_env`'s schedule slot, then deposits gains into the **conditioned
    /// (indoor) zone only** — matching OCHRE behaviour where occupant heat is
    /// applied solely to the `indoor_zone`:
    ///   - sensible convective: `n_occupants × OCCUPANT_SENSIBLE_GAIN_W × OCCUPANT_CONVECTIVE_FRACTION`
    ///   - sensible radiative:  `n_occupants × OCCUPANT_SENSIBLE_GAIN_W × OCCUPANT_RADIATIVE_FRACTION`
    ///   - latent:              `n_occupants × OCCUPANT_LATENT_GAIN_W`
    ///
    /// If no occupancy column is present in the schedule the method returns without
    /// side-effects.  Construction-time validation in `from_preparsed` guarantees that
    /// when an Occupancy spec exists the schedule always includes an occupancy column,
    /// so a `None` column index here indicates an intentionally unoccupied dwelling
    /// (e.g. BESTEST base cases with `occupants_present: false`).
    fn apply_occupancy_gains(&mut self) -> Result<()> {
        let Some(col_idx) = self.occupancy_column_idx else {
            return Ok(());
        };

        // Construction-time validation guarantees the schedule domain exists
        // and carries a payload when occupancy_column_idx is Some.  Absence at
        // step time is a programming error (schedule update not pushed).
        let n_occupants = self
            .latest_env
            .domains
            .schedule
            .get()
            .and_then(|u| u.custom_payload.as_ref())
            .and_then(|p| p.get(col_idx))
            .copied()
            .expect(
                "SCHEDULE_DOMAIN_ID payload absent at step time: \
                 construction validated occupancy column exists in schedule; \
                 environment update must always push the schedule domain payload.",
            )
            * self.occupancy_scale;

        if n_occupants <= 0.0 {
            return Ok(());
        }

        let sensible_w = n_occupants * OCCUPANT_SENSIBLE_GAIN_W * OCCUPANT_CONVECTIVE_FRACTION;
        let radiant_w = n_occupants * OCCUPANT_SENSIBLE_GAIN_W * OCCUPANT_RADIATIVE_FRACTION;
        let latent_w = n_occupants * OCCUPANT_LATENT_GAIN_W;

        let indoor_zone = self.thermal_solver.config().indoor_zone_id;
        self.ports.accumulate(&PortContribution::Thermal {
            zone: indoor_zone,
            sensible_gain_w: sensible_w,
            radiant_gain_w: radiant_w,
            latent_gain_w: latent_w,
            category: ThermalCategory::InternalGain,
        })?;

        Ok(())
    }

    /// Iterative warm-up convergence by the EnergyPlus warm-up convergence
    /// criteria (`vendors/EnergyPlus/src/EnergyPlus/HeatBalanceManager.cc:3309-3430`,
    /// `CheckWarmupConvergence`; the tolerances and day counts
    /// `idd/Energy+.idd.in:536-575`, `Building` fields N2 to N5).
    ///
    /// Repeatedly simulates the run's first 24-hour day. After each warm-up
    /// day, for every zone (EnergyPlus compares every zone, unconditioned
    /// included):
    /// - the daily maximum zone air temperature changed from the previous
    ///   warm-up day by at most `temperature_tolerance_c` delta C
    ///   (`:3330-3336`), and the daily minimum the same (`:3342-3348`);
    /// - the daily peak HVAC heating delivered to the zone: when today's
    ///   peak exceeds 1e-4 W, both days' peaks are floored at 100 W
    ///   (`MinLoad`, `:3320`) and the relative change must be at most
    ///   `loads_tolerance` (`:3350-3364`); a peak at or below 1e-4 W passes;
    /// - the daily peak HVAC cooling delivered to the zone, the same rule
    ///   (`:3366-3380`).
    ///
    /// Warm-up ends when every zone's four checks pass on a day at or after
    /// `min_days`, or when `max_days` days have run. At the maximum without
    /// convergence the run continues with the outcome recorded and a warning
    /// naming the zones whose checks failed, EnergyPlus's `ShowSevereError`
    /// per unconverged zone (`:3382-3424`). A day's recorded quantity that
    /// is not finite is never a comparison result: it fails the run with
    /// `NanDetected` naming the zone and the day.
    ///
    /// The outcome (days run, convergence, the final day's residuals) is
    /// recorded on [`Self::health`] at every return path once warm-up runs.
    /// Once warm-up runs, both the success and failure paths restore every
    /// actor's pre-warm-up state, reset every equipment item's stochastic
    /// state, restore the dwelling RNG, preserve any pending explicit price and
    /// tariff billing state, and rewind the production clock to step 0, so the
    /// next [`Self::step`] or [`Self::simulate`] runs the full configured
    /// horizon independently of the warm-up day count. Actor-interest
    /// history starts fresh with the restarted production horizon. An actor
    /// whose restore fails still completes the remaining cleanup: its error is
    /// returned when warm-up otherwise succeeded, or logged and recorded as a
    /// `"warmup"` warning while the primary warm-up error is returned when
    /// warm-up also failed. A dwelling whose clock cannot hold one replay day
    /// is refused before any state changes; configure warm-up at build time so
    /// assembly can size the replay clock and forcing table for it. A dwelling
    /// that has already committed a production step is likewise refused:
    /// rewinding its clock cannot reconstruct that step's thermal and run state.
    pub fn run_warmup_converged(&mut self, warmup: &hares_input::WarmupConfig) -> Result<u32> {
        WarmupRunner::run_converged(self, warmup)
    }

    /// Returns true if an actor interest was triggered by state changes
    /// between the previous step and the current step.
    fn interest_triggered(
        interest: &ActorInterest,
        env: &EnvironmentState,
        filter: &InterestFilterState<'_>,
    ) -> bool {
        let InterestFilterState {
            prev_zone_temps,
            prior_zone_temps,
            prev_price_signal,
            prev_equipment_modes,
            equipment_id_by_name,
            equipment,
        } = filter;
        match interest {
            ActorInterest::EveryStep => true,
            ActorInterest::ZoneTemperatureDelta { zone, threshold_c } => {
                let current = env
                    .zones
                    .iter()
                    .find(|z| z.id == *zone)
                    .map(|z| z.temperature_c);
                match (current, prior_zone_temps.get(zone)) {
                    (Some(current), Some(prev)) => (current - prev).abs() >= *threshold_c,
                    (Some(_), None) => true,
                    _ => false,
                }
            }
            ActorInterest::TimeOfDay { hour } => env.civil_time().hour() as u8 == *hour,
            ActorInterest::EquipmentModeChange { target } => Self::equipment_mode_changed(
                target,
                env,
                prev_equipment_modes,
                equipment_id_by_name,
                equipment,
            ),
            ActorInterest::PriceSignalChange => {
                prev_zone_temps.is_empty() || env.price_signal != **prev_price_signal
            }
        }
    }

    /// Checks whether the operating mode of the equipment identified by `target`
    /// has changed since the previous step.
    fn equipment_mode_changed(
        target: &DispatchTarget,
        env: &EnvironmentState,
        prev_equipment_modes: &HashMap<EquipmentId, Option<OperatingMode>>,
        equipment_id_by_name: &HashMap<String, EquipmentId>,
        equipment: &[Box<dyn Equipment>],
    ) -> bool {
        match target {
            DispatchTarget::ByName(name) => {
                let Some(&id) = equipment_id_by_name.get(name.as_ref()) else {
                    return false;
                };
                let current = env
                    .equipment_core
                    .get(&id)
                    .and_then(|co| co.state.operating_mode);
                let prev = prev_equipment_modes.get(&id).copied().flatten();
                current != prev
            }
            DispatchTarget::ByEndUse(end_use) => {
                // The widest reach, so a dual-mode unit's flip out of the
                // target's mode wakes the actor as well as its flip into it.
                for eq in equipment {
                    if addressed_by_end_use(&**eq, end_use, EndUseReach::ThermostatAxis) {
                        let desc = eq.descriptor();
                        let Some(&id) = equipment_id_by_name.get(&desc.name) else {
                            continue;
                        };
                        let current = env
                            .equipment_core
                            .get(&id)
                            .and_then(|co| co.state.operating_mode);
                        let prev = prev_equipment_modes.get(&id).copied().flatten();
                        if current != prev {
                            return true;
                        }
                    }
                }
                false
            }
        }
    }

    /// The output an equipment delivered in the latest step: its core
    /// output, or `None` when that step failed and was rolled back (it
    /// delivered nothing, while its core output still holds an earlier
    /// step's values).
    fn delivered_output(&self, idx: usize) -> Option<&CoreOutput> {
        (!self.step_failed[idx]).then(|| self.equipment[idx].core_output())
    }

    /// The core output equipment `idx` reports for the latest step, as every
    /// other power reader sees it: after a failed step its flows read zero
    /// and it has no performance figures, while its state is the committed
    /// one.
    #[must_use]
    pub fn reported_core_output(&self, idx: usize) -> CoreOutput {
        let co = self.equipment[idx].core_output();
        if self.step_failed[idx] {
            CoreOutput {
                flows: co.flows.none_delivered(),
                state: co.state.clone(),
                performance: hares_types::CorePerformance::default(),
            }
        } else {
            co.clone()
        }
    }

    /// Books a successful equipment step: it ends the equipment's failure
    /// streak.
    fn record_equipment_step_success(&mut self, idx: usize) {
        self.consecutive_step_failures[idx] = 0;
    }

    /// Books a failed equipment step: rolls back its port contributions
    /// (surfaced as a warning and in `RunHealth::port_rollbacks`), counts
    /// the state energy the rollback cannot recover (surfaced in
    /// `RunHealth::discarded_state_energy_wh`, the run's first event also
    /// warned naming the equipment and the energy), flags it failed for
    /// this step, and extends its failure streak.
    ///
    /// `pre_state_energy_j` is the equipment's `stored_energy_j` reading
    /// taken before the step ran; the rollback restores the port
    /// contributions but keeps the committed internal state (the
    /// documented design), so the state's energy delta across the failed
    /// step is energy the step's accounts no longer explain.
    ///
    /// # Errors
    ///
    /// `HaresError::Simulation` naming the equipment once its streak exceeds
    /// `SimulationConfig::max_consecutive_step_failures`: a failure the
    /// rollback cannot clear would otherwise leave it dead for the rest of
    /// the run.
    fn record_equipment_step_failure(
        &mut self,
        idx: usize,
        err: HaresError,
        pre_state_energy_j: Option<f64>,
    ) -> Result<()> {
        self.rollback_failed_equipment_ports(idx, &err);
        self.count_discarded_state_energy(idx, pre_state_energy_j);
        self.step_failed[idx] = true;
        // The policy is evaluated where the rollback counter changed, so a
        // limit set on it ends the run naming the equipment, ahead of the
        // failure budget's own check.
        let source = self.equipment[idx].descriptor().name.clone();
        self.escalate_on_limit(
            HealthEvent::PortRollback,
            self.health.port_rollbacks,
            &source,
        )?;
        let streak = &mut self.consecutive_step_failures[idx];
        *streak = streak.saturating_add(1);
        let budget = self.sim_config.max_consecutive_step_failures;
        if *streak > budget {
            let ended = HaresError::Simulation(format!(
                "equipment '{}' failed {streak} consecutive steps, more than \
                 max_consecutive_step_failures = {budget}; last failure: {err}",
                self.equipment[idx].descriptor().name
            ));
            self.terminal_error = Some(ended.clone());
            return Err(ended);
        }
        Ok(())
    }

    /// Books a failed host equipment step: rolls back its partial port
    /// contributions (when validation captured a pre-step snapshot), counts
    /// the state energy the rollback cannot recover, and latches the run's
    /// end. Unlike [`Self::record_equipment_step_failure`] it bypasses
    /// `max_consecutive_step_failures`: a host equipment's failure is
    /// fail-closed, so the run ends on the first one.
    fn record_host_equipment_failure(
        &mut self,
        idx: usize,
        err: &HaresError,
        pre_state_energy_j: Option<f64>,
    ) {
        if self.step_validation_enabled {
            self.rollback_failed_equipment_ports(idx, err);
            self.count_discarded_state_energy(idx, pre_state_energy_j);
        }
        self.step_failed[idx] = true;
        self.terminal_error = Some(err.clone());
    }

    /// Classifies a post-step validation failure: a host equipment's
    /// contract violation becomes a fail-closed `HostEquipment` error naming
    /// the operation, rolls back the invalid step's partial ports, and latches
    /// the run's end; a built-in's keeps its own typed cause.
    fn classify_step_validation_error(
        &mut self,
        idx: usize,
        err: HaresError,
        pre_state_energy_j: Option<f64>,
    ) -> HaresError {
        if !self.equipment[idx].is_host_equipment() {
            return err;
        }
        let wrapped = HaresError::HostEquipment {
            equipment: self.equipment[idx].descriptor().name.clone(),
            operation: "validate_step".to_string(),
            message: err.to_string(),
        };
        self.record_host_equipment_failure(idx, &wrapped, pre_state_energy_j);
        wrapped
    }

    /// Counts the state energy a failed step's rollback cannot recover:
    /// the equipment's stored-energy delta from the pre-step snapshot to
    /// the rolled-back state, in Wh into `RunHealth`. The run's first
    /// nonzero event also raises a warning naming the equipment and the
    /// energy; later events only bump the counter, the rollback warning
    /// already names the equipment per event.
    fn count_discarded_state_energy(&mut self, idx: usize, pre_state_energy_j: Option<f64>) {
        let Some(pre_j) = pre_state_energy_j else {
            return;
        };
        let kept_j = self.equipment[idx].stored_energy_j().unwrap_or(pre_j);
        let discarded_wh = (kept_j - pre_j) / SECONDS_PER_HOUR;
        if discarded_wh == 0.0 {
            return;
        }
        // The warn-once latch is an explicit flag, never the counter's
        // zero: the signed counter legitimately returns to exactly 0.0
        // across canceling failures, and keying on that zero re-warned a
        // later event (see `warned_discarded_state`).
        if !self.warned_discarded_state {
            let name = self.equipment[idx].descriptor().name.clone();
            self.warnings.push_from(
                name.as_ref(),
                format!(
                    "equipment step failure kept {discarded_wh:.6} Wh of state energy \
                     the rollback cannot account for (equipment '{name}': the committed \
                     state keeps its mutation while the port draw is rolled back)"
                ),
            );
            self.warned_discarded_state = true;
        }
        self.health.discarded_state_energy_wh += discarded_wh;
    }

    /// Roll back port contributions from a failed equipment step.
    ///
    /// Called after `self.rollback_ports.copy_into(&self.ports)` captured
    /// the pre-step snapshot and the equipment's `step()` returned `Err`.
    /// Swaps `self.ports` ↔ `self.rollback_ports` (restoring pre-step state),
    /// computes discarded contribution totals, pushes a warning, increments
    /// the run-total health counter, and emits a `tracing::warn!`.
    fn rollback_failed_equipment_ports(&mut self, idx: usize, err: &HaresError) {
        self.warnings.push_from(
            self.equipment[idx].descriptor().name.as_ref(),
            format!(
                "equipment step failed for '{}' : {err}",
                self.equipment[idx].descriptor().name
            ),
        );
        // self.rollback_ports holds the pre-step snapshot (from copy_into);
        // self.ports holds the polluted post-step state.
        std::mem::swap(&mut self.ports, &mut self.rollback_ports);
        // Now self.ports is restored, self.rollback_ports is polluted.
        let name = &self.equipment[idx].descriptor().name;
        let id = self.equipment[idx].descriptor().id;
        let discarded_thermal_w = discarded_thermal_w(&self.rollback_ports, &self.ports);
        let discarded_electrical_w: f64 = self.rollback_ports.electrical_totals().net_active_w()
            - self.ports.electrical_totals().net_active_w();
        let discarded_electrical_kvar: f64 =
            self.rollback_ports.electrical_totals().reactive_power_var
                - self.ports.electrical_totals().reactive_power_var;
        let discarded_fuel_w: f64 = ALL_FUEL_TYPES
            .iter()
            .map(|&ft| self.rollback_ports.fuel.get(ft))
            .sum::<f64>()
            - ALL_FUEL_TYPES
                .iter()
                .map(|&ft| self.ports.fuel.get(ft))
                .sum::<f64>();
        self.health.port_rollbacks += 1;
        tracing::warn!(
            equipment = %name,
            equipment_id = %id,
            discarded_thermal_w,
            discarded_electrical_w,
            discarded_electrical_kvar,
            discarded_fuel_w,
            "rolled back port contributions from failed equipment step"
        );
    }

    fn run_timestep(&mut self, record_output: bool) -> Result<StepResult> {
        let mut out = StepResult::default();
        self.run_timestep_into(record_output, &mut out)?;
        Ok(out)
    }

    /// The by-value [`Self::run_timestep`]'s body, writing the step
    /// result in place into `out`: the zone-temperature vector is copied
    /// through `clone_from`, so a caller reusing one result across steps
    /// pays the allocation once, at the first step, and the loop's
    /// steady state allocates nothing here. Every field is overwritten
    /// on the success path, so a reused buffer carries nothing from the
    /// step before.
    fn run_timestep_into(&mut self, record_output: bool, out: &mut StepResult) -> Result<()> {
        // Every warning the step's dispatch and equipment drains raise
        // carries the step it was raised in: the step's own index.
        self.warnings.set_step(Some(self.clock.current_step()));
        let result = self.run_timestep_inner(record_output, out);
        self.warnings.set_step(None);
        if result.is_ok() {
            crate::step_counts::bump();
        }
        result
    }

    fn run_timestep_inner(&mut self, record_output: bool, out: &mut StepResult) -> Result<()> {
        if let Some(ended) = &self.terminal_error {
            return Err(HaresError::Simulation(format!(
                "the run ended at an earlier step and cannot continue: {ended}"
            )));
        }
        if self.failed {
            return Err(HaresError::Simulation(
                "dwelling permanently failed after prior panic, cannot step".to_string(),
            ));
        }
        if self.clock.current_step() >= self.clock.total_steps() {
            return Err(HaresError::Simulation(
                "simulation already reached configured end".to_string(),
            ));
        }
        // The run's start (the production run's first step, warm-up
        // excluded): a callback-destination report with no callback
        // attached has nowhere to deliver its batches, and a run refuses
        // rather than record rows nothing reads. Attachments cannot arrive
        // later (attaching after rows are recorded is refused), so the
        // check at the first step is the last word; the refusal is latched
        // the way a callback error at a flush is.
        if self.clock.current_step() == 0 && !self.is_warming_up {
            for (report, recorder) in self.reports.iter().zip(&self.recorders) {
                if matches!(report.destination, hares_input::Destination::Callback)
                    && !recorder.has_attachment()
                {
                    let err = HaresError::Callback {
                        report: report.name.clone(),
                        message: "the report's destination is the callback, and no \
                                  callback is attached: attach one before the run \
                                  starts"
                            .to_string(),
                    };
                    self.terminal_error = Some(err.clone());
                    return Err(err);
                }
            }
        }

        // One phase clock per step: started with the pipeline, closed at
        // each phase boundary inside the legs, finished at return. The
        // phases partition the step exactly.
        StepPipeline::default().run(self, record_output, out)
    }

    /// Fingerprints the frozen output state for the rejected-roster-change
    /// assertions: the recorder schema's column names, the row plan's slots
    /// and projections, and the bindings' shapes.
    #[cfg(test)]
    fn frozen_output_fingerprint(&self) -> String {
        let schema: Vec<String> = self
            .recorders
            .first()
            .map(|r| {
                r.schema()
                    .fields()
                    .iter()
                    .map(|f| f.name().clone())
                    .collect()
            })
            .unwrap_or_default();
        let projections: Vec<Vec<usize>> = (0..self.roster.row_plan.projection_count())
            .map(|i| self.roster.row_plan.projection(i).to_vec())
            .collect();
        format!(
            "{schema:?}|{}|{projections:?}|{:?}|{:?}|{}",
            self.roster.row_plan.slots(),
            self.roster
                .recording
                .bindings
                .end_use_aggregates
                .iter()
                .map(|slot| slot.map(|s| s.to_string()))
                .collect::<Vec<_>>(),
            self.roster
                .recording
                .bindings
                .actors
                .iter()
                .map(|actor| actor.len())
                .collect::<Vec<_>>(),
            self.roster.recording.bindings.equipment.len(),
        )
    }

    /// Records one step: the frozen row plan's row is begun and written
    /// through the recording layer (the producer bindings, the zone
    /// columns, the envelope gain columns and the diagnostics block), the
    /// run metrics' accumulator is fed from the producer slots, and every
    /// report's recorder gets its projection of the row. Every write is
    /// by precomputed index; the steady-state step allocates nothing.
    fn record_step(&mut self, step: &StepResult) -> Result<()> {
        // Begin the row the frozen plan built: zeroed, validity cleared,
        // timestamp stamped. Every write below is by precomputed index;
        // the step path never looks a column name up. The plan's stamp is
        // the step instant in UTC epoch seconds (never a local-epoch
        // stamp); the row's Time column carries the wall clock instead.
        self.roster
            .row_plan
            .begin_row(self.latest_env.current_time.timestamp());
        let mut writer = self.roster.row_plan.writer();
        // The component gains are read here (the same solver read the
        // state-snapshot phase took): the record path mutates nothing the
        // gains derive from, so the producers' values are this step's.
        let inputs = StepRecordInputs {
            step,
            env: &self.latest_env,
            ports: &self.ports,
            step_number: self.clock.current_step(),
            setpoint_deadband_c: self
                .sim_config
                .setpoint_deadband_c
                .unwrap_or(DEFAULT_SETPOINT_DEADBAND_C),
            net_reactive_var: self.electrical_solver.net_reactive_var(),
            zone_temps: &self.roster.zone_temp_scratch,
            step_failed: &self.step_failed,
            equipment: &self.equipment,
            actors: &self.actors,
            gains: self.thermal_solver.component_gains(),
            electrical: &self.electrical_solver,
            island_components: &self.island_component_imbalance,
        };
        self.roster.recording.record_step(
            &mut writer,
            &inputs,
            self.metrics_calculator.as_mut(),
            &mut self.recorders,
        )
    }

    /// Runs per-timestep invariant checks.
    ///
    /// Compiled and executed in every build profile, warm-up included.
    /// Returns `Err(HaresError::InvariantViolation { .. })` on the first violation;
    /// the engine then quarantines this dwelling rather than propagating a panic.
    fn check_step_invariants(&mut self, dt: StdDuration) -> Result<()> {
        let checker = &mut self.invariant_checker;
        debug_assert_eq!(
            self.equipment.len(),
            self.roster.invariant_reads.len(),
            "the invariant-read caches must stay index-aligned with the equipment vector"
        );

        let dt_s = dt.as_secs_f64();
        if !dt_s.is_finite() || dt_s <= 0.0 {
            return Err(HaresError::InvariantViolation {
                check_name: "timestep_dt".to_string(),
                value: dt_s,
                tolerance: 0.0,
            });
        }

        // Zone temperature bounds (read from already-updated zones).
        // Split by conditioning status: conditioned zones get tighter bounds
        // (80 °C) while unconditioned zones (attics under solar load) get
        // wider bounds (120 °C).
        {
            debug_assert_eq!(
                self.latest_env.zones.len(),
                self.zone_is_conditioned.len(),
                "zone_is_conditioned length must match latest_env.zones length"
            );
            self.invariant_conditioned_temps.clear();
            self.invariant_unconditioned_temps.clear();
            for (zone, &is_cond) in self
                .latest_env
                .zones
                .iter()
                .zip(self.zone_is_conditioned.iter())
            {
                if is_cond {
                    self.invariant_conditioned_temps.push(zone.temperature_c);
                } else {
                    self.invariant_unconditioned_temps.push(zone.temperature_c);
                }
            }

            // Tank node temperatures from all water heater equipment. The
            // per-equipment slot caches are roster-owned and aligned to the
            // equipment vector, so each read resolves its dense slot with no
            // key hashing and a mid-run roster change rebuilds the alignment.
            self.invariant_tank_temps.clear();
            for (eq, caches) in self
                .equipment
                .iter()
                .zip(self.roster.invariant_reads.iter_mut())
            {
                if eq.descriptor().end_use != EndUse::WATER_HEATING {
                    continue;
                }
                let telem = eq.telemetry();
                for (key, cache) in self
                    .tank_node_keys
                    .iter()
                    .zip(caches.tank_node_temps.iter_mut())
                {
                    match cache.get(telem, key) {
                        // allowed: tank node keys are pre-computed at init.
                        Some(t) => self.invariant_tank_temps.push(t),
                        None => break,
                    }
                }
            }
            checker.check_temperatures(
                &self.invariant_conditioned_temps,
                &self.invariant_unconditioned_temps,
                &self.invariant_tank_temps,
            )?;
        }

        // SOC bounds for storage equipment. The EV reads below go through the
        // same roster-owned slot caches as the tank-node reads above.
        for (eq, caches) in self
            .equipment
            .iter()
            .zip(self.roster.invariant_reads.iter_mut())
        {
            let end_use = &eq.descriptor().end_use;
            if *end_use != EndUse::BATTERY && *end_use != EndUse::EV {
                continue;
            }
            // Loud on absence: every real Battery and EV publishes SOC in
            // its core output at every step (the publish sites null the
            // channel only when the internal SOC is non-finite or outside
            // [0, 1] — itself a defect), so an absent SOC is a wiring or
            // state defect, not a value condition — a silent skip would
            // blind the bounds check to exactly the observation failure
            // it exists to catch (the same monitor rule the
            // ev_capacity_degraded gate below enforces for its keys).
            // (`check_soc` itself was deleted: `Soc::try_from` already
            // bounds the value the channel publishes.)
            if eq.core_output().state.soc.is_none() {
                return Err(HaresError::Dwelling(format!(
                    "soc_bounds: equipment '{}' published no core-output SOC \
                     (every real Battery and EV publishes SOC at every step; \
                     absence is a wiring or state defect)",
                    eq.descriptor().name
                )));
            }
            // EV usable capacity must track its degraded SOH: the runtime SOC
            // divisor (`capacity_kwh`) must equal rated · (1 − capacity_fade).
            // These are static EV telemetry keys populated at init and every
            // step; reading them here keeps the check DAG-clean (hares-core
            // never reaches into hares-equipment internals). `capacity_fade_pct`
            // is a percentage.
            if *end_use == EndUse::EV {
                let telem = eq.telemetry();
                let ev_capacity = &mut caches.ev_capacity;
                // allowed: capacity_kwh is a static EV telemetry key set at init.
                let current = ev_capacity.capacity_kwh.get(telem, tk::CAPACITY_KWH);
                // allowed: capacity_kwh_rated is a static EV telemetry key set at init.
                let rated = ev_capacity
                    .capacity_kwh_rated
                    .get(telem, tk::CAPACITY_KWH_RATED);
                // allowed: capacity_fade_pct is a static EV telemetry key set at init.
                let fade_pct = ev_capacity
                    .capacity_fade_pct
                    .get(telem, tk::CAPACITY_FADE_PCT);
                // allowed: battery_temp_c is a static EV telemetry key set at init.
                let pack_temp_c = ev_capacity.battery_temp_c.get(telem, tk::BATTERY_TEMP_C);
                let (current, rated, fade_pct, temp_c) =
                    match (current, rated, fade_pct, pack_temp_c) {
                        (Some(c), Some(r), Some(f), Some(t)) => (c, r, f, t),
                        _ => {
                            // Loud on absence: these are static keys published at
                            // init and every step, so a missing key is a wiring
                            // defect, not a value condition — a silent skip would
                            // blind this check to exactly the misbinding it
                            // exists to catch (a monitor must detect the absence
                            // of expected input, not merely anomalous values).
                            let missing = [
                                (tk::CAPACITY_KWH, current),
                                (tk::CAPACITY_KWH_RATED, rated),
                                (tk::CAPACITY_FADE_PCT, fade_pct),
                                (tk::BATTERY_TEMP_C, pack_temp_c),
                            ]
                            .into_iter()
                            .find(|(_, v)| v.is_none());
                            return Err(HaresError::Dwelling(format!(
                                "ev_capacity_degraded: EV equipment '{}' is missing \
                                 static telemetry key '{}' (published at init and \
                                 every step; absence is a wiring defect)",
                                eq.descriptor().name,
                                missing.map(|(key, _)| key).unwrap_or("<unknown>")
                            )));
                        }
                    };
                checker.check_ev_capacity_degraded(current, rated, fade_pct / 100.0, temp_c)?;
            }
        }

        // Electrical balance: solver net must match ZIP-adjusted port accumulation.
        // The solver applies ZIP load scaling (`net_active_w() = P_load·scale + P_gen`).
        // Adjust the port-side load accumulation by the same scale factor for a
        // like-for-like comparison; without this, a non-default ZIP model at non-nominal
        // voltage produces a false-positive residual of P_load·(scale − 1).
        // (Non-finiteness of net_w/net_var is already enforced unconditionally
        // by the electrical_net_finite block earlier in run_timestep, so no
        // redundant NaN screen here.)
        let net_w = self.electrical_solver.net_active_w();
        let grid = &self.latest_env.grid;
        let main_scale = self.electrical_solver.effective_load_scale(grid);
        let mut port_net = self.ports.electrical.load_power_w * main_scale
            + self.ports.electrical.generation_power_w;
        for sub in &self.ports.electrical_sub_buses {
            port_net += sub.electrical.load_power_w
                * self.electrical_solver.bus_load_scale(grid, sub.bus_id)
                + sub.electrical.generation_power_w;
        }
        checker.check_electrical(net_w, &[-port_net])?;

        // Reactive balance: solver net reactive must match port accumulation.
        // The solver passes slot Q through directly (no voltage scaling), so
        // the comparison is a simple difference against the port-side signed
        // reactive sum.
        let net_var = self.electrical_solver.net_reactive_var();
        checker.check_reactive(net_var, self.ports.electrical_totals().reactive_power_var)?;

        // Fuel accumulator must not contain electric contributions: electric
        // power routes through ElectricalAccumulator, never through the fuel
        // accumulator.
        checker.check_fuel_electric_absent(self.ports.fuel.get(hares_types::FuelType::Electric))?;

        // Verify that every non-zero fuel accumulator slot has observer coverage
        // — catches desynchronisation between ALL_FUEL_TYPES and fuel_index that
        // would silently drop fuel contributions from diagnostic output.
        checker.check_fuel_coverage(&self.ports.fuel)?;

        // Thermal balance: full-system energy conservation check.
        //
        // The thermal solver computes three independently-verified energy
        // balance terms during integrate_inner using the same affine step
        // operator as the production path:
        //   q_gains = [Σ C_i·(G·u)[i]/dt, Σ C_i·h_i/dt] — external + coupling [W]
        //   delta_E = Σ C_i·(T_next_i − T_prev_i)/dt — stored rate [W]
        //   q_loss  = −Σ C_i·((F−I)·x_prev)[i]/dt — envelope conduction [W]
        //
        // By construction these satisfy Σ q_gains − delta_E − q_loss ≡ 0
        // (to machine precision) for any correctly-functioning solver, with
        // or without interior convection coupling.
        //
        // Note: the terms arrive even when the RC model has no capacitance
        // nodes (the per-step capture pushes over the empty capacitance map),
        // so on a capacitance-less model the gate below passes and the check
        // runs on all-zero terms: a vacuous pass that cannot catch anything.
        // Production cannot reach that state: the envelope's assembly fails
        // construction when a zone air node would leave it without
        // capacitance, and the derived zone capacitances are floored at
        // MIN_CAPACITANCE_J_K. A model assembled from real inputs always
        // checks; a capacitance-less model cannot silently pass a real
        // balance.
        let (q_gains, delta_e_storage, q_loss) = self.thermal_solver.thermal_balance_terms();
        if !q_gains.is_empty() {
            #[cfg(any(test, debug_assertions))]
            {
                if self.test_thermal_invariant_failure {
                    // Test seam: verify thermal invariant wiring by injecting
                    // deliberately broken terms so that the check always fails.
                    // A -1e9 W gain with zero storage and zero loss ensures the
                    // residual exceeds check_thermal's tolerance and produces
                    // InvariantViolation { check_name: "thermal_balance" }.
                    checker.check_thermal(&[-1e9], 0.0, 0.0)?;
                } else {
                    checker.check_thermal(q_gains, delta_e_storage, q_loss)?;
                }
            }
            #[cfg(not(any(test, debug_assertions)))]
            {
                checker.check_thermal(q_gains, delta_e_storage, q_loss)?;
            }

            // The run's energy-closure report: the same three terms the
            // invariant just checked, integrated into the run's totals so
            // the residual the per-step tolerance admits per step becomes a
            // visible run total instead of silent bias. Production steps
            // only: warm-up is the convergence replay, not the run's
            // account. The test seam's uncounted loss never reaches the
            // invariant (the run stays clean), so the report alone must
            // surface it.
            if !self.is_warming_up {
                #[cfg(any(test, debug_assertions))]
                let closure_q_loss = q_loss + self.test_closure_uncounted_loss_w;
                #[cfg(not(any(test, debug_assertions)))]
                let closure_q_loss = q_loss;
                self.health.energy_closure.record_step(
                    q_gains,
                    delta_e_storage,
                    closure_q_loss,
                    &self.ports.thermal,
                    self.thermal_solver.zone_air_stored_w(),
                    dt_s,
                );
            }
        }

        // HVAC delivered-energy non-negativity: per-step and cumulative checks.
        // These fire before the historical clamping `max(0.0)` / `abs()` masked
        // sign errors in equipment port contributions or thermal solver gains.
        // Warm-up included: no warm-up tolerance is granted.
        {
            let indoor_zone = self.thermal_solver.config().indoor_zone_id;
            let gains = self.thermal_solver.component_gains();
            let step = self.clock.current_step();
            let dt_h = dt_s / SECONDS_PER_HOUR;
            let (heating_w, cooling_w) = {
                #[cfg(any(test, debug_assertions))]
                {
                    if self.test_hvac_negative_energy_failure {
                        // Test seam: inject deliberately negative delivered-energy
                        // values so the invariant checks always produce
                        // NegativeDeliveredEnergy.
                        self.test_hvac_negative_energy_failure = false;
                        (-1000.0, -500.0)
                    } else {
                        (gains.hvac_heating_w, gains.hvac_cooling_w)
                    }
                }
                #[cfg(not(any(test, debug_assertions)))]
                {
                    (gains.hvac_heating_w, gains.hvac_cooling_w)
                }
            };
            checker.check_heating_accumulator(step, indoor_zone, heating_w, cooling_w, dt_h)?;
            checker.check_hvac_power_non_negative(step, indoor_zone, heating_w, cooling_w)?;
        }

        // Moisture balance: mass conservation across the humidity solver.
        // Warm-up included: no warm-up tolerance is granted.
        if let Some(update) = self.latest_env.domains.humidity.get()
            && let Some(payload) = &update.custom_payload
        {
            for &value in payload {
                if !value.is_finite() {
                    return Err(HaresError::InvariantViolation {
                        check_name: "humidity_payload_finite".to_string(),
                        value,
                        tolerance: 0.0,
                    });
                }
            }
        }
        let p_pa = self.latest_env.weather.pressure_pa();
        let moisture_mult = self.humidity_solver.config.moisture_buffering_multiplier;
        self.invariant_infiltration_latent.clear();
        self.invariant_infiltration_m_dot.clear();
        self.invariant_infiltration_w_outdoor.clear();
        #[cfg(all(feature = "observe", debug_assertions))]
        self.invariant_moisture_capture.clear();
        if let Some(thermal_update) = self.latest_env.domains.thermal.get()
            && let Some(payload) = &thermal_update.custom_payload
        {
            // Thermal custom_payload format: [zone_id, q_latent_w, m_dot_inf_kg_s, w_outdoor,
            // energy_balance_residual_w] per zone. The 5-float format carries moisture
            // coupling data and the per-step energy balance residual for observability.
            for quint in payload.as_chunks::<5>().0 {
                let zone_raw = quint[0];
                let latent = quint[1];
                let m_dot_inf = quint[2];
                let w_outdoor = quint[3];
                // quint[4] (energy_balance_residual_w) is available from the
                // solver's custom_payload for observability; the thermal balance
                // invariant check above uses thermal_balance_terms() instead.
                let _ = quint[4];
                if zone_raw.is_finite() && zone_raw >= 0.0 {
                    let zone_id = ZoneId(zone_raw as u16);
                    self.invariant_infiltration_latent.push((zone_id, latent));
                    if m_dot_inf > 0.0 {
                        self.invariant_infiltration_m_dot.insert(zone_id, m_dot_inf);
                        self.invariant_infiltration_w_outdoor
                            .insert(zone_id, w_outdoor);
                    }
                }
            }
        }
        for zone in &self.latest_env.zones {
            let w_new = self.humidity_solver.humidity_ratio(zone.id);
            let w_old = self
                .prev_humidity_ratios
                .iter()
                .find(|(z, _)| *z == zone.id)
                .map(|(_, w)| *w)
                .unwrap_or(w_new);
            let d_w = w_new - w_old;
            if d_w.abs() < f64::EPSILON {
                continue;
            }
            let rho_air = hares_physics::air_properties::moist_air_density_kg_m3(
                p_pa,
                zone.temperature_c,
                w_old,
            );
            // Actual moisture mass change in the zone air (no extra M multiplication).
            // The solver's dW already incorporates the buffering multiplier, so we
            // do NOT multiply by it again — the old code's delta_m = dW * rho * V * M
            // was the algebraic twin of Q_latent * dt / h_fg and made the check self-referential.
            let actual_delta_kg = d_w * rho_air * zone.volume_m3;
            // Condensation mass: moisture removed from (or added to) the zone air by
            // humidity-ratio clamp enforcement. This mass was silently discarded before
            // T-0180; now it is tracked and included in the moisture inventory so the
            // invariant check accounts for it as a sink rather than skipping clamped zones.
            let condensation_kg = self.humidity_solver.condensation_mass_kg(zone.id);
            let solver_total_kg = actual_delta_kg + condensation_kg;
            // Approximate zone air moisture mass for tolerance scaling.
            let gross_moisture_kg = w_new * rho_air * zone.volume_m3;

            // Independently tracked moisture sources and sinks from equipment ports.
            // The thermal port's latent_gain_w is the primary moisture accounting
            // channel: all equipment that moves moisture (dehumidifiers, ACs with
            // latent cooling, ideal HVAC) writes its moisture effect as a signed
            // latent gain in the thermal port. The humidity port is a supplementary
            // channel used by the solver to bypass the h_fg round-trip, not an
            // additional independent source/sink. Subtracting both would cancel
            // equipment contributions from the independent physical mass.
            let independent_latent_w: f64 = self
                .ports
                .thermal
                .iter()
                .filter(|e| e.zone == zone.id)
                .map(|e| e.latent_gain_w)
                .sum();
            let h_fg = hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;

            let latent_from_infiltration: f64 = self
                .invariant_infiltration_latent
                .iter()
                .filter(|(z, _)| *z == zone.id)
                .map(|(_, l)| *l)
                .sum();
            let m_dot_inf = self
                .invariant_infiltration_m_dot
                .get(&zone.id)
                .copied()
                .unwrap_or(0.0);

            // Compute independent physical net moisture mass (without buffering multiplier).
            // All equipment moisture effects are tracked through the thermal port's
            // latent_gain_w, converted to mass via h_fg.
            //
            // For semi-implicit infiltration, the solver's unclamped humidity change is:
            //   w_raw - w_old = dt * L / (h_fg * rho * V * M * (1 + alpha))
            // where L = total latent power and alpha = m_dot * dt / (rho * V * M).
            //
            // The independent physical mass (air + materials, no buffering) is:
            //   independent_physical_kg = (w_raw - w_old) * rho * V * M = dt * L / (h_fg * (1 + alpha))
            //
            // The expected air moisture change (after buffering) is:
            //   expected_balance_kg = dt * L / (h_fg * M * (1 + alpha))
            //
            // For the explicit case (alpha = 0), this simplifies to:
            //   independent_physical_kg = dt * L / h_fg
            //   expected_balance_kg = dt * L / (h_fg * M)
            let total_latent = independent_latent_w + latent_from_infiltration;
            let independent_physical_kg = if m_dot_inf > 0.0 {
                // Semi-implicit infiltration: the (1+alpha) denominator from the solver's
                // implicit coupling. Without it, the explicit approximation diverges from
                // the solver output — especially when condensation reduces w_new below w_sat
                // and the explicit m_dot*(w_outdoor - w_new)*dt expression differs from
                // the solver's implicit w_{n+1} usage.
                let alpha = m_dot_inf * dt_s / (rho_air * zone.volume_m3 * moisture_mult);
                total_latent * dt_s / (h_fg * (1.0 + alpha))
            } else {
                // Explicit (no significant infiltration coupling).
                total_latent * dt_s / h_fg
            };

            // Expected balanced moisture mass: the independent physical mass with
            // the expected buffering multiplier applied. This matches the solver's
            // formula: actual_dW = total_moisture_effect / (rho * V * M).
            // For the semi-implicit case the relationship still holds because all
            // moisture effect terms go through the same effective mass denominator.
            let expected_balance_kg = independent_physical_kg / moisture_mult;

            checker.check_moisture(
                independent_physical_kg,
                expected_balance_kg,
                solver_total_kg,
                gross_moisture_kg,
                dt_s,
            )?;

            #[cfg(all(feature = "observe", debug_assertions))]
            {
                let w_outdoor = self
                    .invariant_infiltration_w_outdoor
                    .get(&zone.id)
                    .copied()
                    .unwrap_or(0.0);
                let (sources_kg, sinks_kg) = if m_dot_inf > 0.0 {
                    // Semi-implicit infiltration: sources include outdoor moisture
                    // brought in by infiltration; sinks remove indoor moisture carried
                    // out by exfiltration plus condensation mass.
                    let src = independent_physical_kg + m_dot_inf * w_outdoor * dt_s;
                    let snk = m_dot_inf * w_new * dt_s + condensation_kg;
                    (src, snk)
                } else {
                    // Explicit path: sources are the raw mass from equipment and
                    // thermal-domain latent; sinks are condensation only.
                    let src = independent_physical_kg;
                    let snk = condensation_kg;
                    (src, snk)
                };
                let sorption_kg = sources_kg - sinks_kg - solver_total_kg;
                self.invariant_moisture_capture.push(MoistureZoneInvariant {
                    zone_id: zone.id,
                    expected_sources_kg: sources_kg,
                    expected_sinks_kg: sinks_kg,
                    solver_delta_kg: actual_delta_kg,
                    sorption_residual_kg: sorption_kg,
                    condensation_kg,
                });
            }
        }
        Ok(())
    }
}

/// The zone heat a rollback discards: every path of every zone's gain in
/// the rolled-back ports beyond the restored ones.
fn discarded_thermal_w(rolled_back: &PortSlots, restored: &PortSlots) -> f64 {
    let total = |ports: &PortSlots| {
        ports
            .thermal
            .iter()
            .map(ThermalAccumulator::total_gain_w)
            .sum::<f64>()
    };
    total(rolled_back) - total(restored)
}

/// Guards against EV driver RNG stream collisions during actor construction.
///
/// Records each `(seed, stream)` pair used for an EV driver actor and panics
/// if the same pair has already been assigned to another actor.  This catches
/// programming errors that would cause two EV drivers to share identical
/// stochastic behaviour — silently correlated streams are a latent data-quality
/// hazard that is nearly impossible to detect from simulation output alone.
/// The `seen` map opens on the live roster's own reported pairs, so a newly
/// built driver cannot take a pair a caller-supplied driver (a registry-built
/// EV driver) already holds; the caller half of the guard, the same rejection
/// for a supplied actor against the dwelling's assignments, runs in
/// `Dwelling::ensure_actor_rng_pairs_free` at every add.
#[cfg(any(debug_assertions, test))]
fn check_ev_rng_stream_no_collision(
    seen: &mut HashMap<([u8; 32], u64), String>,
    seed: [u8; 32],
    stream: u64,
    name: &str,
) {
    let key = (seed, stream);
    if let Some(existing) = seen.get(&key) {
        let seed_hex: String = key
            .0
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join("");
        panic!(
            "EV driver RNG stream collision: actor '{name}' shares \
             seed-stream pair (seed=0x{seed_hex}..., stream={stream}) \
             with actor '{existing}'"
        );
    }
    seen.insert(key, name.to_string());
}

/// The tariff inputs of built-in actor construction.
pub(crate) struct ActorPricing {
    /// Whether the dwelling has a tariff; tariff-dependent strategies fall
    /// back to tariff-free ones without one.
    pub(crate) has_tariff: bool,
    /// Price per step over the horizon, when the tariff provides one.
    pub(crate) price_schedule: Option<Arc<[f64]>>,
    pub(crate) steps_per_day: usize,
}

/// Where built-in actors get their starting state.
pub(crate) struct ActorSeedState<'a> {
    /// The dwelling RNG every EV driver stream derives from.
    pub(crate) rng: &'a ChaCha8Rng,
    /// Offset of the next unused stream in the range reserved for built-in
    /// EV drivers (see [`crate::rng::ev_driver_stream`]).
    pub(crate) next_stream: u64,
    /// Live built-in actors being rebuilt with new prices. An actor built
    /// under one of their names takes over that actor's decision state
    /// and telemetry (an EV driver its RNG stream and position too, using
    /// no new stream), so a rebuild never replays draws or restarts a
    /// timer; see the actors' `take_over`.
    pub(crate) rebuilt: &'a [&'a dyn Actor],
}

/// Build actor instances from equipment seeds.
///
/// Pure function for testability -- takes equipment, existing actors and
/// the tariff inputs, and returns new built-in actors. A seed whose actor
/// name an existing actor holds builds nothing. An actor rebuilt under the
/// name of one of `seed_state.rebuilt` takes over its state, except a
/// battery management actor's price-derived cache, which it recomputes
/// from its own prices. Each EV driver that takes over nothing gets the
/// next unused driver stream.
/// `pub(crate)` so integration tests outside this module can exercise the
/// real seed → actor construction path (e.g. the EV driver's actor/equipment
/// contract tests) rather than re-deriving the arm's wiring by hand.
///
/// # Errors
///
/// The driver stream range is used up, or a rebuilt driver's state cannot
/// be carried over.
pub(crate) fn build_actors_from_seeds(
    equipment: &[Box<dyn Equipment>],
    existing_actors: &[&dyn Actor],
    pricing: ActorPricing,
    equipment_id_by_name: &HashMap<String, EquipmentId>,
    seed_state: &mut ActorSeedState<'_>,
) -> Result<Vec<Box<dyn Actor>>> {
    let ActorPricing {
        has_tariff,
        price_schedule,
        steps_per_day,
    } = pricing;
    let seeds: Vec<(String, ActorSeed)> = equipment
        .iter()
        .filter_map(|eq| {
            eq.actor_seed()
                .map(|seed| (eq.descriptor().name.clone(), seed))
        })
        .collect();

    let existing_names: HashSet<&str> = existing_actors.iter().map(|a| a.name()).collect();

    let mut built_in_actors: Vec<Box<dyn Actor>> = Vec::new();

    #[cfg(any(debug_assertions, test))]
    let mut seen_rng_pairs: HashMap<([u8; 32], u64), String> = existing_actors
        .iter()
        .filter_map(|actor| {
            actor
                .rng_stream_state()
                .map(|state| ((state.seed, state.stream), actor.name().to_string()))
        })
        .collect();

    for (name, seed) in seeds {
        match seed {
            ActorSeed::Battery {
                mut bms_mode,
                grid_export_rule,
                max_charge_w,
                max_discharge_w,
                min_dwell_steps,
            } => {
                let actor_name = format!("BatteryManagementActor:{name}");
                if existing_names.contains(actor_name.as_str()) {
                    continue;
                }

                if !has_tariff && matches!(bms_mode, BmsMode::TimeOfUseOptimization { .. }) {
                    tracing::warn!(
                        equipment = %name,
                        "TimeOfUseOptimization requires tariff; falling back to SelfConsumption"
                    );
                    if let BmsMode::TimeOfUseOptimization {
                        reserve_soc,
                        solar_only_charging,
                        ..
                    } = &bms_mode
                    {
                        bms_mode = BmsMode::SelfConsumption {
                            min_soc: *reserve_soc,
                            max_soc: 1.0,
                            solar_only_charging: *solar_only_charging,
                            surplus_deadband_w: 0.0,
                        };
                    }
                }

                let actor = BatteryManagementActor::new(
                    &name,
                    BmsParams {
                        bms_mode,
                        grid_export_rule,
                        max_charge_w,
                        max_discharge_w,
                        price_schedule: price_schedule.clone(),
                        steps_per_day,
                        min_dwell_steps,
                    },
                );
                let mut actor = actor;
                if let Some(predecessor) =
                    seed_state.rebuilt.iter().find(|a| a.name() == actor_name)
                {
                    actor.take_over(*predecessor)?;
                }
                actor.resolve_equipment_id(equipment_id_by_name);
                built_in_actors.push(Box::new(actor));
            }
            ActorSeed::Ev {
                mut strategy,
                plug_in_policy,
                capacity_j,
                max_charge_w,
                fuel_economy_j_per_m,
                pack_preconditioning,
            } => {
                let actor_name = format!("EvDriver:{name}");
                if existing_names.contains(actor_name.as_str()) {
                    continue;
                }

                if !has_tariff
                    && matches!(
                        strategy,
                        ChargingStrategy::TouAware { .. } | ChargingStrategy::V2G { .. }
                    )
                {
                    tracing::warn!(
                        equipment = %name,
                        strategy = ?strategy,
                        "tariff-dependent ChargingStrategy requires tariff; falling back to Immediate"
                    );
                    if let ChargingStrategy::TouAware { target_soc, .. } = &strategy {
                        strategy = ChargingStrategy::Immediate {
                            target_soc: *target_soc,
                        };
                    } else {
                        // V2G without tariff: charge to full is the safe default.
                        // V2G's min_soc is a discharge floor, not a charge target;
                        // without price signals the actor cannot decide when to
                        // export, so charging to 100% avoids stranding the driver.
                        strategy = ChargingStrategy::Immediate { target_soc: 1.0 };
                    }
                }

                let predecessor = seed_state.rebuilt.iter().find(|a| a.name() == actor_name);
                let ev_seed = match predecessor {
                    // Replaced below by the predecessor's own RNG state.
                    Some(_) => seed_state.rng.clone(),
                    None => {
                        let stream = ev_driver_stream(seed_state.next_stream)?;
                        let sub = derive_sub_rng(seed_state.rng, stream);
                        #[cfg(any(debug_assertions, test))]
                        check_ev_rng_stream_no_collision(
                            &mut seen_rng_pairs,
                            sub.get_seed(),
                            sub.get_stream(),
                            &actor_name,
                        );
                        seed_state.next_stream += 1;
                        sub
                    }
                };
                let mut actor = EvDriverActor::new(
                    &format!("EvDriver:{name}"),
                    &name,
                    EvDriverParams {
                        strategy,
                        plug_in_policy,
                        daily_drive_distance_m: ScheduleSource::Constant(
                            crate::actors::ev_driver::defaults::DAILY_DRIVE_DISTANCE_M,
                        ),
                        departure_time: ScheduleSource::Constant(480.0),
                        trip_duration: ScheduleSource::Constant(600.0),
                        arrival_time: None,
                        event_day_ratio: 0.8,
                        fuel_economy_j_per_m,
                        capacity_j,
                        max_charge_w,
                        average_speed_m_per_s:
                            crate::actors::ev_driver::defaults::AVERAGE_SPEED_M_PER_S,
                        range_anxiety_distance_m:
                            crate::actors::ev_driver::defaults::RANGE_ANXIETY_DISTANCE_M,
                        away_charge_fraction: 0.0,
                        away_charge_power_w:
                            crate::actors::ev_driver::defaults::AWAY_CHARGE_POWER_W,
                    },
                    ev_seed,
                )
                .with_pack_preconditioning(pack_preconditioning);

                if let Some(ref prices) = price_schedule {
                    actor = actor.with_price_schedule(Arc::clone(prices), steps_per_day);
                }
                if let Some(predecessor) = predecessor {
                    actor.take_over(*predecessor)?;
                }
                actor.resolve_equipment_id(equipment_id_by_name);

                built_in_actors.push(Box::new(actor));
            }
        }
    }

    Ok(built_in_actors)
}

#[cfg(test)]
mod tests {
    use super::dispatcher::{ControlDispatcher, EndUseReach};
    use super::testing::TestEquipment;
    use super::warmup::warmup_test_hooks;
    use crate::health::WarmupOutcome;

    /// Compile-time witness: the control dispatcher's owner is the
    /// `dispatcher` sibling module. The referenced paths resolve only
    /// while that module owns the type and its addressing vocabulary;
    /// without the owner this test target does not compile.
    #[test]
    fn control_dispatcher_owner_is_the_dispatcher_module() {
        let _: fn() -> ControlDispatcher = ControlDispatcher::default;
        let _: fn(&ControlSignal) -> EndUseReach = EndUseReach::of;
    }

    /// Compile-time witness: the warm-up convergence loop's owner is the
    /// `warmup` sibling module. The referenced path resolves only while
    /// that module owns the runner; without the owner this test target
    /// does not compile.
    #[test]
    fn warmup_runner_owner_is_the_warmup_module() {
        let _: fn(&mut Dwelling, &hares_input::WarmupConfig) -> Result<u32> =
            WarmupRunner::run_converged;
    }

    /// Compile-time witness: the step's nine legs' owner is the
    /// `step_pipeline` sibling module. The referenced path resolves only
    /// while that module owns the pipeline; without the owner this test
    /// target does not compile.
    #[test]
    fn step_pipeline_owner_is_the_step_pipeline_module() {
        let _: fn(&mut StepPipeline, &mut Dwelling, bool, &mut StepResult) -> Result<u32> =
            |pipeline, dwelling, record_output, out| {
                pipeline.run(dwelling, record_output, out).map(|_| 0)
            };
    }

    use super::*;
    use crate::checkpoint::{DwellingCheckpoint, FleetDwellingRuntimeState};
    use crate::derive_dwelling_rng;
    #[cfg(feature = "observe")]
    use crate::observer::DispatchCapture;
    use crate::rng::RNG_STREAM_EV_DRIVER_BASE;
    use conversions::{equipment_config_from_spec, json_value_to_config_value};
    use hares_control::PriorityTier;
    use hares_equipment::config::ConfigValue;
    use hares_equipment::{Equipment, EquipmentConfig};
    use hares_tariff::ElectricTariff;
    use hares_types::BusId;
    use hares_types::ports::{PortContribution, PortSlots};
    use hares_types::{
        ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, DRLevel, EndUse,
        EquipmentDescriptor, EquipmentHealthCounts, EquipmentId, ExecutionStage, FluidType,
        FuelType, HealthEvent, LoopId, OperatingMode, PortDeclaration, SCHEDULE_DOMAIN_ID,
        Telemetry, TelemetryField, ZoneId, ZoneState,
    };
    use std::borrow::Cow;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The structural half of the metrics request: a dwelling built
    /// without it holds no metrics input plan and no accumulator, and one
    /// built with it holds the accumulator fed from the row plan's
    /// producer slots.
    #[test]
    fn metrics_accumulator_present_exactly_when_requested() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
        let build = |metrics: bool| {
            let sim_toml = format!(
                r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 86400
time_res = 900
metrics = {metrics}

[[reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"
"#
            );
            Dwelling::from_config(DwellingConfig {
                hpxml: InputSource::Path(home.join("building.xml")),
                schedule: Some(InputSource::Path(home.join("schedule.csv"))),
                weather: WeatherInput::Path(home.join("weather.epw")),
                defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
                settings: DwellingSettings::new(
                    hares_input::SimulationConfig::from_toml(&sim_toml).expect("sim config parses"),
                    None,
                    1,
                    None,
                ),
            })
            .expect("dwelling builds")
        };

        let without = build(false);
        assert!(
            without.metrics_calculator.is_none(),
            "a run without the metrics request holds no accumulator"
        );

        let with = build(true);
        assert!(
            with.metrics_calculator.is_some(),
            "a run that requests metrics holds the accumulator, built at freeze"
        );
    }
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::time::Duration;

    /// The step's snapshot path allocates nothing after the first step:
    /// the equipment snapshot copies in place, the environment update's
    /// slot writes reuse their retained vectors, and every domain
    /// `set_from` reuses the slot's update. The site accumulators are
    /// `#[cfg(test)]` fields bracketed by `thread_allocations()` reads
    /// on the step path itself; this binary installs the counting
    /// allocator, so the counts are real. The recorder's allocations
    /// (no report configured here) and everything outside the brackets are
    /// out of scope.
    #[test]
    fn dwelling_snapshot_allocation_free_after_first_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            chrono::Duration::hours(2),
            None,
            Vec::new(),
            // The BEopt example schedule does not name every mapped
            // column; the profiles load from the repo's defaults.
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.run_timestep(false).expect("first step");
        let baseline = dwelling.snapshot_allocation_totals().totals();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("step");
        }
        for (site, before, after) in dwelling
            .snapshot_allocation_totals()
            .totals()
            .into_iter()
            .zip(baseline)
            .map(|((name, after), (_, before))| (name, before, after))
        {
            assert_eq!(
                after,
                before,
                "snapshot site '{site}' allocated {} times after the first step",
                after - before
            );
        }
    }

    /// The `state_snapshot` phase's allocation delta, the witness for the
    /// phase's own allocations (the profiling record's second-heaviest
    /// phase): the equipment snapshot, the two per-zone HVAC delivery
    /// vectors and the step result's zone temperatures. A fully loaded
    /// dwelling (the OCHRE sample home's roster) is stepped through the
    /// same counting allocator the site test above reads, into one
    /// reused step result (the shape `simulate()` steps in), and the
    /// phase must allocate nothing on any step after the first.
    #[test]
    fn state_snapshot_phase_allocation_free_after_first_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            chrono::Duration::hours(2),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        let mut step_result = StepResult::default();
        dwelling
            .run_timestep_into(false, &mut step_result)
            .expect("first step");
        let baseline = dwelling.snapshot_allocation_totals().state_snapshot_phase;
        for _ in 0..4 {
            dwelling
                .run_timestep_into(false, &mut step_result)
                .expect("step");
        }
        let after = dwelling.snapshot_allocation_totals().state_snapshot_phase;
        assert_eq!(
            after,
            baseline,
            "the state_snapshot phase allocated {} times over 4 steps after the first",
            after - baseline
        );
    }

    /// The warm-up loop's step-result allocation, the witness for the
    /// census site the P1 record names: each warm-up step returned a
    /// fresh `StepResult` the loop dropped unread. The loop steps
    /// through one reused result (the `simulate_inner` shape), so after
    /// its first step every warm-up step's `state_snapshot` phase
    /// allocates nothing. The convergence reads (the daily extremes and
    /// the daily peak deliveries in `WarmupRunner::run_silent`) come
    /// from the dwelling's own per-step fields after each step returns
    /// and never from the step result, so a reused buffer cannot feed a
    /// stale step into the comparison. The measured window is a second
    /// warm-up call: the construction's own default warm-up paid the
    /// phase's first-ever allocations (the equipment maps' entries, the
    /// delivery vectors' buffers), and the second call's single
    /// remaining allocation is the reused buffer's first fill.
    #[test]
    fn warmup_loop_result_allocation_free_after_first_step() {
        let config = parity_candidate(
            "cz4a_ashp_hpwh",
            "2024-02-27T00:00:00-07:00",
            900,
            hares_input::Warmup::default(),
        );
        let mut dwelling = Dwelling::from_config(config).expect("the candidate builds");

        // The construction ran the default converging warm-up, so every
        // first-ever allocation in the phase is already paid here.
        dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect("the baseline warm-up runs");
        let baseline = dwelling.snapshot_allocation_totals().state_snapshot_phase;

        let days = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect("the measured warm-up runs");
        let after = dwelling.snapshot_allocation_totals().state_snapshot_phase;
        assert_eq!(
            after,
            baseline + 1,
            "the warm-up loop allocated {} times in the state_snapshot phase \
             beyond the reused result's first fill over its {days} days of \
             steps: every warm-up step after the first must write the \
             reused result in place",
            after - baseline,
        );
    }

    /// The step's stage-rank scratch allocation, the witness for the
    /// census site the P1 record names (`stepped_stage_ranks`): a fresh
    /// `Vec::with_capacity` per step for the unconditional stage-ordering
    /// invariant, one allocation per step in every build. The site's
    /// accumulator (`stage_rank_scratch`) brackets exactly the buffer's
    /// acquisition, so the counts attribute to this site alone. RED at
    /// the parent: the delta is one per step. GREEN with the scratch
    /// persisted on the dwelling: zero on every step after the first.
    #[test]
    fn stage_rank_scratch_allocation_free_after_first_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            chrono::Duration::hours(2),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.run_timestep(false).expect("first step");
        let baseline = dwelling.snapshot_allocation_totals().stage_rank_scratch;
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("step");
        }
        let after = dwelling.snapshot_allocation_totals().stage_rank_scratch;
        assert_eq!(
            after,
            baseline,
            "the stage-rank scratch allocated {} times over 4 steps after the \
             first ({} per step): the scratch must persist across steps and \
             re-derive per step without allocating",
            after - baseline,
            (after - baseline) / 4,
        );
    }

    /// The humidity alpha telemetry's per-step rebuild, the witness for
    /// the census's second-heaviest site: the humidity update removed
    /// the alpha telemetry map from `equipment_telemetry`, rebuilt every
    /// zone's `humidity_semi_implicit_alpha_zone_N` key through
    /// `format!`, and reinserted the map under a fresh `String` key,
    /// every step. RED at the parent: one allocation per zone per step
    /// plus the map key per step (six zones on the OCHRE sample home:
    /// seven per step). GREEN when the map's entry updates in place and
    /// the zone keys build in a reused scratch: zero on every step after
    /// the first.
    #[test]
    fn humidity_alpha_telemetry_rebuild_is_allocation_free_after_first_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            chrono::Duration::hours(2),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.run_timestep(false).expect("first step");
        let baseline = dwelling.snapshot_allocation_totals().humidity_alpha_rebuild;
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("step");
        }
        let after = dwelling.snapshot_allocation_totals().humidity_alpha_rebuild;
        assert_eq!(
            after,
            baseline,
            "the humidity alpha telemetry rebuild allocated {} times over 4 \
             steps after the first: the alpha map must update in place",
            after - baseline,
        );
    }

    /// The observation path's telemetry map clone, the observe build's
    /// allocation census's B3 site's biggest half: the per-equipment
    /// capture cloned the equipment's telemetry map fresh every step (a
    /// fresh table plus one String per registered key: 177 keys + 15
    /// tables per step on the census's consumer fixture). The bracket is
    /// the site's own (`take_telemetry_site_allocations`), and this
    /// binary installs the counting allocator, so the counts are real.
    /// RED at the row's base: the per-step keys' count. GREEN once the
    /// observation path's clone goes through `Telemetry`'s hand-written
    /// `clone_from` (the steady state's in-place overwrite): zero on
    /// every step after the ring's first fills.
    #[cfg(feature = "observe")]
    #[test]
    fn observation_telemetry_clone_is_allocation_free_after_the_first_steps() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            // Four hours: the test steps ten of the fifteen-minute
            // steps (one fill, five warm-in, four measured).
            chrono::Duration::hours(4),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.enable_observer(4);
        dwelling.run_timestep(false).expect("first step");
        for _ in 0..5 {
            dwelling.run_timestep(false).expect("warm-in step");
        }
        // The warm-in's fills read and discarded: the site's bracket
        // restarts at zero for the measured window.
        let _ = crate::observer_capture::take_telemetry_site_allocations();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("measured step");
        }
        let delta = crate::observer_capture::take_telemetry_site_allocations();
        assert_eq!(
            delta, 0,
            "the observation path's telemetry clone allocated {} times over \
             4 observed steps after the ring's first fills: the \
             per-equipment capture must clone the telemetry map through \
             its own clone_from",
            delta,
        );
    }

    /// The frozen observation plan binds equipment by the descriptor's
    /// never-reused `EquipmentId`, never the roster position: a roster
    /// change between the plan's build and a read cannot shift a planned
    /// field onto another unit, and the surviving unit is read under its
    /// own name. RED at the position-bound base: the planned field reads
    /// the shifted unit's power.
    #[test]
    fn observation_plan_reads_surviving_equipment_under_its_own_name_after_a_removal() {
        let (_dir, toml_path) = temp_toml("observation_plan_equipment_id_survivor");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("Unit A", 500.0, &[true]).with_id(11),
            ))
            .expect("add Unit A");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("Unit B", 300.0, &[true]).with_id(12),
            ))
            .expect("add Unit B");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("Unit C", 200.0, &[true]).with_id(13),
            ))
            .expect("add Unit C");
        dwelling.step().expect("one step");
        let plan = dwelling
            .observation_plan(&["equipment_power[Unit B]".to_string()])
            .expect("the plan resolves");
        dwelling.remove_equipment("Unit A").expect("remove Unit A");

        let mut out = vec![0.0_f64; 1];
        dwelling
            .observe_into(&plan, &mut out)
            .expect("the surviving unit's field still resolves");
        // Unit B's own 300 W: the position-bound base reads the shifted
        // unit's power (Unit C's 200 W) with no error.
        assert_eq!(
            out[0], 300.0,
            "equipment_power[Unit B] must read Unit B's own power after \
             Unit A left the roster"
        );
    }

    /// A unit the plan named that has left the roster is a typed error
    /// naming the field and the id, not a panic out of bounds and not a
    /// silent read of whatever took the slot. RED at the position-bound
    /// base: the read panics (or reads the shifted unit).
    #[test]
    fn observation_plan_refuses_a_removed_equipment_field_by_name_and_id() {
        let (_dir, toml_path) = temp_toml("observation_plan_equipment_id_removed");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("Unit A", 500.0, &[true]).with_id(11),
            ))
            .expect("add Unit A");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("Unit C", 200.0, &[true]).with_id(13),
            ))
            .expect("add Unit C");
        dwelling.step().expect("one step");
        let plan = dwelling
            .observation_plan(&[
                "equipment_power[Unit A]".to_string(),
                "equipment_power[Unit C]".to_string(),
            ])
            .expect("the plan resolves");
        dwelling.remove_equipment("Unit A").expect("remove Unit A");

        let mut out = vec![0.0_f64; 2];
        let err = dwelling
            .observe_into(&plan, &mut out)
            .expect_err("the removed unit's field must be a typed error");
        let message = err.to_string();
        assert!(
            message.contains("equipment_power[Unit A]"),
            "the error must name the planned field: {message}"
        );
        assert!(
            message.contains("11"),
            "the error must name the missing equipment id: {message}"
        );
    }

    /// The pre-step port snapshot buffer's writes, the observe build's
    /// allocation census's B1 fill and B4 re-clone: the step cloned a
    /// fresh `PortSlots` per step (the thermal, fluid and humidity Vecs)
    /// and re-cloned a fresh one after every equipment's step for the
    /// next equipment's diff (3 per equipment per step). The single
    /// persistent buffer's `copy_into` reuses the Vec capacities, so
    /// after the first observed step the site allocates nothing. RED at
    /// the parent (the fill plus the re-clones, per step); GREEN at the
    /// commit: zero on every step after the buffer's first fill.
    #[cfg(feature = "observe")]
    #[test]
    fn port_snapshot_buffer_is_allocation_free_after_the_first_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");

        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            // Four hours: the test steps ten of the fifteen-minute
            // steps (one fill, five warm-in, four measured).
            chrono::Duration::hours(4),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.enable_observer(4);
        dwelling.run_timestep(false).expect("first step");
        for _ in 0..5 {
            dwelling.run_timestep(false).expect("warm-in step");
        }
        // The warm-in's fills read and discarded: the sites' brackets
        // restart at zero for the measured window.
        dwelling.observe_allocations = ObserveAllocations::default();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("measured step");
        }
        let delta = dwelling.observe_allocations.port_snapshot_buf;
        assert_eq!(
            delta, 0,
            "the port snapshot buffer's writes allocated {delta} times over \
             4 observed steps after the buffer's first fill: the step-start \
             fill and the per-equipment re-writes must reuse the buffer's \
             Vec capacities",
        );
    }

    /// A der-shaped dwelling (the cz6b parity fixture, the battery's BMS
    /// in `SelfConsumption`: the two registered actors, the census's
    /// actor-bearing secondary's own roster) at 900 s steps, no reports,
    /// warm-up disabled: the test steps its own warm-in.
    #[cfg(feature = "observe")]
    fn actor_bearing_dwelling(steps: usize) -> Dwelling {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/parity/cz6b_pv_battery_ev");
        Dwelling::from_config(DwellingConfig {
            hpxml: InputSource::Path(fixture.join("building.xml")),
            schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
            weather: WeatherInput::Path(fixture.join("weather.epw")),
            defaults: DefaultsSource::directory(shipped_defaults_dir()),
            settings: DwellingSettings::new(
                SimulationConfig {
                    metrics_min_hvac_runtime_fraction:
                        hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                    metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                    daylight_saving: hares_input::DaylightSavingMode::default(),
                    grid: Default::default(),
                    max_memory_rows: None,
                    scenario_seed: None,
                    schedule_diversity: Default::default(),
                    start_time: DateTime::parse_from_rfc3339("2023-06-01T00:00:00-07:00")
                        .expect("valid start time"),
                    duration: chrono::Duration::seconds(900 * steps as i64),
                    time_res: chrono::Duration::seconds(900),
                    reports: Vec::new(),
                    diagnostics: false,
                    metrics: false,
                    output_chunk_size: 1024,
                    setpoint_deadband_c: None,
                    master_seed: 0,
                    civil_timezone: None,
                    site_location: hares_input::SiteLocationOverride::default(),
                    max_consecutive_step_failures:
                        hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                    health_policy: hares_input::HealthPolicy::default(),
                    first_hour_interpolation: Default::default(),
                    weather_year: hares_input::WeatherYear::default(),
                    warmup: hares_input::Warmup::Disabled,
                    strict_envelope_lut: false,
                },
                Some(serde_json::json!({
                    "Battery": {"bms_mode": "{\"SelfConsumption\": {\"min_soc\": 0.1, \
                     \"max_soc\": 0.95, \"solar_only_charging\": false}}"}
                })),
                1,
                None,
            ),
        })
        .expect("the actor-bearing fixture dwelling builds")
    }

    /// The observed dispatch passes' captures, the observe build's
    /// allocation census's B6: the observing drain built a fresh signals
    /// Vec per pass and the merge extended a fresh target's Vec, so the
    /// solver-feedback actor's same-step queue paid the Vec growths
    /// every step. The buffers are the recycled slot's own post-dispatch
    /// capture now: the signals Vec clears once per step and every pass
    /// appends; the merge is the concatenation itself. RED at the
    /// parent: the capture's per-step growths. GREEN once the retained
    /// buffers landed, and the scan's own transients died in the second
    /// row: the per-tier requests are addressed through the tier's
    /// slices directly (no collected Vec of references), the
    /// recorded-from ledger and the conflicts throwaway are persistent
    /// scratch cleared per pass, and the conflict's inner signals Vec
    /// rents from the pool the cleared records return their buffers to.
    /// The site's steady state allocates nothing.
    #[cfg(feature = "observe")]
    #[test]
    fn dispatch_capture_buffers_reuse_their_allocations() {
        let mut dwelling = actor_bearing_dwelling(16);
        dwelling.enable_observer(4);
        for step in 0..8 {
            dwelling
                .run_timestep(false)
                .unwrap_or_else(|err| panic!("warm-in step {step} must succeed: {err:?}"));
        }
        dwelling.observe_allocations = ObserveAllocations::default();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("measured step");
        }
        let delta = dwelling.observe_allocations.dispatch_capture_buf;
        assert_eq!(
            delta, 0,
            "the observed dispatch captures allocated {} times over 4 \
             observed steps: the retained signals Vec and merge target \
             allocate nothing, and the same-tier conflict scan's own \
             transients (this fixture's steady step records two real \
             same-tier conflicts: ASHP Heater's three Schedule-tier \
             requests and ASHP Cooler's two) run on the dispatcher's \
             persistent scratch and the rented inner signals buffer",
            delta,
        );

        // The captured content is unchanged: every pass's signals in
        // dispatch order over the pre-pass's conflict list.
        // Steady-step dispatch for cz6b_pv_battery_ev: 2 cycling HVAC units
        // (ASHP Heater, ASHP Cooler) × 2 thermal-port zones (Indoor + vented-attic
        // duct zone) NonHvacZoneInput signals, plus IdealCapacity (ASHP Heater),
        // SelfConsumption (Battery), and SOCTarget (Electric Vehicle) = 7 signals.
        let snapshots = dwelling.drain_observations();
        let last = snapshots
            .last()
            .expect("the ring holds the step's snapshot");
        let post = last
            .phases
            .post_dispatch
            .as_ref()
            .expect("the dispatch capture");
        assert_eq!(
            post.signals.len(),
            7,
            "the step's seven dispatched signals (4 NonHvacZoneInput across \
             2 thermal-port zones × 2 cycling HVAC units + IdealCapacity + \
             SelfConsumption + SOCTarget)"
        );
        assert!(
            post.signals.iter().all(|s| s.delivered),
            "every captured steady-step signal must be delivered"
        );
        assert_eq!(
            post.signals
                .iter()
                .filter(|s| matches!(s.signal, ControlSignal::NonHvacZoneInput { .. }))
                .count(),
            4,
            "two cycling HVAC units × two thermal-port zones (Indoor + attic duct zone)"
        );
        assert!(
            post.same_tier_conflicts.is_empty(),
            "the merged capture keeps the pre-pass's conflict list (empty here), \
             the post-decide pass's conflicts recording to the scan's own throwaway"
        );
    }

    /// The observing capture sites' own brackets, the observe census's
    /// second row: the per-equipment pre-step port captures (the
    /// census's B2), the two equipment-phase captures' port snapshots
    /// (B5), the environment capture (B7), the solver capture (B8, with
    /// the pass-through thermal-update clone gone), and the zone-update
    /// capture (B10) write through the recycled slot's own buffers, so
    /// the steady state allocates nothing at any of them. RED at the
    /// parent: the window pin carried the row's whole removal (12,937
    /// to 5,736 over its 96-step window); each bracket here isolates
    /// its site, and a site's fix reverted re-inflates its own
    /// accumulator.
    #[cfg(feature = "observe")]
    #[test]
    fn the_recycled_capture_sites_allocate_nothing_after_the_first_steps() {
        let mut dwelling = actor_bearing_dwelling(16);
        dwelling.enable_observer(4);
        for step in 0..8 {
            dwelling
                .run_timestep(false)
                .unwrap_or_else(|err| panic!("warm-in step {step} must succeed: {err:?}"));
        }
        dwelling.observe_allocations = ObserveAllocations::default();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("measured step");
        }
        let allocations = dwelling.observe_allocations;
        assert_eq!(
            allocations.equipment_pre_ports, 0,
            "the per-equipment pre-step port captures allocated {} times \
             over 4 observed steps: the recycled path must write the \
             capture into the recycled observation's own port Vecs before \
             the equipment steps",
            allocations.equipment_pre_ports,
        );
        assert_eq!(
            allocations.phase_captures, 0,
            "the equipment-phase captures' port snapshots allocated {} \
             times over 4 observed steps: the assembly must refill the \
             recycled phase captures' Vecs",
            allocations.phase_captures,
        );
        assert_eq!(
            allocations.environment_capture, 0,
            "the environment capture allocated {} times over 4 observed \
             steps: the fill must overwrite the recycled slot's own \
             capture in place",
            allocations.environment_capture,
        );
        assert_eq!(
            allocations.solver_capture, 0,
            "the solver capture allocated {} times over 4 observed steps: \
             the fill must overwrite the recycled slot's own capture in \
             place, the domain updates through their clone_from and the \
             envelope gains through its own",
            allocations.solver_capture,
        );
        assert_eq!(
            allocations.zone_update_capture, 0,
            "the zone-update capture allocated {} times over 4 observed \
             steps: the fill must overwrite the recycled slot's own \
             capture in place",
            allocations.zone_update_capture,
        );
    }

    /// The actor telemetry keys' per-step collect, the observe build's
    /// allocation census's B12: per actor per step, the exact-capacity
    /// keys Vec, one String clone per key, the actor's name, and the
    /// outer collect (22 per step on this fixture: 10 + 11 + 1). The key
    /// set is frozen at the telemetry's seal, so the list is cached as
    /// one Arc per actor at the first observed push, cloned as an Arc
    /// per step into the recycled slot's own Vec: zero per step in the
    /// steady state. The content is pinned against the actors' live
    /// telemetry maps: the same names, the same sorted key lists, the
    /// same order.
    #[cfg(feature = "observe")]
    #[test]
    fn actor_telemetry_keys_are_the_frozen_arcs_and_allocate_nothing() {
        let mut dwelling = actor_bearing_dwelling(16);
        dwelling.enable_observer(4);
        for step in 0..8 {
            dwelling
                .run_timestep(false)
                .unwrap_or_else(|err| panic!("warm-in step {step} must succeed: {err:?}"));
        }
        dwelling.observe_allocations = ObserveAllocations::default();
        for _ in 0..4 {
            dwelling.run_timestep(false).expect("measured step");
        }
        let delta = dwelling.observe_allocations.actor_telemetry_keys;
        assert_eq!(
            delta, 0,
            "the actor telemetry keys' collect allocated {} times over 4 \
             observed steps: the frozen key lists must cache as one Arc \
             per actor and clone the Arc per step",
            delta,
        );

        // The content: the ring's latest snapshot's entries are the
        // actors' own names and sorted telemetry key lists, in actor
        // order, whatever the element's shared form.
        let snapshots = dwelling.drain_observations();
        let last = snapshots
            .last()
            .expect("the ring holds the step's snapshot");
        let expected: Vec<(String, Vec<String>)> = snapshot_actor_keys_for_check(&dwelling);
        assert_eq!(last.actor_telemetry_keys.len(), expected.len());
        for (entry, (name, keys)) in last.actor_telemetry_keys.iter().zip(&expected) {
            assert_eq!(&entry.0, name, "the actor's name is the cached one");
            assert_eq!(
                &entry.1, keys,
                "the actor's key list is the sorted frozen set"
            );
        }
    }

    /// The actor telemetry keys' expected content, read from the actors'
    /// live telemetry maps: per actor with telemetry, its name and its
    /// sorted key list, in actor order.
    #[cfg(feature = "observe")]
    fn snapshot_actor_keys_for_check(dwelling: &Dwelling) -> Vec<(String, Vec<String>)> {
        dwelling
            .actors
            .iter()
            .filter_map(|actor| {
                actor.telemetry().map(|tel| {
                    let mut keys: Vec<String> = tel.keys().map(str::to_string).collect();
                    keys.sort();
                    (actor.name().to_string(), keys)
                })
            })
            .collect()
    }

    /// A custom solver's slot is resolved once at installation: the
    /// returned handle reads the solver's update after a step, and every
    /// installation that would drift the step path's fixed slot set is
    /// an error naming the id.
    #[test]
    fn custom_domain_slot_resolved_at_installation() {
        use hares_types::{DomainSolver, DomainUpdate, EnvironmentState, PortSlots};
        use std::time::Duration as StdDuration;

        struct StubSolver {
            id: hares_types::DomainId,
        }

        impl DomainSolver for StubSolver {
            fn domain_id(&self) -> hares_types::DomainId {
                self.id
            }
            fn resolve(
                &mut self,
                _ports: &PortSlots,
                _env: &EnvironmentState,
                _dt: StdDuration,
                out: &mut DomainUpdate,
            ) -> std::result::Result<(), HaresError> {
                out.custom_payload = Some(vec![7.0]);
                Ok(())
            }
        }

        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let slot = dwelling
            .install_domain_solver(Box::new(StubSolver {
                id: hares_types::DomainId(42),
            }))
            .expect("first install of DomainId(42)");

        dwelling.run_timestep(false).expect("step");

        let update = dwelling
            .latest_env
            .domains
            .custom(slot)
            .expect("the solver's slot is written after a step");
        assert_eq!(update.domain_id, hares_types::DomainId(42));
        assert_eq!(update.custom_payload, Some(vec![7.0]));

        // The same id, a fixed id, and any id at all after the first
        // step: all refused, each error naming the id.
        let again = dwelling
            .install_domain_solver(Box::new(StubSolver {
                id: hares_types::DomainId(42),
            }))
            .expect_err("a duplicate id must be refused");
        assert!(again.to_string().contains("DomainId(42)"));

        for fixed in [
            hares_types::THERMAL,
            hares_types::ELECTRICAL,
            hares_types::HUMIDITY,
            hares_types::FLUID,
            hares_types::SCHEDULE_DOMAIN_ID,
            hares_types::MAINS_WATER_DOMAIN_ID,
        ] {
            let err = dwelling
                .install_domain_solver(Box::new(StubSolver { id: fixed }))
                .expect_err("a fixed id must be refused");
            assert!(
                err.to_string().contains(&format!("{fixed:?}")),
                "the error must name the id: {err}"
            );
        }

        let err = dwelling
            .install_domain_solver(Box::new(StubSolver {
                id: hares_types::DomainId(43),
            }))
            .expect_err("no install after the first step");
        assert!(err.to_string().contains("DomainId(43)"));
    }

    /// A rollback reports every path of the heat it discards, short-wave
    /// and radiant included.
    #[test]
    fn rollback_discards_all_of_the_zone_heat() {
        let zone = ZoneId(1);
        let restored = PortSlots {
            thermal: vec![ThermalAccumulator::new(zone)],
            ..Default::default()
        };
        let rolled_back = PortSlots {
            thermal: vec![ThermalAccumulator {
                sensible_gain_w: 100.0,
                radiant_gain_w: 300.0,
                shortwave_gain_w: 100.0,
                latent_gain_w: 20.0,
                ..ThermalAccumulator::new(zone)
            }],
            ..Default::default()
        };
        assert_eq!(discarded_thermal_w(&rolled_back, &restored), 520.0);
    }

    fn equipment_refs(equipment: &[Box<dyn Equipment>]) -> Vec<&dyn Equipment> {
        equipment.iter().map(AsRef::as_ref).collect()
    }

    fn replace_equipment_for_test(dwelling: &mut Dwelling, equipment: Vec<Box<dyn Equipment>>) {
        // Keep the never-reused id counter monotonic across the swap: advance
        // past every entering id (never reuse — same contract as
        // `add_equipment`), but never lower it, so ids issued before the
        // swap cannot be reissued even if the new vector's max id is lower.
        let entering_max = equipment
            .iter()
            .map(|eq| eq.descriptor().id.0)
            .max()
            .unwrap_or(0);
        if let Some(next) = entering_max.checked_add(1) {
            dwelling.next_equipment_id = dwelling.next_equipment_id.max(next);
        }
        dwelling.equipment = equipment;
        dwelling.equipment_id_by_name = dwelling
            .equipment
            .iter()
            .map(|eq| (eq.descriptor().name.clone(), eq.descriptor().id))
            .collect();
        let declarations: Vec<PortDeclaration> = dwelling
            .equipment
            .iter()
            .flat_map(|eq| eq.ports())
            .copied()
            .collect();
        dwelling.ports = PortSlots::from_declarations(&declarations);
        dwelling.rollback_ports = PortSlots::from_declarations(&declarations);
        let equipment = equipment_refs(&dwelling.equipment);
        // Direct roster mutation, outside the install_roster_caches
        // funnel: like every equipment-set change it needs no explicit
        // invalidation of the persistent stage-rank scratch, which the
        // next step's equipment phase clears before its first push (the
        // field's doc carries the proof).
        dwelling.roster.equipment_execution_order = compute_equipment_execution_order(&equipment);
        dwelling.roster.equipment_ids = equipment.iter().map(|eq| eq.descriptor().id).collect();
        // The invariant-read caches follow the swapped roster exactly as the
        // roster-change plan rebuilds them, so a water-heating or EV
        // replacement is still scanned by `check_step_invariants`.
        dwelling.roster.invariant_reads =
            super::roster::build_invariant_read_caches(&equipment, dwelling.tank_node_keys.len());
        // The full producer bindings, rebuilt from the recorder's frozen
        // schema exactly as the roster-change plan rebuilds them: the
        // dwelling-level half follows the roster too (the axis-specific
        // setpoint sources among it), so a shorter roster degrades to
        // unbound columns instead of leaving a stale equipment position the
        // step indexes out of bounds. With output off there is no frozen
        // schema, so the bindings resolve against an empty one (every
        // column unbound, the plan's writes a no-op).
        let bindings_schema = dwelling
            .recorders
            .first()
            .map(|r| r.schema().clone())
            .unwrap_or_else(arrow::datatypes::Schema::empty);
        let actor_refs: Vec<&dyn Actor> = dwelling.actors.iter().map(AsRef::as_ref).collect();
        let expected: std::collections::HashSet<String> = bindings_schema
            .fields()
            .iter()
            .skip(1)
            .map(|f| f.name().clone())
            .collect();
        dwelling.roster.recording.bindings = build_output_row_bindings(
            &bindings_schema,
            &hares_output::recording::build_output_column_index(&bindings_schema),
            &equipment,
            &recording::actor_telemetry_views(&actor_refs),
            &expected,
            dwelling.roster.bus_topology.buses(),
            dwelling.roster.bus_topology.components(),
        )
        .expect("test helper: producer bindings must resolve against the frozen schema");
        dwelling
            .solver_feedback_actor
            .set_dispatch_targets(compute_equipment_dispatch_targets(&equipment));
        dwelling.retain_live_equipment_snapshots();
        for eq in &dwelling.equipment {
            dwelling
                .latest_env
                .equipment_core
                .entry(eq.descriptor().id)
                .or_insert_with(|| eq.core_output().clone());
        }
        dwelling.step_failed = vec![false; dwelling.equipment.len()];
        dwelling.consecutive_step_failures = vec![0; dwelling.equipment.len()];
        assert_eq!(
            dwelling.roster.equipment_ids.len(),
            dwelling.consecutive_step_failures.len(),
            "test helper: the per-equipment vectors stay index-aligned"
        );
    }

    struct TestReactiveEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        active_power_kw: f64,
        reactive_power_var: f64,
        ports: Vec<PortDeclaration>,
        core_output: CoreOutput,
    }

    impl TestReactiveEquipment {
        fn new(name: &str, active_power_kw: f64, reactive_power_var: f64) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(2),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("TestReactiveEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::REACTIVE,
                    telemetry_fields: vec![
                        TelemetryField::power_kw("active_power_kw", "active electrical power"),
                        TelemetryField::ratio("reactive_power_kvar", "reactive electrical power"),
                    ],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(2),
                active_power_kw,
                reactive_power_var,
                ports: vec![PortDeclaration::electrical()],
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for TestReactiveEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.telemetry
                .insert("active_power_kw", self.active_power_kw);
            self.telemetry
                .insert("reactive_power_kvar", self.reactive_power_var);
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: self.active_power_kw * 1000.0,
                reactive_power_var: self.reactive_power_var,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            // Keep CoreOutput consistent with the port contribution above
            // (validate_port_core_electrical_consistency is unconditional).
            self.core_output.flows.electric_w = Some(hares_types::ElectricPower::consumption(
                self.active_power_kw * 1000.0,
            )?);
            self.core_output.flows.reactive_power_var = Some(self.reactive_power_var);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    /// Test equipment that raises one warning in `init` and one in its third
    /// step, through the `drain_warnings` channel.
    #[cfg(test)]
    struct TestWarningEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        ports: Vec<PortDeclaration>,
        warnings: Vec<Warning>,
        steps_done: u32,
    }

    #[cfg(test)]
    impl TestWarningEquipment {
        fn new(name: &str) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("TestWarningEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                core_output: CoreOutput::default(),
                ports: vec![PortDeclaration::electrical()],
                warnings: Vec::new(),
                steps_done: 0,
            }
        }
    }

    #[cfg(test)]
    impl Equipment for TestWarningEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.warnings.clear();
            self.steps_done = 0;
            self.warnings.push(Warning::new(
                self.descriptor.name.as_str(),
                "test equipment init warning",
            ));
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.steps_done += 1;
            if self.steps_done == 3 {
                self.warnings.push(Warning::new(
                    self.descriptor.name.as_str(),
                    "test equipment step warning",
                ));
            }
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: 0.0000,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            self.core_output.flows.electric_w = Some(hares_types::ElectricPower::consumption(0.0)?);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
            out.append(&mut self.warnings);
        }
    }

    /// The warning channel carries an equipment's init and step warnings into
    /// the dwelling's log: the init warning drains at registration, the step
    /// warning drains beside the health counts carrying the step index.
    #[test]
    fn equipment_warnings_reach_the_dwelling_log() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");
        // The fixture's construction warnings (its site gives no terrain or
        // shielding) are not under test.
        dwelling.take_warnings();

        let mut warner = TestWarningEquipment::new("Warner");
        warner
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init warning test equipment");
        dwelling
            .add_equipment(Box::new(warner))
            .expect("add warning test equipment");

        let warnings = dwelling.take_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the init warning drains at registration, got {warnings:?}"
        );
        assert!(
            warnings[0].source.as_ref() == "Warner" && warnings[0].message.contains("init warning"),
            "the init warning names the equipment: {}",
            warnings[0]
        );

        for _ in 0..3 {
            dwelling.run_timestep(false).expect("dwelling step");
        }
        let warnings = dwelling.take_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "one step warning from the third step, got {warnings:?}"
        );
        assert!(
            warnings[0].to_string().starts_with("step 2: "),
            "the step warning carries the step index: {}",
            warnings[0]
        );
        assert!(
            warnings[0].source.as_ref() == "Warner" && warnings[0].message.contains("step warning"),
            "the step warning names the equipment: {}",
            warnings[0]
        );
    }

    /// A tariff's parse warnings report through `set_tariff` into the run's
    /// warning log.
    #[test]
    fn set_tariff_reports_tariff_parse_warnings() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");
        // The fixture's construction warnings are not under test.
        dwelling.take_warnings();

        let tariff = ElectricTariff {
            parse_warnings: vec!["test tariff parse warning".to_string()],
            ..ElectricTariff::default()
        };
        dwelling
            .set_tariff(tariff, chrono_tz::Tz::UTC)
            .expect("set_tariff with a parse warning succeeds");

        let warnings = dwelling.take_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the tariff parse warning reaches the log, got {warnings:?}"
        );
        assert!(
            warnings[0]
                .to_string()
                .starts_with("tariff: test tariff parse warning"),
            "the warning is prefixed with the tariff source: {}",
            warnings[0]
        );
    }

    /// Test equipment that correctly deposits power into ports but
    /// under-reports electric power in `core_output()`, used to verify
    /// that `validate_port_core_electrical_consistency` fails the step on
    /// the discrepancy.
    #[cfg(test)]
    struct UnderReportingEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        true_power_kw: f64,
        reported_power_kw: f64,
        ports: Vec<PortDeclaration>,
    }

    #[cfg(test)]
    impl UnderReportingEquipment {
        fn new(name: &str, true_power_kw: f64, reported_power_kw: f64) -> Self {
            let mut co = CoreOutput::default();
            co.flows.electric_w =
                Some(hares_types::ElectricPower::consumption(reported_power_kw).unwrap());
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(99),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("UnderReportingEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![TelemetryField::power_kw(
                        "power_kw",
                        "electrical power",
                    )],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                core_output: co,
                true_power_kw,
                reported_power_kw,
                ports: vec![PortDeclaration::electrical()],
            }
        }
    }

    #[cfg(test)]
    impl Equipment for UnderReportingEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.telemetry.insert("power_kw", self.reported_power_kw);
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: self.true_power_kw * 1000.0,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    /// Test equipment reproducing the water-heater bug class: the port
    /// receives a nonzero reactive contribution while `CoreOutput` reports
    /// `flows.reactive_power_var = None`. Active power is consistent, so
    /// only the reactive check of
    /// `validate_port_core_electrical_consistency` fires.
    #[cfg(test)]
    struct ReactiveDivergentEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        active_power_kw: f64,
        silent_reactive_kvar: f64,
        ports: Vec<PortDeclaration>,
    }

    #[cfg(test)]
    impl ReactiveDivergentEquipment {
        fn new(name: &str, active_power_kw: f64, silent_reactive_kvar: f64) -> Self {
            let mut co = CoreOutput::default();
            co.flows.electric_w =
                Some(hares_types::ElectricPower::consumption(active_power_kw * 1000.0).unwrap());
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(98),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("ReactiveDivergentEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: co,
                active_power_kw,
                silent_reactive_kvar,
                ports: vec![PortDeclaration::electrical()],
            }
        }
    }

    #[cfg(test)]
    impl Equipment for ReactiveDivergentEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: self.active_power_kw * 1000.0,
                reactive_power_var: self.silent_reactive_kvar,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    struct DispatchAwareThermalEquipment {
        descriptor: EquipmentDescriptor,
        mode_override: Option<OperatingMode>,
        update_calls: Arc<AtomicUsize>,
        last_mode_code: Arc<AtomicU8>,
        core_output: CoreOutput,
    }

    impl DispatchAwareThermalEquipment {
        fn new(name: &str, update_calls: Arc<AtomicUsize>, last_mode_code: Arc<AtomicU8>) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(777),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("DispatchAwareThermalEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::MODE_OVERRIDE,
                    core_capabilities: CoreCapabilities::HAS_MODE | CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                mode_override: None,
                update_calls,
                last_mode_code,
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for DispatchAwareThermalEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            self.update_calls.fetch_add(1, Ordering::Relaxed);
            let mode = self.mode_override.unwrap_or(OperatingMode::Off);
            let code = if mode == OperatingMode::Heating { 1 } else { 0 };
            self.last_mode_code.store(code, Ordering::Relaxed);
            self.core_output.state.operating_mode = Some(mode);
            mode
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            if self
                .core_output
                .state
                .operating_mode
                .is_some_and(|m| m.is_active())
            {
                self.core_output.flows.electric_w = Some(ElectricPower::Consumption(1.0));
                ports.accumulate(&PortContribution::Electrical {
                    active_power_w: 1.0000,
                    reactive_power_var: 0.0,
                    bus_id: BusId::MAIN,
                    switchover_unserved_w: 0.0,
                })?;
            }
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            static EMPTY_TELEMETRY: std::sync::OnceLock<Telemetry> = std::sync::OnceLock::new();
            EMPTY_TELEMETRY.get_or_init(Telemetry::default)
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(Vec::new())
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            if let ControlSignal::ModeOverride { mode } = signal {
                self.mode_override = Some(*mode);
            }
            Ok(())
        }
    }

    #[cfg(test)]
    struct ThermalPortEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        deposited_thermal_w: f64,
        additional_deliveries: Vec<(ZoneId, f64)>,
        ports: Vec<PortDeclaration>,
    }

    #[cfg(test)]
    impl ThermalPortEquipment {
        fn new(name: &str, deposited_thermal_w: f64, reported_thermal_w: f64) -> Self {
            let mut co = CoreOutput::default();
            co.flows.thermal_output_w = Some(reported_thermal_w);
            co.flows.electric_w = Some(hares_types::ElectricPower::consumption(0.0).unwrap());
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(100),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("ThermalPortEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
                    telemetry_fields: vec![TelemetryField::power_w(
                        "thermal_output_w",
                        "thermal output",
                    )],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                core_output: co,
                deposited_thermal_w,
                additional_deliveries: Vec::new(),
                ports: vec![
                    PortDeclaration::electrical(),
                    PortDeclaration::thermal(ZoneId(1)),
                ],
            }
        }

        fn with_zone_delivery(mut self, zone: ZoneId, delivered_w: f64) -> Self {
            self.additional_deliveries.push((zone, delivered_w));
            self.ports.push(PortDeclaration::thermal(zone));
            self
        }
    }

    #[cfg(test)]
    impl Equipment for ThermalPortEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.telemetry.insert(
                "thermal_output_w",
                self.core_output.flows.thermal_output_w.unwrap_or(0.0),
            );
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Heating
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            ports.accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: self.deposited_thermal_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::HvacHeating,
            })?;
            for &(zone, delivered_w) in &self.additional_deliveries {
                ports.accumulate(&PortContribution::Thermal {
                    zone,
                    sensible_gain_w: delivered_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    category: ThermalCategory::HvacHeating,
                })?;
            }
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    #[cfg(test)]
    struct WaterHeatingEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        thermal_w: f64,
        ports: Vec<PortDeclaration>,
    }

    #[cfg(test)]
    impl WaterHeatingEquipment {
        fn new(name: &str, thermal_w: f64) -> Self {
            let mut co = CoreOutput::default();
            co.flows.thermal_output_w = Some(thermal_w);
            co.flows.electric_w = Some(hares_types::ElectricPower::consumption(0.0).unwrap());
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(200),
                    name: name.to_string(),
                    end_use: EndUse::WATER_HEATING,
                    equipment_type: Cow::Borrowed("WaterHeatingEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
                    telemetry_fields: vec![TelemetryField::power_w(
                        "thermal_output_w",
                        "thermal output",
                    )],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                core_output: co,
                thermal_w,
                ports: vec![
                    PortDeclaration::electrical(),
                    PortDeclaration::thermal(ZoneId(1)),
                ],
            }
        }
    }

    #[cfg(test)]
    impl Equipment for WaterHeatingEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            self.telemetry.insert(
                "thermal_output_w",
                self.core_output.flows.thermal_output_w.unwrap_or(0.0),
            );
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            ports.accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: self.thermal_w,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::JacketLoss,
            })?;
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }
    }

    #[cfg(test)]
    struct CoolingWithLatentEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        sensible_w: f64,
        latent_w: f64,
        ports: Vec<PortDeclaration>,
    }

    #[cfg(test)]
    impl CoolingWithLatentEquipment {
        fn new(name: &str, sensible_w: f64, latent_w: f64, reported_thermal_w: f64) -> Self {
            let mut co = CoreOutput::default();
            co.flows.thermal_output_w = Some(reported_thermal_w);
            co.flows.electric_w = Some(hares_types::ElectricPower::consumption(0.0).unwrap());
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(201),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_COOLING,
                    equipment_type: Cow::Borrowed("CoolingWithLatentEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
                    telemetry_fields: vec![TelemetryField::power_w(
                        "thermal_output_w",
                        "thermal output",
                    )],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                core_output: co,
                sensible_w,
                latent_w,
                ports: vec![
                    PortDeclaration::electrical(),
                    PortDeclaration::thermal(ZoneId(1)),
                ],
            }
        }
    }

    #[cfg(test)]
    impl Equipment for CoolingWithLatentEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            self.telemetry.insert(
                "thermal_output_w",
                self.core_output.flows.thermal_output_w.unwrap_or(0.0),
            );
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            ports.accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: self.sensible_w,
                radiant_gain_w: 0.0,
                latent_gain_w: self.latent_w,
                category: ThermalCategory::HvacCooling,
            })?;
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }
    }

    #[test]
    fn stage_rank_orders_execution_stages() {
        assert!(stage_rank(ExecutionStage::Independent) < stage_rank(ExecutionStage::Electrical));
        assert!(stage_rank(ExecutionStage::Electrical) < stage_rank(ExecutionStage::Thermal));
    }

    #[test]
    fn telemetry_reports_reactive_power_after_dwelling_step() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let mut reactive_eq = TestReactiveEquipment::new("ReactiveLoad", 2.0, 0.75);
        reactive_eq
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init reactive test equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(reactive_eq)]);

        dwelling.run_timestep(false).expect("dwelling step");
        let telemetry = dwelling.telemetry().unwrap();

        assert!((telemetry.reactive_power_var - 0.75).abs() < 1e-9);
    }

    /// Regression: an EV actively discharging (V2L, negative `ev_power_kw`)
    /// must not raise `base_load_kw`. The electrical port already routes the
    /// discharge into `generation_power_w`, so subtracting the *signed* EV
    /// power from `load_power_w` added the discharge magnitude to the
    /// non-dispatchable load — and the BMS caps its discharge at
    /// `base_load_kw`, so the error fed a control decision.
    #[test]
    fn base_load_kw_excludes_ev_discharge() {
        use hares_equipment::EvConfig;
        use hares_equipment::ev::Ev;
        use hares_equipment::scheduled_load::ScheduledLoad;
        use std::collections::HashMap;

        let (_dir, toml_path) = temp_toml("base_load_ev_discharge");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        let env = dwelling.latest_env().clone();

        // 1.5 kW constant non-dispatchable load.
        let mut raw: HashMap<String, ConfigValue> = HashMap::new();
        raw.insert("power_schedule_source".to_string(), "constant".into());
        raw.insert("power_constant_w".to_string(), 1500.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
        raw.insert("zone_id".to_string(), 1.0.into());
        let config = EquipmentConfig::raw("BaseLoad".to_string(), "ScheduledLoad".to_string(), raw);
        let mut load = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Lighting");
        load.init(&config, &env).expect("init ScheduledLoad");
        dwelling
            .add_equipment(Box::new(load))
            .expect("add_equipment must succeed");

        // V2L-capable EV, plugged in at home by default.
        let config = EquipmentConfig::from_typed(
            "EV1".to_string(),
            "EV".to_string(),
            EvConfig {
                equipment_id: None,
                capacity_j: 216000000.0,
                charging_level: Some("L2".to_string()),
                max_charging_power_w: 7200.0,
                charging_efficiency: None,
                l1_current_a: None,
                l1_voltage_v: None,
                soc_max: None,
                initial_soc: Some(0.8),
                battery_temp_c: None,
                min_charge_temp_c: None,
                full_power_temp_c: None,
                heater_power_w: None,
                heater_threshold_c: None,
                thermal_mass_j_per_k: None,
                ua_w_per_k: None,
                n_series: None,
                n_parallel: None,
                cell_resistance_ohm: None,
                v2l_enabled: Some(true),
                v2l_soc_reserve: Some(0.2),
                v2l_max_discharge_w: Some(3000.0),
                v2g_enabled: None,
                v2g_soc_reserve: None,
                v2g_max_discharge_w: None,
                chemistry: None,
                fuel_economy_j_per_m: None,
                ready_soc: None,
                charging_strategy: None,
                plug_in_policy: None,
                power_limit_w: None,
                initial_connection_state: None,
                driver_mode: Some(hares_types::EvDriverMode::Manual),
                power_factor: None,
                charger_capacity_va: None,
                cc_cv_transition_soc: None,
                charging_priority: None,
                discharge_respects_deadline: true,
                der_1547: None,
            },
        )
        .expect("typed EV config");
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &env).expect("init EV");
        // A Manual EV registers no built-in driver, so the EV runs on the
        // control command below alone.
        dwelling
            .add_equipment(Box::new(ev))
            .expect("add_equipment must succeed");

        // Command a 2 kW discharge and step once.
        dwelling.apply_control(
            "EV1",
            ControlSignal::PowerSetpoint {
                active_power_w: -2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );
        dwelling.step().expect("step with discharging EV");

        let summary = &dwelling.prior_electrical_summary;
        assert!(
            summary.ev_power_w < 0.0,
            "EV must be actively discharging, got ev_power_w = {}",
            summary.ev_power_w
        );
        assert!(
            (summary.base_load_w - 1500.0).abs() < 1e-6,
            "base_load_w must equal the 1.5 kW non-dispatchable load in W; \
             signed EV subtraction would have added the discharge (ev_power_w = {}), \
             got {}",
            summary.ev_power_w,
            summary.base_load_w
        );
    }

    /// Equipment that reports less electric power in `CoreOutput` than it
    /// deposits at the electrical port previously only tripped the soft
    /// `telemetry_consistency_flag`; the divergence now fails the step hard
    /// via `validate_port_core_electrical_consistency` before telemetry is
    /// ever assembled.
    #[test]
    #[cfg(test)]
    fn dwelling_step_errors_when_equipment_under_reports_power() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let mut eq = UnderReportingEquipment::new("UnderReporter", 3.0, 1.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init under-reporting equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("under-reporting equipment must fail the step in debug builds");
        let msg = err.to_string();
        assert!(
            msg.contains("port/core electrical consistency violation")
                && msg.contains("UnderReporter"),
            "step error must identify the port/core divergence, got: {msg}"
        );
    }

    /// The trait-default `reseed` pin's stub: it declares a random stream
    /// and every other trait requirement, and deliberately keeps the
    /// trait-default `reseed` refusal.
    struct NonReseedingEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl NonReseedingEquipment {
        fn new(name: &str) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("NonReseedingEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(0),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for NonReseedingEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn uses_rng_stream(&self) -> bool {
            true
        }

        // `reseed` deliberately left at its trait default: the refusal
        // this pin's test asserts.
    }

    /// A seeded component whose class does not implement the trait's
    /// `reseed` fails the dwelling's reseed naming it (the
    /// 'reseeding equipment ...' / 'reseeding actor ...' wrap), instead
    /// of silently keeping its old stream.
    #[test]
    fn reseed_refuses_when_a_seeded_component_keeps_the_default_reseed() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");

        // Equipment: the stub declares a random stream (`uses_rng_stream`)
        // and does not implement `reseed`.
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(NonReseedingEquipment::new("StreamlessEq"))],
        );
        let err = dwelling
            .reseed(7)
            .expect_err("the trait-default reseed must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("reseeding equipment 'StreamlessEq'")
                && msg.contains("no reseedable random stream"),
            "the equipment's refusal must wrap naming it, got: {msg}"
        );

        // Actor: a registered stub whose name the seeded-stream record
        // lists, its class not implementing `reseed` either.
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");
        dwelling
            .add_actor(Box::new(StubActor {
                name: "StreamlessActor".to_string(),
            }))
            .expect("the actor registers");
        dwelling
            .seeded_stream_actors
            .push("StreamlessActor".to_string());
        let err = dwelling
            .reseed(7)
            .expect_err("the trait-default reseed must refuse");
        let msg = err.to_string();
        assert!(
            msg.contains("reseeding actor 'StreamlessActor'")
                && msg.contains("no reseedable random stream"),
            "the actor's refusal must wrap naming it, got: {msg}"
        );
    }

    /// The water-heater bug class: equipment deposits reactive power at the
    /// electrical port while reporting `flows.reactive_power_var = None` in
    /// `CoreOutput`. The port/core consistency validator must fail the step.
    #[test]
    #[cfg(test)]
    fn dwelling_step_errors_when_port_reactive_diverges_from_core_output() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let mut eq = ReactiveDivergentEquipment::new("SilentReactive", 2.0, 0.6);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init reactive-divergent equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("silent port reactive contribution must fail the step in debug builds");
        let msg = err.to_string();
        assert!(
            msg.contains("port/core electrical consistency violation")
                && msg.contains("flows.reactive_power_var is None")
                && msg.contains("SilentReactive"),
            "step error must identify the silent reactive contribution, got: {msg}"
        );
    }

    #[test]
    fn run_timestep_fails_when_thermal_equipment_under_reports() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let mut eq = ThermalPortEquipment::new("ThermalUnderReporter", 1000.0, 50.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init thermal under-reporting equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("thermal consistency must fail the step when equipment reports 50 W while depositing 1000 W into the HvacHeating port");
        assert!(
            err.to_string().contains("HVAC thermal consistency"),
            "got: {err}"
        );
    }

    /// Post-DSE output split between the served and basement zones is still
    /// one HVAC unit's delivery. The consistency check must account for both
    /// destinations instead of expecting all output in the served zone.
    #[test]
    fn thermal_consistency_accepts_hvac_delivery_split_across_zones() {
        let mut dwelling = cz4a_with_metrics(false);
        let mut eq = ThermalPortEquipment::new("BasementFurnace", 6_400.0, 8_000.0)
            .with_zone_delivery(ZoneId(2), 1_600.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init multi-zone HVAC equipment");
        dwelling
            .clear_equipment()
            .expect("clear the fixture roster");
        dwelling
            .add_equipment(Box::new(eq))
            .expect("register multi-zone HVAC equipment");

        dwelling
            .run_timestep(false)
            .expect("6400 W conditioned + 1600 W basement delivery matches 8000 W post-DSE output");
    }

    #[test]
    fn thermal_consistency_rejects_mismatched_multi_zone_delivery() {
        let mut dwelling = cz4a_with_metrics(false);
        let mut eq = ThermalPortEquipment::new("BasementFurnace", 6_400.0, 8_000.0)
            .with_zone_delivery(ZoneId(2), 1_500.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init multi-zone HVAC equipment");
        dwelling
            .clear_equipment()
            .expect("clear the fixture roster");
        dwelling
            .add_equipment(Box::new(eq))
            .expect("register multi-zone HVAC equipment");

        let err = dwelling
            .run_timestep(false)
            .expect_err("a 100 W shortfall in the basement delivery must fail total conservation");
        assert!(err.to_string().contains("diff 100.000000 W"), "got: {err}");
    }

    #[test]
    fn thermal_consistency_rejects_offsetting_equipment_meter_errors() {
        let mut dwelling = cz4a_with_metrics(false);
        let mut over_reporter = ThermalPortEquipment::new("OverReportingHeater", 1_000.0, 1_100.0);
        over_reporter
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init over-reporting HVAC equipment");
        let mut under_reporter = ThermalPortEquipment::new("UnderReportingHeater", 1_000.0, 900.0);
        under_reporter.descriptor.id = EquipmentId(101);
        under_reporter
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init under-reporting HVAC equipment");
        dwelling
            .clear_equipment()
            .expect("clear the fixture roster");
        dwelling
            .add_equipment(Box::new(over_reporter))
            .expect("register over-reporting HVAC equipment");
        dwelling
            .add_equipment(Box::new(under_reporter))
            .expect("register under-reporting HVAC equipment");

        let err = dwelling
            .run_timestep(false)
            .expect_err("equal and opposite meter errors must not cancel across equipment");
        assert!(
            err.to_string().contains("OverReportingHeater")
                && err.to_string().contains("diff 100.000000 W"),
            "got: {err}"
        );
    }

    #[test]
    fn thermal_consistency_excludes_water_heating_by_end_use() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let mut eq = WaterHeatingEquipment::new("IndirectTank", 1000.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init water heating equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        dwelling
            .run_timestep(false)
            .expect("water heating equipment depositing 1000 W via JacketLoss with thermal_output_w=1000 W must be excluded from the thermal consistency check (end_use != HVAC_HEATING/COOLING)");
    }

    #[test]
    fn thermal_consistency_accounts_for_latent_cooling() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        // Deposit -1000 W sensible + -200 W latent = -1200 W total cooling.
        // Reported thermal_output_w = -1200 W matches total port deposit.
        let mut eq = CoolingWithLatentEquipment::new("CoolingEq", -1000.0, -200.0, -1200.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init cooling equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        dwelling
            .run_timestep(false)
            .expect("cooling equipment depositing -1000 W sensible + -200 W latent with thermal_output_w=-1200 W must match when latent is included in the port comparison");
    }

    #[test]
    fn thermal_consistency_detects_cooling_latent_mismatch() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        // Deposit -1000 W sensible + -200 W latent = -1200 W total cooling.
        // Reported thermal_output_w = -1000 W omits latent and under-reports.
        let mut eq = CoolingWithLatentEquipment::new("CoolingEq", -1000.0, -200.0, -1000.0);
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init cooling equipment");

        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("thermal consistency must detect the -200 W latent mismatch when the equipment reports thermal_output_w=-1000 W but the ports receive -1200 W total");
        assert!(
            err.to_string().contains("HVAC thermal consistency"),
            "got: {err}"
        );
    }

    #[test]
    fn thermal_mode_override_dispatch_is_applied_same_timestep() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let update_calls = Arc::new(AtomicUsize::new(0));
        let last_mode_code = Arc::new(AtomicU8::new(0));
        let thermal_eq = DispatchAwareThermalEquipment::new(
            "ThermalDispatchEq",
            Arc::clone(&update_calls),
            Arc::clone(&last_mode_code),
        );

        replace_equipment_for_test(&mut dwelling, vec![Box::new(thermal_eq)]);
        dwelling.apply_control(
            "ThermalDispatchEq",
            ControlSignal::ModeOverride {
                mode: OperatingMode::Heating,
            },
        );

        dwelling.run_timestep(false).expect("dwelling step");

        assert_eq!(
            update_calls.load(Ordering::Relaxed),
            2,
            "thermal equipment update_control must run before and after dispatch in the same step"
        );
        assert_eq!(
            last_mode_code.load(Ordering::Relaxed),
            1,
            "post-dispatch update_control must observe ModeOverride=Heating in the same step"
        );
    }

    #[test]
    fn invalid_signal_rejected_and_simulation_continues() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        dwelling.apply_control(
            "Ideal HVAC",
            ControlSignal::IdealCapacity {
                capacity_w: f64::NAN,
                degraded: false,
            },
        );

        let result = dwelling.run_timestep(false);
        assert!(
            result.is_ok(),
            "timestep should not panic on rejected signal"
        );

        let warnings = dwelling.take_warnings();
        let rejection = warnings.iter().find(|w| {
            w.message.contains("control apply failed for ") && w.message.contains("IdealCapacity")
        });
        assert!(
            rejection.is_some(),
            "expected a control-apply-failed warning, got: {warnings:?}"
        );
    }

    #[test]
    fn simulate_accumulates_steps_when_write_output_disabled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("write-output-off.toml");

        fs::write(
            &toml_path,
            r#"building_id = 424242

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling.simulate().expect("simulate");

        assert_eq!(
            dwelling.clock.current_step(),
            10,
            "simulate() must step the configured horizon to its end"
        );
        assert!(
            dwelling.flushed_batches().is_empty(),
            "no report configured must not produce recorder batches"
        );
    }

    #[test]
    fn unregistered_critical_equipment_returns_err_with_equipment_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("unregistered-critical.toml");

        fs::write(
            &toml_path,
            r#"building_id = 424243

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 600
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "MysteryBoiler9000"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let result = Dwelling::from_toml_config(&toml_path);

        let err = match result {
            Ok(_) => panic!("unknown HVAC class must fail dwelling construction"),
            Err(err) => err,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("MysteryBoiler9000"),
            "error must name missing equipment, got: {msg}"
        );
    }

    #[test]
    fn config_value_conversion_handles_scalars() {
        assert_eq!(
            json_value_to_config_value(&serde_json::json!(2.0)),
            Some(ConfigValue::Float(2.0))
        );
        assert_eq!(
            json_value_to_config_value(&serde_json::json!("x")),
            Some(ConfigValue::Text("x".to_string()))
        );
        assert_eq!(
            json_value_to_config_value(&serde_json::json!(true)),
            Some(ConfigValue::Bool(true))
        );
    }

    #[test]
    fn solver_feedback_collect_and_decide_dispatches_ideal_capacity() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        let eq = TestIdealEquipment::new("HVAC", ZoneId(1), 20.0);
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];

        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));

        // Simulate what the dwelling does: collect → decide
        // We can't call collect_and_solve without a real ThermalSolver,
        // but we can verify the full decide path by using the internal test helper.
        // The solver_feedback.rs unit tests cover collect_and_solve separately.
        actor.collect_and_solve_test(&equipment, |_zone, _target| 5000.0);

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByName(Arc::from("HVAC"))
        );
        assert_eq!(requests[0].priority, PriorityTier::Schedule);
        match &requests[0].signal {
            ControlSignal::IdealCapacity { capacity_w, .. } => {
                assert!((*capacity_w - 5000.0).abs() < 1e-9);
            }
            _ => panic!("expected IdealCapacity signal"),
        }
    }

    /// Test equipment that reports ideal_target() for solver feedback testing.
    struct TestIdealEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        ideal_capacity_w: f64,
        ideal_zone: ZoneId,
        ideal_target_c: f64,
        core_output: CoreOutput,
    }

    impl TestIdealEquipment {
        fn new(name: &str, zone: ZoneId, target_c: f64) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(1),
                    name: name.to_string(),
                    end_use: EndUse::HVAC_HEATING,
                    equipment_type: Cow::Borrowed("TestIdealEquipment"),
                    zone: Some(zone),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Thermal,
                    control_capabilities: ControlCapabilities::IDEAL_CAPACITY
                        | ControlCapabilities::THERMAL_SETPOINT,
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![TelemetryField::power_w(
                        tk::IDEAL_CAPACITY_W,
                        "ideal capacity from solver",
                    )],
                    zone_type: None,
                },
                telemetry: Telemetry::with_capacity(1),
                ideal_capacity_w: 0.0,
                ideal_zone: zone,
                ideal_target_c: target_c,
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for TestIdealEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.telemetry
                .insert(tk::IDEAL_CAPACITY_W, self.ideal_capacity_w);
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Heating
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            if let ControlSignal::IdealCapacity { capacity_w, .. } = signal {
                self.ideal_capacity_w = *capacity_w;
                self.telemetry.insert(tk::IDEAL_CAPACITY_W, *capacity_w);
            }
            Ok(())
        }

        fn ideal_target(&self) -> Option<(ZoneId, f64)> {
            Some((self.ideal_zone, self.ideal_target_c))
        }
    }

    #[test]
    fn solver_feedback_collect_decide_dispatch_full_pipeline() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        // Set up equipment that returns ideal_target
        let mut eq = TestIdealEquipment::new("IdealHVAC", ZoneId(1), 20.0);
        let env = crate::actor::testing::test_env().build();
        eq.init(&EquipmentConfig::default(), &env).ok();

        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];

        // Set up actor with cached targets (same as dwelling does)
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));

        // Step 1: collect_and_solve (mock solver returns 5000W)
        actor.collect_and_solve_test(&equipment, |_zone, _target| 5000.0);

        // Step 2: decide through Actor interface
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByName(Arc::from("IdealHVAC"))
        );
        assert_eq!(requests[0].priority, PriorityTier::Schedule);

        // Verify the IdealCapacity signal is NOT degraded (normal operation).
        match &requests[0].signal {
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                assert!((*capacity_w - 5000.0).abs() < 1e-9);
                assert!(
                    !degraded,
                    "normal solver output must not be flagged as degraded"
                );
            }
            _ => panic!("expected IdealCapacity signal"),
        }

        // Step 3: dispatch to equipment
        let mut dispatcher = ControlDispatcher::default();
        for req in requests {
            dispatcher.queue(req);
        }
        let mut warnings = WarningLog::new();
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
        assert!(
            (equipment[0]
                .telemetry()
                .get(tk::IDEAL_CAPACITY_W)
                .unwrap_or(0.0)
                - 5000.0)
                .abs()
                < 1e-9,
            "equipment should have received 5000W ideal capacity"
        );
    }

    /// When the solver feedback actor dispatches a degraded ideal capacity,
    /// the `degraded` flag must propagate through the signal to equipment.
    #[test]
    fn solver_feedback_degraded_capacity_propagates_to_signal() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        let eq = TestIdealEquipment::new("IdealHVAC", ZoneId(1), 20.0);
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];

        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));

        // Simulate solver returning a degraded (last-good) capacity.
        actor.push_pending_test(0, 4500.0, true);

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(requests.len(), 1);
        match &requests[0].signal {
            ControlSignal::IdealCapacity {
                capacity_w,
                degraded,
            } => {
                assert!((*capacity_w - 4500.0).abs() < 1e-9);
                assert!(
                    *degraded,
                    "degraded flag must be true when capacity is a fallback"
                );
            }
            _ => panic!("expected IdealCapacity signal"),
        }
    }

    #[test]
    fn solver_feedback_multiple_equipment_dispatches_correctly() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        let eq1 = TestIdealEquipment::new("HVAC_Zone1", ZoneId(1), 20.0);
        let eq2 = TestIdealEquipment::new("HVAC_Zone2", ZoneId(2), 22.0);
        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];

        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));
        actor.collect_and_solve_test(&equipment, |_zone, _target| 3000.0);

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByName(Arc::from("HVAC_Zone1"))
        );
        assert_eq!(
            requests[1].target,
            DispatchTarget::ByName(Arc::from("HVAC_Zone2"))
        );
    }

    #[test]
    fn solver_feedback_skips_equipment_without_ideal_target() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        let non_ideal = TestEquipment::new("Battery", ControlCapabilities::POWER_SETPOINT);
        let ideal = TestIdealEquipment::new("HVAC", ZoneId(1), 20.0);
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(non_ideal) as Box<dyn Equipment>,
            Box::new(ideal) as Box<dyn Equipment>,
        ];

        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));
        actor.collect_and_solve_test(&equipment, |_zone, _target| 7000.0);

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(
            requests.len(),
            1,
            "only ideal equipment should produce a signal"
        );
        assert_eq!(
            requests[0].target,
            DispatchTarget::ByName(Arc::from("HVAC"))
        );
    }

    #[test]
    fn equipment_execution_order_precomputed_at_init() {
        // Verify that equipment_execution_order is computed once and stored
        let eq1 = TestEquipment::new("NonThermal1", ControlCapabilities::POWER_SETPOINT);
        let eq2 = TestEquipment::new("NonThermal2", ControlCapabilities::POWER_SETPOINT);

        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];
        let order = compute_equipment_execution_order(&equipment_refs(&equipment));

        // Order should match equipment length
        assert_eq!(order.len(), 2);
        // All indices should be present
        assert!(order.contains(&0));
        assert!(order.contains(&1));
    }

    #[test]
    fn equipment_dispatch_targets_precomputed_at_init() {
        let eq1 = TestEquipment::new("Equipment1", ControlCapabilities::POWER_SETPOINT);
        let eq2 = TestEquipment::new("Equipment2", ControlCapabilities::POWER_SETPOINT);

        let equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];
        let targets = compute_equipment_dispatch_targets(&equipment_refs(&equipment));

        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0], DispatchTarget::ByName(Arc::from("Equipment1")));
        assert_eq!(targets[1], DispatchTarget::ByName(Arc::from("Equipment2")));
    }

    #[test]
    fn equipment_caches_sorted_by_stage_rank() {
        // Thermal equipment should come after non-thermal
        let thermal_eq = TestIdealEquipment::new("ThermalHVAC", ZoneId(1), 20.0);
        let nonthermal_eq = TestEquipment::new("NonThermal", ControlCapabilities::POWER_SETPOINT);

        // Add in reverse order (thermal first)
        let equipment: Vec<Box<dyn Equipment>> = vec![
            Box::new(thermal_eq) as Box<dyn Equipment>,
            Box::new(nonthermal_eq) as Box<dyn Equipment>,
        ];
        let order = compute_equipment_execution_order(&equipment_refs(&equipment));

        // Non-thermal should come first (lower stage rank)
        let nonthermal_idx = equipment
            .iter()
            .position(|e| e.descriptor().stage == ExecutionStage::Independent)
            .expect("non-thermal equipment exists");
        let thermal_idx = equipment
            .iter()
            .position(|e| e.descriptor().stage == ExecutionStage::Thermal)
            .expect("thermal equipment exists");

        // Order should have non-thermal before thermal
        let pos_nonthermal = order.iter().position(|&i| i == nonthermal_idx).unwrap();
        let pos_thermal = order.iter().position(|&i| i == thermal_idx).unwrap();
        assert!(
            pos_nonthermal < pos_thermal,
            "non-thermal should execute before thermal"
        );
    }

    // -----------------------------------------------------------------------
    // Dispatch wiring: signal count preservation (no signal loss)
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_delivers_all_signals_no_loss() {
        let eq1 = TestEquipment::new("Eq1", ControlCapabilities::POWER_SETPOINT);
        let eq2 = TestEquipment::new("Eq2", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        // Queue 3 signals to 2 different equipment
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Eq1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Eq2")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Eq1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut delivered_count = 0u32;
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];
        dispatcher.begin_step();
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, delivered, _, _| {
                    if delivered {
                        delivered_count += 1;
                    }
                },
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty(), "unexpected warnings: {:?}", warnings);
        assert_eq!(delivered_count, 3, "all 3 signals must be delivered");
        // Eq1 gets Grid (3.0) as last write, Eq2 gets Schedule (2.0)
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(3000.0)
        );
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(2000.0)
        );
    }

    /// `apply_control_validated_arc` derives the tier from the signal when no
    /// priority is given, so a `PowerLimit` queues at `Grid` exactly as the
    /// `&str` form did before it delegated here.
    #[test]
    fn apply_control_validated_arc_derives_the_grid_tier_for_a_power_limit() {
        let mut dwelling = bestest_dwelling();
        let mut equipment = TestEquipment::new("LoadA", ControlCapabilities::POWER_LIMIT);
        equipment
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init LoadA");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(equipment)]);

        dwelling
            .apply_control_validated_arc(
                Arc::from("LoadA"),
                ControlSignal::PowerLimit {
                    max_power_w: 1000.0,
                    ramp_rate_w_per_s: None,
                },
                None,
            )
            .expect("the power limit is accepted");

        let mut warnings = WarningLog::new();
        let mut tiers = Vec::new();
        dwelling.control_dispatcher.begin_step();
        dwelling
            .control_dispatcher
            .drain_tiers(
                &mut dwelling.equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |request, _, _, _| tiers.push(request.priority),
            )
            .expect("the dispatch pass succeeds");
        assert_eq!(
            tiers,
            vec![PriorityTier::Grid],
            "a PowerLimit with no explicit priority derives the Grid tier"
        );
    }

    // -----------------------------------------------------------------------
    // Dispatch wiring: same-tier same-target last-write-wins
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_same_tier_same_target_last_write_wins() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        // Two Schedule-tier signals to same equipment
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 9000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Last queued signal in the same tier wins (FIFO within tier, last write wins)
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(9000.0)
        );
    }

    #[test]
    fn dispatch_same_tier_same_target_reversed_order_changes_winner() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        // Same two signals as the last_write_wins test, but queued in reverse order.
        // This demonstrates that the outcome depends on FIFO order (actor registration
        // order), not on signal magnitude or any composition strategy.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 9000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Now the 1.0 kW signal wins — it was queued last.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(1000.0)
        );
    }

    #[test]
    fn dispatch_same_tier_same_target_three_signals_last_wins() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        for kw in [2.0, 7.0, 4.0] {
            dispatcher.queue(DispatchRequest {
                target: DispatchTarget::ByName(Arc::from("Heater")),
                signal: ControlSignal::PowerSetpoint {
                    active_power_w: kw * 1000.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                },
                priority: PriorityTier::Schedule,
            });
        }

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Last queued (4.0 kW) wins.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(4000.0)
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn dispatch_same_tier_same_target_observer_captures_conflict() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(capture.same_tier_conflicts.len(), 1);
        let conflict = &capture.same_tier_conflicts[0];
        assert_eq!(conflict.tier, PriorityTier::Schedule);
        assert!(matches!(&conflict.target, DispatchTarget::ByName(n) if n.as_ref() == "Heater"));
        assert_eq!(conflict.signals.len(), 2);
        // Last signal wins (overwrite-safe apply_control).
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(5000.0)
        );
        // Signals are recorded in FIFO order; the observer capture preserves both.
        assert_eq!(capture.signals.len(), 2);
    }

    #[cfg(feature = "observe")]
    #[test]
    fn dispatch_no_same_tier_conflict_observer_empty() {
        let eq1 = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);
        let eq2 = TestEquipment::new("Battery", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        // Different targets — no conflict.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert!(
            capture.same_tier_conflicts.is_empty(),
            "no conflict expected for different targets"
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn dispatch_different_tier_same_target_no_same_tier_conflict() {
        let eq = TestEquipment::new(
            "Heater",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::THERMAL_SETPOINT,
        );

        let mut dispatcher = ControlDispatcher::default();
        // Different tiers don't count as same-tier conflicts.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(22.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority: PriorityTier::UserOverride,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Cross-tier overwrite is normal priority-based dispatch, not a same-tier conflict.
        assert!(capture.same_tier_conflicts.is_empty());
        assert_eq!(capture.signals.len(), 2);
    }

    // -----------------------------------------------------------------------
    // Integration: two DR programs targeting the same battery
    // -----------------------------------------------------------------------

    #[test]
    fn two_dr_programs_targeting_same_battery_last_write_wins() {
        // Two DR programs at Grid tier emit different SOC setpoints for the
        // same battery. Last-write-wins determines the effective setpoint.
        let battery = TestEquipment::new(
            "Battery1",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );

        let mut dispatcher = ControlDispatcher::default();
        // DR program A: request SOC target of 0.80
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.80,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });
        // DR program B: request SOC target of 0.30
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.30,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(battery)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Last-queued signal (0.30) wins.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_SOC_TARGET),
            Some(0.30)
        );
    }

    #[test]
    fn two_dr_programs_same_battery_reversed_order_changes_winner() {
        let battery = TestEquipment::new(
            "Battery1",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );

        let mut dispatcher = ControlDispatcher::default();
        // Same signals, reversed: 0.30 first, 0.80 last → 0.80 wins.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.30,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.80,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(battery)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_SOC_TARGET),
            Some(0.80)
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn two_dr_programs_same_battery_observer_captures_conflict() {
        let battery = TestEquipment::new(
            "Battery1",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.80,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery1")),
            signal: ControlSignal::SOCTarget {
                target_soc: 0.30,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(battery)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(capture.same_tier_conflicts.len(), 1);
        let conflict = &capture.same_tier_conflicts[0];
        assert_eq!(conflict.tier, PriorityTier::Grid);
        assert!(matches!(&conflict.target, DispatchTarget::ByName(n) if n.as_ref() == "Battery1"));
        assert_eq!(conflict.signals.len(), 2);
        // Last signal (0.30) wins.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_SOC_TARGET),
            Some(0.30)
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn by_end_use_and_by_name_same_equipment_same_tier_observer_captures_conflict() {
        let mut eq = TestEquipment::new("Battery #1", ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.end_use = EndUse::BATTERY;

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery #1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 8000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert_eq!(
            capture.same_tier_conflicts.len(),
            1,
            "observer must detect mixed-variant (ByEndUse vs ByName) same-tier conflict"
        );
        let conflict = &capture.same_tier_conflicts[0];
        assert_eq!(conflict.tier, PriorityTier::Schedule);
        assert_eq!(conflict.signals.len(), 2);
        // Last-write-wins: the ByName signal (8.0) overwrites the ByEndUse signal (5.0).
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(8000.0)
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn by_end_use_and_by_name_different_equipment_no_false_observer_conflict() {
        let mut battery = TestEquipment::new("Battery #1", ControlCapabilities::POWER_SETPOINT);
        battery.descriptor.end_use = EndUse::BATTERY;
        let mut heater = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);
        heater.descriptor.end_use = EndUse::HVAC_HEATING;

        let mut dispatcher = ControlDispatcher::default();
        // ByEndUse for BATTERY targets Battery #1, ByName("Heater") targets Heater.
        // These are different equipment — no same-tier conflict.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 3000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(battery), Box::new(heater)];
        let mut capture = DispatchCapture::default();
        dispatcher
            .dispatch_into_observed_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                &mut capture.signals,
                Some(&mut capture.same_tier_conflicts),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        assert!(
            capture.same_tier_conflicts.is_empty(),
            "no conflict expected for ByEndUse vs ByName targeting different equipment"
        );
    }

    // -----------------------------------------------------------------------
    // Dispatch wiring: ByEndUse targets all matching equipment
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_by_end_use_targets_all_matching_equipment() {
        let mut eq1 = TestEquipment::new("Heater1", ControlCapabilities::POWER_SETPOINT);
        eq1.descriptor.end_use = EndUse::HVAC_HEATING;
        let mut eq2 = TestEquipment::new("Heater2", ControlCapabilities::POWER_SETPOINT);
        eq2.descriptor.end_use = EndUse::HVAC_HEATING;
        let mut eq3 = TestEquipment::new("Battery", ControlCapabilities::POWER_SETPOINT);
        eq3.descriptor.end_use = EndUse::BATTERY;

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::HVAC_HEATING),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(eq1), Box::new(eq2), Box::new(eq3)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // Both HVAC_HEATING equipment should receive the signal
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(5000.0)
        );
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(5000.0)
        );
        // Battery should NOT receive it
        assert_eq!(equipment[2].telemetry().get(tk::LAST_POWER_KW), None);
    }

    #[test]
    fn dispatch_demand_response_by_end_use_ev_routes_to_ev_equipment() {
        let mut ev = TestEquipment::new(
            "Home EV",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::DEMAND_RESPONSE,
        );
        ev.descriptor.end_use = EndUse::EV;
        let mut battery = TestEquipment::new(
            "Home Battery",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::DEMAND_RESPONSE,
        );
        battery.descriptor.end_use = EndUse::BATTERY;

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::EV),
            signal: ControlSignal::DemandResponse {
                level: DRLevel::Critical,
                duration_s: Some(3600.0),
            },
            priority: PriorityTier::Grid,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(ev), Box::new(battery)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        assert!(warnings.is_empty());
        // EV should have received the DR signal (Critical = 3)
        assert_eq!(
            equipment[0].telemetry().get("last_dr_level"),
            Some(DRLevel::Critical as u8 as f64)
        );
        // Battery should NOT have received it
        assert_eq!(equipment[1].telemetry().get("last_dr_level"), None);
    }

    // -----------------------------------------------------------------------
    // Dispatch: cross-variant priority inversion prevention
    // -----------------------------------------------------------------------

    #[test]
    fn by_end_use_expanded_to_by_name_detects_cross_pass_priority_inversion() {
        // Regression: T-0181 — ByEndUse targets must expand to ByName so that
        // seen_targets entries are homogeneous and a lower-priority ByName
        // signal in a later pass is correctly rejected when a higher-priority
        // ByEndUse signal was applied to the same equipment in an earlier pass.
        let mut eq = TestEquipment::new("Battery #1", ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.end_use = EndUse::BATTERY;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        let mut warnings = WarningLog::new();

        // Begin the step (reset cross-pass ledger).
        dispatcher.begin_step();

        // Pass 1: Safety-tier signal targeting ByEndUse(BATTERY)
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Safety,
        });
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, _, _, _| {},
            )
            .expect("the dispatch pass succeeds");
        // Pass 1: Safety setpoint applied.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
        assert!(warnings.is_empty());

        // Pass 2: Schedule-tier signal targeting the same battery by name.
        // This MUST be rejected because Safety > Schedule.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery #1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        let mut skipped = false;
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, _, _, s| {
                    if s {
                        skipped = true;
                    }
                },
            )
            .expect("the dispatch pass succeeds");
        assert!(
            skipped,
            "Schedule signal should be skipped — higher-priority Safety signal already applied"
        );
        // The Safety setpoint must still be in effect.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0),
            "Safety setpoint must survive lower-priority overwrite"
        );
    }

    #[test]
    fn by_end_use_and_by_name_same_equipment_conflict_in_single_pass() {
        // Two Schedule-tier signals for the same equipment — one by end-use,
        // one by name — are correctly detected as conflicting through ByEndUse
        // expansion, and last-queued wins.
        let mut eq = TestEquipment::new("Battery #1", ControlCapabilities::POWER_SETPOINT);
        eq.descriptor.end_use = EndUse::BATTERY;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];
        let mut warnings = WarningLog::new();

        // Queue by end-use first, then by name. Both Schedule-tier.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery #1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 8000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut delivered_count = 0;
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, d, _, _| {
                    if d {
                        delivered_count += 1;
                    }
                },
            )
            .expect("the dispatch pass succeeds");
        assert!(warnings.is_empty());
        // Both signals should be "delivered" (the ByEndUse one applies, then
        // the ByName one overwrites). Last-write-wins: 8.0 is the final value.
        assert_eq!(delivered_count, 2);
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(8000.0),
            "last-queued ByName signal must overwrite ByEndUse signal at same tier"
        );
    }

    #[test]
    fn by_end_use_expansion_only_affects_matching_equipment() {
        // Two batteries, one targeted by end-use. Only the matching one gets
        // the signal. The other is untouched and does not appear in seen_targets.
        let mut battery1 = TestEquipment::new("Battery #1", ControlCapabilities::POWER_SETPOINT);
        battery1.descriptor.end_use = EndUse::BATTERY;
        let mut battery2 = TestEquipment::new("Battery #2", ControlCapabilities::POWER_SETPOINT);
        battery2.descriptor.end_use = EndUse::BATTERY;
        let mut ev = TestEquipment::new("Home EV", ControlCapabilities::POWER_SETPOINT);
        ev.descriptor.end_use = EndUse::EV;

        let mut dispatcher = ControlDispatcher::default();
        let mut equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(battery1), Box::new(battery2), Box::new(ev)];
        let mut warnings = WarningLog::new();

        dispatcher.begin_step();

        // Pass 1: Safety signal to all batteries via ByEndUse.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 10000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Safety,
        });
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, _, _, _| {},
            )
            .expect("the dispatch pass succeeds");

        // Both batteries got the signal.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
        // EV was not affected.
        assert_eq!(equipment[2].telemetry().get(tk::LAST_POWER_KW), None);

        // Pass 2: Schedule signal to Battery #1 by name. Should be blocked
        // because Safety already targeted it via ByEndUse expansion.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery #1")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 1000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        let mut skipped = false;
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, _, _, s| {
                    if s {
                        skipped = true;
                    }
                },
            )
            .expect("the dispatch pass succeeds");
        assert!(
            skipped,
            "Schedule signal for Battery #1 must be skipped — Safety already applied"
        );

        // Battery #1 still has Safety value.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
        // Battery #2 still has Safety value.
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );

        // Pass 3: Schedule signal to Battery #2 by name. Also blocked.
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Battery #2")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 2000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });
        let mut skipped = false;
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, _, _, s| {
                    if s {
                        skipped = true;
                    }
                },
            )
            .expect("the dispatch pass succeeds");
        assert!(
            skipped,
            "Schedule signal for Battery #2 must also be skipped"
        );

        // Both batteries still at Safety value.
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(10000.0)
        );
    }

    // -----------------------------------------------------------------------
    // Dispatch wiring: queues are drained each dispatch (no carryover)
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_queues_drained_no_carryover_between_steps() {
        let eq = TestEquipment::new("Heater", ControlCapabilities::POWER_SETPOINT);

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("Heater")),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 5000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];

        // First dispatch
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");
        assert_eq!(
            equipment[0].telemetry().get(tk::LAST_POWER_KW),
            Some(5000.0)
        );

        // Second dispatch with nothing queued -- queues should be empty
        let mut delivered_count = 0u32;
        dispatcher.begin_step();
        dispatcher
            .drain_tiers(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
                |_, delivered, _, _| {
                    if delivered {
                        delivered_count += 1;
                    }
                },
            )
            .expect("the dispatch pass succeeds");
        assert_eq!(
            delivered_count, 0,
            "no signals should be delivered on second dispatch"
        );
    }

    // -----------------------------------------------------------------------
    // Solver feedback: collect→decide→dispatch→equipment full round-trip
    // with signal count verification
    // -----------------------------------------------------------------------

    #[test]
    fn solver_feedback_signal_count_matches_ideal_equipment_count() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        // 2 ideal + 1 non-ideal = expect exactly 2 signals
        let ideal1 = TestIdealEquipment::new("HVAC_1", ZoneId(1), 20.0);
        let ideal2 = TestIdealEquipment::new("HVAC_2", ZoneId(2), 22.0);
        let battery = TestEquipment::new("Battery", ControlCapabilities::POWER_SETPOINT);

        let equipment: Vec<Box<dyn Equipment>> =
            vec![Box::new(ideal1), Box::new(ideal2), Box::new(battery)];

        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));
        actor.collect_and_solve_test(
            &equipment,
            |zone, _target_c| {
                if zone == ZoneId(1) { 3000.0 } else { -2000.0 }
            },
        );

        let env = crate::actor::testing::test_env().build();
        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);

        assert_eq!(requests.len(), 2, "exactly 2 ideal equipment → 2 signals");
        // Verify correct zone→capacity mapping
        match &requests[0].signal {
            ControlSignal::IdealCapacity { capacity_w, .. } => {
                assert!((capacity_w - 3000.0).abs() < 1e-9, "zone 1 → 3000W");
            }
            _ => panic!("expected IdealCapacity"),
        }
        match &requests[1].signal {
            ControlSignal::IdealCapacity { capacity_w, .. } => {
                assert!((capacity_w - (-2000.0)).abs() < 1e-9, "zone 2 → -2000W");
            }
            _ => panic!("expected IdealCapacity"),
        }
    }

    // -----------------------------------------------------------------------
    // Full pipeline: actor→dispatch→equipment with IdealCapacity + override
    // -----------------------------------------------------------------------

    #[test]
    fn solver_feedback_signal_overridden_by_higher_priority_actor() {
        use crate::Actor;
        use crate::actors::SolverFeedbackActor;

        let mut eq = TestIdealEquipment::new("HVAC", ZoneId(1), 20.0);
        let env = crate::actor::testing::test_env().build();
        eq.init(&EquipmentConfig::default(), &env).ok();

        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq)];

        // Step 1: SolverFeedback emits IdealCapacity at Schedule priority
        let mut actor = SolverFeedbackActor::new();
        actor.set_dispatch_targets(compute_equipment_dispatch_targets(&equipment_refs(
            &equipment,
        )));
        actor.collect_and_solve_test(&equipment, |_, _| 5000.0);

        let mut requests = Vec::new();
        actor.decide(&env, &mut requests);
        assert_eq!(requests.len(), 1);

        // Step 2: User actor emits override at Grid priority (e.g., DR curtailment)
        requests.push(DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("HVAC")),
            signal: ControlSignal::IdealCapacity {
                capacity_w: 0.0,
                degraded: false,
            },
            priority: PriorityTier::Grid,
        });

        // Step 3: Queue both and dispatch
        let mut dispatcher = ControlDispatcher::default();
        for req in requests {
            dispatcher.queue(req);
        }
        let mut warnings = WarningLog::new();
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        // Grid priority (0W) should overwrite Schedule priority (5000W)
        assert!(warnings.is_empty());
        assert!(
            (equipment[0]
                .telemetry()
                .get(tk::IDEAL_CAPACITY_W)
                .unwrap_or(999.0)
                - 0.0)
                .abs()
                < 1e-9,
            "Grid priority override should zero out the ideal capacity"
        );
    }

    // -----------------------------------------------------------------------
    // Dispatcher correctly handles equipment apply_control errors
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_continues_after_one_equipment_rejects_signal() {
        // eq1 has no capabilities (rejects all), eq2 accepts PowerSetpoint
        let eq1 = TestEquipment::new("NoCapEq", ControlCapabilities::empty());
        let mut eq2 = TestEquipment::new("CapEq", ControlCapabilities::POWER_SETPOINT);
        eq2.descriptor.end_use = EndUse::OTHER;
        // Both have same end_use (OTHER) from TestEquipment default

        let mut dispatcher = ControlDispatcher::default();
        dispatcher.queue(DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::OTHER),
            signal: ControlSignal::PowerSetpoint {
                active_power_w: 7000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            priority: PriorityTier::Schedule,
        });

        let mut warnings = WarningLog::new();
        let mut equipment: Vec<Box<dyn Equipment>> = vec![Box::new(eq1), Box::new(eq2)];
        dispatcher
            .dispatch_into(
                &mut equipment,
                &mut warnings,
                &mut RejectionGate::new(0, None),
            )
            .expect("the dispatch pass succeeds");

        // eq1 should generate a warning but eq2 should still receive the signal
        assert_eq!(warnings.len(), 1, "one warning for rejected signal");
        assert!(warnings[0].message.contains("control apply failed"));
        assert_eq!(
            equipment[1].telemetry().get(tk::LAST_POWER_KW),
            Some(7000.0),
            "second equipment should still receive signal despite first rejecting"
        );
    }

    // ---------------------------------------------------------------
    // SeedableTestEquipment -- TestEquipment + optional ActorSeed
    // ---------------------------------------------------------------

    struct SeedableTestEquipment {
        inner: TestEquipment,
        seed: Option<ActorSeed>,
    }

    impl SeedableTestEquipment {
        fn new(name: &str, seed: Option<ActorSeed>) -> Self {
            Self {
                inner: TestEquipment::new(name, ControlCapabilities::POWER_SETPOINT),
                seed,
            }
        }
    }

    impl Equipment for SeedableTestEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            self.inner.descriptor()
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }
        fn rename(&mut self, name: String) {
            self.inner.rename(name);
        }
        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.inner.set_equipment_id(id)
        }
        fn ports(&self) -> &[PortDeclaration] {
            self.inner.ports()
        }
        fn init(
            &mut self,
            config: &EquipmentConfig,
            env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.inner.init(config, env)
        }
        fn update_control(&mut self, env: &hares_types::EnvironmentState) -> OperatingMode {
            self.inner.update_control(env)
        }
        fn step(
            &mut self,
            env: &hares_types::EnvironmentState,
            dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.inner.step(env, dt, ports)
        }
        fn telemetry(&self) -> &Telemetry {
            self.inner.telemetry()
        }
        fn core_output(&self) -> &CoreOutput {
            self.inner.core_output()
        }
        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            self.inner.save_state().map_err(|e| {
                hares_types::HaresError::Equipment(format!("delegate save_state: {e}"))
            })
        }
        fn load_state(&mut self, state: &[u8]) -> std::result::Result<(), hares_types::HaresError> {
            self.inner.load_state(state)
        }
        fn apply_signal(
            &mut self,
            signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            self.inner.apply_signal(signal)
        }
        fn actor_seed(&self) -> Option<ActorSeed> {
            self.seed.clone()
        }
        fn pack_preconditioning(&self) -> Option<hares_equipment::PackPreconditioning> {
            match &self.seed {
                Some(ActorSeed::Ev {
                    pack_preconditioning,
                    ..
                }) => *pack_preconditioning,
                _ => None,
            }
        }
    }

    // Minimal actor for testing ordering and idempotency.
    struct StubActor {
        name: String,
    }
    impl crate::Actor for StubActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
    }

    // Actor with checkpointable mutable state, published as telemetry so a
    // checkpoint round-trip can be asserted through the dwelling's public
    // `telemetry()` surface rather than by reaching into the actor.
    struct StatefulStubActor {
        name: String,
        counter: u32,
        telemetry: Telemetry,
    }
    impl StatefulStubActor {
        /// The declared telemetry: the checkpointed counter.
        pub const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::step_count(
            "counter",
            "The checkpointed counter's value",
        )];

        fn new(name: &str, counter: u32) -> Self {
            let telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
            let mut telemetry = telemetry;
            telemetry.set("counter", counter as f64);
            Self {
                name: name.to_string(),
                counter,
                telemetry,
            }
        }
    }
    impl crate::Actor for StatefulStubActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            Self::OUTPUT_VARIABLES
        }
        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            postcard::to_allocvec(&self.counter)
                .map_err(|e| HaresError::Io(format!("StatefulStubActor save_state: {e}")))
        }
        fn load_state(&mut self, data: &[u8]) -> std::result::Result<(), HaresError> {
            if data.is_empty() {
                return Ok(());
            }
            self.counter = postcard::from_bytes(data)
                .map_err(|e| HaresError::Io(format!("StatefulStubActor load_state: {e}")))?;
            self.telemetry.insert("counter", self.counter as f64);
            Ok(())
        }
    }

    // Actor that always reports unhealthy, used to verify that the dwelling
    // health check catches actor errors after decide().
    struct UnhealthyStubActor {
        name: String,
    }
    impl crate::Actor for UnhealthyStubActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn healthy(&self) -> bool {
            false
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
    }

    // The panic relies on the actor-health invariant, which is gated the
    // same way as the check itself in run_timestep.
    #[cfg(test)]
    #[test]
    fn run_timestep_panics_on_unhealthy_actor() {
        let (_dir, toml_path) = temp_toml("unhealthy_actor");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        let unhealthy = UnhealthyStubActor {
            name: "UnhealthyActor".to_string(),
        };
        dwelling.add_actor(Box::new(unhealthy)).unwrap();

        // The dwelling debug_assert should fire because the actor reports
        // unhealthy after decide(). In debug builds (tests), this panics.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dwelling.run_timestep(false).unwrap();
        }));
        assert!(
            result.is_err(),
            "run_timestep should panic when an actor is unhealthy"
        );
    }

    // ---------------------------------------------------------------
    // auto_register tests
    // ---------------------------------------------------------------

    /// `build_actors_from_seeds` with no equipment ids, 24 steps per day,
    /// a tariff exactly when a price schedule is given, no rebuilt drivers,
    /// and EV driver streams starting at the first.
    fn built_in_actors(
        equipment: &[Box<dyn Equipment>],
        existing: &[Box<dyn Actor>],
        price_schedule: Option<Arc<[f64]>>,
        rng: &ChaCha8Rng,
    ) -> Vec<Box<dyn Actor>> {
        let existing: Vec<&dyn Actor> = existing.iter().map(AsRef::as_ref).collect();
        build_actors_from_seeds(
            equipment,
            &existing,
            ActorPricing {
                has_tariff: price_schedule.is_some(),
                price_schedule,
                steps_per_day: 24,
            },
            &HashMap::new(),
            &mut ActorSeedState {
                rng,
                next_stream: 0,
                rebuilt: &[],
            },
        )
        .expect("build the built-in actors")
    }

    #[test]
    fn auto_register_bms_actor() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery1",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.15,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: hares_types::GridExportRule::Unrestricted,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                min_dwell_steps: 0,
            }),
        ));

        let actors = built_in_actors(
            &[eq],
            &[],
            Some(Arc::from(vec![0.10; 24])),
            &derive_dwelling_rng(0, 0),
        );
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name(), "BatteryManagementActor:Battery1");
    }

    #[test]
    fn auto_register_ev_actor() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Nightly {
                    off_peak_start_hour: 23.0,
                    off_peak_end_hour: 6.0,
                    target_soc: 0.9,
                },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));

        let actors = built_in_actors(
            &[eq],
            &[],
            Some(Arc::from(vec![0.10; 24])),
            &derive_dwelling_rng(0, 0),
        );
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name(), "EvDriver:EV1");
    }

    /// The dwelling's built-in driver receives the EV's pack-preconditioning
    /// capability from `ActorSeed::Ev`: a cold, derated pack on a connected,
    /// energized home session is estimated by the supply-aware two-term hours,
    /// not the ambient fallback the same seed produces without the capability.
    /// This runs the real composition path (`build_actors_from_seeds`), so
    /// dropping the `with_pack_preconditioning` wiring fails it.
    #[test]
    fn built_in_ev_driver_receives_and_retains_seed_pack_preconditioning() {
        let capability = hares_equipment::PackPreconditioning {
            heater_power_w: 5000.0,
            pack_thermal_mass_j_per_k: 480_000.0,
            pack_ua_w_per_k: 15.7,
            heater_threshold_c: 5.0,
            charge_derate_at_threshold: 0.5,
            charging_efficiency: 0.9,
        };
        let seed = |pack_preconditioning| ActorSeed::Ev {
            strategy: ChargingStrategy::Immediate { target_soc: 1.0 },
            plug_in_policy: hares_types::PlugInPolicy::Always,
            capacity_j: 60.0 * 3.6e6,
            max_charge_w: 7200.0,
            fuel_economy_j_per_m: 626.6045505724814,
            pack_preconditioning,
        };
        let eq_with: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(seed(Some(capability))),
        ));
        let eq_without: Box<dyn Equipment> =
            Box::new(SeedableTestEquipment::new("EV2", Some(seed(None))));

        let mut id_by_name = HashMap::new();
        id_by_name.insert("EV1".to_string(), EquipmentId(7));
        id_by_name.insert("EV2".to_string(), EquipmentId(8));

        let rng = derive_dwelling_rng(0, 0);
        let mut actors = build_actors_from_seeds(
            &[eq_with, eq_without],
            &[],
            ActorPricing {
                has_tariff: false,
                price_schedule: None,
                steps_per_day: 24,
            },
            &id_by_name,
            &mut ActorSeedState {
                rng: &rng,
                next_stream: 0,
                rebuilt: &[],
            },
        )
        .expect("build the built-in actors");
        assert_eq!(actors.len(), 2);

        // A cold, derated, connected home session with a 0.2 -> 1.0 gap.
        let mut env = crate::actor::testing::TestEnvBuilder::new()
            .outdoor_temp(-20.0)
            .build();
        let mut telemetry = hares_types::Telemetry::new();
        telemetry.insert(hares_types::telemetry_keys::CHARGE_DERATE, 0.0);
        telemetry.insert(hares_types::telemetry_keys::BATTERY_TEMP_C, -20.0);
        for name in ["EV1", "EV2"] {
            env.equipment_telemetry
                .insert(name.to_string(), telemetry.clone());
        }
        for id in [EquipmentId(7), EquipmentId(8)] {
            env.equipment_core.insert(
                id,
                CoreOutput {
                    state: hares_types::CoreState {
                        soc: Some(hares_types::Soc::try_from(0.2).expect("valid test soc")),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }

        let mut out = Vec::new();
        for actor in actors.iter_mut() {
            out.clear();
            actor.decide(&env, &mut out);
        }
        let needed = |actor: &dyn crate::Actor| {
            actor
                .telemetry()
                .expect("driver telemetry")
                .get("needed_charge_hours")
                .expect("needed_charge_hours key")
        };
        let with = needed(actors[0].as_ref());
        let without = needed(actors[1].as_ref());
        assert!(
            with.is_finite() && without.is_finite(),
            "both drivers publish a finite telemetry encoding, got with={with}, \
             without={without}"
        );
        assert!(
            (with - without).abs() > 0.5,
            "the preconditioned driver must report a different estimate from the ambient \
             fallback; got with={with}, without={without} (the capability did not reach the \
             live actor)"
        );

        // A tariff rebuild constructs a fresh driver from the live seed and
        // then takes over the predecessor's state. The nameplate capability
        // belongs to the fresh construction, not the checkpointed state.
        let eq_with: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(seed(Some(capability))),
        ));
        let predecessors = [actors[0].as_ref()];
        let mut rebuilt = build_actors_from_seeds(
            &[eq_with],
            &[],
            ActorPricing {
                has_tariff: true,
                price_schedule: Some(Arc::from(vec![0.10; 24])),
                steps_per_day: 24,
            },
            &id_by_name,
            &mut ActorSeedState {
                rng: &rng,
                next_stream: 0,
                rebuilt: &predecessors,
            },
        )
        .expect("rebuild the built-in driver");
        assert_eq!(rebuilt.len(), 1);
        rebuilt[0].decide(&env, &mut out);
        assert_eq!(
            needed(rebuilt[0].as_ref()).to_bits(),
            with.to_bits(),
            "the rebuilt driver must retain the live equipment's capability"
        );
    }

    /// Cold, connected, energized home environment for verifying whether an
    /// EV driver uses the bounded supply-aware preconditioning estimate or
    /// falls back to the instantaneous `1/derate` bound. A small positive
    /// derate (0.001) makes the instantaneous bound exceed 5000 h while the
    /// supply-aware preconditioning estimate stays under 24 h.
    fn cold_derated_ev_env(ev_name: &str, ev_id: EquipmentId, derate: f64) -> EnvironmentState {
        let mut env = crate::actor::testing::TestEnvBuilder::new()
            .outdoor_temp(-20.0)
            .build();
        let mut telemetry = hares_types::Telemetry::new();
        telemetry.insert(hares_types::telemetry_keys::CHARGE_DERATE, derate);
        telemetry.insert(hares_types::telemetry_keys::BATTERY_TEMP_C, -20.0);
        telemetry.insert(hares_types::telemetry_keys::CONNECTION_STATE, 0.0);
        env.equipment_telemetry
            .insert(ev_name.to_string(), telemetry);
        env.equipment_core.insert(
            ev_id,
            CoreOutput {
                state: hares_types::CoreState {
                    soc: Some(hares_types::Soc::try_from(0.2).expect("valid test soc")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        env
    }

    fn decide_needed_charge_hours(
        dwelling: &mut Dwelling,
        actor_name: &str,
        env: &EnvironmentState,
    ) -> f64 {
        let actor = dwelling
            .actors
            .iter_mut()
            .find(|a| a.name() == actor_name)
            .unwrap_or_else(|| panic!("actor '{actor_name}' not found"));
        let mut out = Vec::new();
        actor.decide(env, &mut out);
        actor
            .telemetry()
            .expect("driver telemetry")
            .get("needed_charge_hours")
            .expect("needed_charge_hours key")
    }

    /// An `"EvDriver"` created through `ActorRegistry` and registered via
    /// `Dwelling::add_actor_by_name` receives a Manual EV's
    /// `PackPreconditioning` capability when `resolve_equipment` runs. Live
    /// charging-curve LUT changes refresh that metadata: attaching a LUT
    /// selects the conservative instantaneous bound and clearing it restores
    /// the bounded supply-aware estimate.
    #[test]
    fn manual_ev_registry_driver_tracks_pack_preconditioning_lut_changes() {
        let (_dir, toml_path) = temp_toml("manual_registry_ev_driver_preconditioning");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        let manual = driven_ev_with_driver_mode("EV1", &dwelling.latest_env, Some("Manual"));
        dwelling.add_equipment(manual).expect("add Manual EV");

        let registry = crate::ActorRegistry::new();
        let config = crate::ActorConfig::new("RegistryDriver", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(7.0));
        dwelling
            .add_actor_by_name(&registry, config)
            .expect("register EvDriver via ActorRegistry");

        let ev_id = dwelling.equipment_id_by_name["EV1"];
        let env = cold_derated_ev_env("EV1", ev_id, 0.001);
        let registry_hours = decide_needed_charge_hours(&mut dwelling, "RegistryDriver", &env);
        assert!(
            registry_hours.is_finite() && registry_hours > 0.0 && registry_hours < 24.0,
            "a Manual EV's registry driver must compute bounded supply-aware preconditioning \
             hours (< 24 h), not the 1/derate blow-up; got {registry_hours}"
        );

        let lut = RegularGridInterpolator::new(
            vec![vec![0.0, 1.0], vec![-20.0, 25.0], vec![0.5], vec![1.0]],
            vec![0.1f32, 0.1, 0.1, 0.1],
            hares_equipment::ndinterp::ExtrapolationStrategy::Clamp,
        )
        .expect("build low-cap charging curve LUT");
        dwelling
            .set_ev_charging_curve_lut("EV1", lut)
            .expect("attach charging curve LUT");
        let lut_hours = decide_needed_charge_hours(&mut dwelling, "RegistryDriver", &env);
        assert!(
            lut_hours > 5000.0,
            "attaching a LUT must disable the linear-ramp shortcut, got {lut_hours}"
        );

        dwelling
            .clear_ev_charging_curve_lut("EV1")
            .expect("clear charging curve LUT");
        let cleared_hours = decide_needed_charge_hours(&mut dwelling, "RegistryDriver", &env);
        assert!(
            cleared_hours.is_finite() && cleared_hours > 0.0 && cleared_hours < 24.0,
            "clearing the LUT must restore bounded supply-aware preconditioning, got \
             {cleared_hours}"
        );
    }

    /// A `Manual` EV assembles with no built-in `EvDriver` actor, while an
    /// `Auto` EV in the same dwelling still gets one. This is the end-to-end
    /// wiring from the config-backed mode through `Ev::actor_seed` to the
    /// dwelling's actor roster: a Rust caller can assemble a `Manual` EV and
    /// drive it entirely from external control signals.
    #[test]
    fn manual_ev_assembles_without_a_built_in_driver_actor() {
        let (_dir, toml_path) = temp_toml("manual_ev_no_built_in_driver");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        add_driven_ev(&mut dwelling, "EV_AUTO");
        assert!(
            dwelling
                .actors
                .iter()
                .any(|actor| actor.name() == "EvDriver:EV_AUTO"),
            "an Auto EV must register its built-in driver"
        );

        let manual = driven_ev_with_driver_mode("EV_MANUAL", &dwelling.latest_env, Some("Manual"));
        dwelling.add_equipment(manual).expect("add the Manual EV");
        assert!(
            !dwelling
                .actors
                .iter()
                .any(|actor| actor.name() == "EvDriver:EV_MANUAL"),
            "a Manual EV must assemble with no built-in driver actor"
        );
    }

    /// A LUT-equipped EV bypasses the linear BMS temperature ramp, so its
    /// drivers must NOT use the linear-ramp `PackPreconditioning` shortcut
    /// (which would under-predict charge time when the LUT caps power below
    /// the linear threshold ramp). Covers both construction-time LUTs and
    /// runtime `set_*_lut` / `clear_*_lut` mutations.
    #[test]
    fn lut_equipped_ev_disables_preconditioning_shortcut_and_clear_restores_it() {
        let low_cap_lut = || {
            RegularGridInterpolator::new(
                vec![vec![0.0, 1.0], vec![-20.0, 25.0], vec![0.5], vec![1.0]],
                vec![0.1f32, 0.1, 0.1, 0.1],
                hares_equipment::ndinterp::ExtrapolationStrategy::Clamp,
            )
            .expect("build low-cap charging curve LUT")
        };

        let (_dir, toml_path) = temp_toml("lut_ev_preconditioning");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        // (a) Construction-time LUT-equipped EV.
        let mut ev_lut = driven_ev("EV_LUT", &dwelling.latest_env);
        ev_lut
            .set_charging_curve_lut(Some(low_cap_lut()))
            .expect("attach LUT before registration");
        dwelling.add_equipment(ev_lut).expect("add LUT-equipped EV");

        let registry = crate::ActorRegistry::new();
        dwelling
            .add_actor_by_name(
                &registry,
                crate::ActorConfig::new("LutRegistryDriver", "EvDriver")
                    .with_param("target", ConfigValue::Text("EV_LUT".into()))
                    .with_param("seed", ConfigValue::Float(11.0)),
            )
            .expect("register EvDriver for LUT-equipped EV");

        let lut_id = dwelling.equipment_id_by_name["EV_LUT"];
        let lut_env = cold_derated_ev_env("EV_LUT", lut_id, 0.001);
        for actor_name in ["EvDriver:EV_LUT", "LutRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &lut_env);
            assert!(
                hours > 5000.0,
                "{actor_name}: construction-time LUT must disable the linear-ramp \
                 preconditioning shortcut and stay on the conservative instantaneous bound \
                 (> 5000 h at derate=0.001), got {hours}"
            );
        }

        // (b) Runtime LUT injection and clearing on a non-LUT EV.
        add_driven_ev(&mut dwelling, "EV_DYN");
        dwelling
            .add_actor_by_name(
                &registry,
                crate::ActorConfig::new("DynRegistryDriver", "EvDriver")
                    .with_param("target", ConfigValue::Text("EV_DYN".into()))
                    .with_param("seed", ConfigValue::Float(13.0)),
            )
            .expect("register EvDriver for dynamic EV");

        let dyn_id = dwelling.equipment_id_by_name["EV_DYN"];
        let dyn_env = cold_derated_ev_env("EV_DYN", dyn_id, 0.001);

        // Initially no LUT: both built-in and registry drivers use bounded preconditioning.
        for actor_name in ["EvDriver:EV_DYN", "DynRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &dyn_env);
            assert!(
                hours < 24.0,
                "{actor_name}: non-LUT EV must use bounded preconditioning (< 24 h), got {hours}"
            );
        }

        // Inject via set_ev_charging_curve_lut -> disables shortcut.
        dwelling
            .set_ev_charging_curve_lut("EV_DYN", low_cap_lut())
            .expect("set_ev_charging_curve_lut");
        for actor_name in ["EvDriver:EV_DYN", "DynRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &dyn_env);
            assert!(
                hours > 5000.0,
                "{actor_name}: set_ev_charging_curve_lut must disable preconditioning shortcut, \
                 got {hours}"
            );
        }

        // Clear via clear_ev_charging_curve_lut -> restores shortcut.
        dwelling
            .clear_ev_charging_curve_lut("EV_DYN")
            .expect("clear_ev_charging_curve_lut");
        for actor_name in ["EvDriver:EV_DYN", "DynRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &dyn_env);
            assert!(
                hours < 24.0,
                "{actor_name}: clear_ev_charging_curve_lut must restore bounded preconditioning, \
                 got {hours}"
            );
        }

        // Inject via set_battery_lut(ChargingCurve) -> disables shortcut.
        dwelling
            .set_battery_lut(
                "EV_DYN",
                BatteryLutType::ChargingCurve,
                BatteryLutData::ChargingCurve(Box::new(low_cap_lut())),
            )
            .expect("set_battery_lut(ChargingCurve)");
        for actor_name in ["EvDriver:EV_DYN", "DynRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &dyn_env);
            assert!(
                hours > 5000.0,
                "{actor_name}: set_battery_lut(ChargingCurve) must disable preconditioning \
                 shortcut, got {hours}"
            );
        }

        // Clear via clear_battery_lut(ChargingCurve) -> restores shortcut.
        dwelling
            .clear_battery_lut("EV_DYN", BatteryLutType::ChargingCurve)
            .expect("clear_battery_lut(ChargingCurve)");
        for actor_name in ["EvDriver:EV_DYN", "DynRegistryDriver"] {
            let hours = decide_needed_charge_hours(&mut dwelling, actor_name, &dyn_env);
            assert!(
                hours < 24.0,
                "{actor_name}: clear_battery_lut(ChargingCurve) must restore bounded \
                 preconditioning, got {hours}"
            );
        }
    }

    #[test]
    fn manual_mode_no_bms_actor() {
        // Equipment with no ActorSeed (simulates BmsMode::Manual)
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new("Battery1", None));

        let actors = built_in_actors(&[eq], &[], None, &derive_dwelling_rng(0, 0));
        assert!(actors.is_empty());
    }

    #[test]
    fn add_actor_rejects_duplicate_names() {
        // Two same-named actors would both dispatch every step — mirroring
        // add_equipment's duplicate guard, the second registration is a loud
        // error, not a silent double-driver.
        let (_dir, toml_path) = temp_toml("dup_actor");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        dwelling
            .add_actor(Box::new(StubActor {
                name: "MyActor".to_string(),
            }))
            .unwrap();
        let err = dwelling
            .add_actor(Box::new(StubActor {
                name: "MyActor".to_string(),
            }))
            .expect_err("duplicate actor name must be rejected");
        assert!(
            format!("{err:?}").contains("MyActor"),
            "error must name the duplicate, got {err:?}"
        );
    }

    #[test]
    fn auto_register_ev_idempotent() {
        // An actor already named EvDriver:<equipment> (e.g. one attached
        // manually via add_ev_with_driver) must suppress the built-in, so a
        // later auto_register_actors re-run (set_tariff) cannot attach a
        // second, competing driver to the same EV.
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Immediate { target_soc: 1.0 },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));

        let existing_actor: Box<dyn crate::Actor> = Box::new(StubActor {
            name: "EvDriver:EV1".to_string(),
        });
        let existing: Vec<Box<dyn crate::Actor>> = vec![existing_actor];

        let actors = built_in_actors(&[eq], &existing, None, &derive_dwelling_rng(0, 0));
        assert!(
            actors.is_empty(),
            "duplicate EvDriver should not be registered"
        );
    }

    #[test]
    fn auto_register_ev_dedup_is_per_equipment() {
        // EV1 already has a driver attached under the canonical name; EV2
        // does not. A re-registration must build only EV2's driver: dedup
        // is keyed on the equipment name, so one EV's existing driver must
        // not suppress another EV's built-in one.
        let seed = || {
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Immediate { target_soc: 1.0 },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            })
        };
        let eq1: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new("EV1", seed()));
        let eq2: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new("EV2", seed()));
        let existing: Vec<Box<dyn crate::Actor>> = vec![Box::new(StubActor {
            name: "EvDriver:EV1".to_string(),
        })];

        let actors = built_in_actors(&[eq1, eq2], &existing, None, &derive_dwelling_rng(0, 0));
        let names: Vec<&str> = actors.iter().map(|a| a.name()).collect();
        assert_eq!(
            names,
            vec!["EvDriver:EV2"],
            "only the EV without an existing driver should get one"
        );
    }

    #[test]
    fn tou_without_tariff_warns_and_falls_back() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery1",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::TimeOfUseOptimization {
                    reserve_soc: 0.2,
                    charge_threshold_percentile: 0.25,
                    discharge_threshold_percentile: 0.75,
                    solar_only_charging: false,
                    price_deadband: 0.0,
                    min_duration_steps: None,
                },
                grid_export_rule: hares_types::GridExportRule::Unrestricted,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                min_dwell_steps: 0,
            }),
        ));

        // No tariff: has_tariff=false, price_schedule=None
        let actors = built_in_actors(&[eq], &[], None, &derive_dwelling_rng(0, 0));
        // Should still register an actor (with fallback to SelfConsumption)
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name(), "BatteryManagementActor:Battery1");
    }

    #[test]
    fn tou_aware_ev_without_tariff_warns() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::TouAware {
                    target_soc: 0.9,
                    departure_schedule: vec![],
                    charge_buffer_hours: 2.0,
                },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));

        // No tariff: falls back to Immediate
        let actors = built_in_actors(&[eq], &[], None, &derive_dwelling_rng(0, 0));
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name(), "EvDriver:EV1");
    }

    #[test]
    fn actor_order_before_user_actors() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery1",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.15,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: hares_types::GridExportRule::Unrestricted,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                min_dwell_steps: 0,
            }),
        ));

        let user_actor: Box<dyn crate::Actor> = Box::new(StubActor {
            name: "UserActor".to_string(),
        });
        let existing: Vec<Box<dyn crate::Actor>> = vec![user_actor];

        let built_in = built_in_actors(&[eq], &existing, None, &derive_dwelling_rng(0, 0));
        assert_eq!(built_in.len(), 1);
        assert_eq!(built_in[0].name(), "BatteryManagementActor:Battery1");
        // Caller (auto_register_actors) prepends built_in before existing.
        // Verify existing user actor is not among built_in.
        assert!(built_in.iter().all(|a| a.name() != "UserActor"));
    }

    #[test]
    fn auto_register_idempotent() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery1",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.15,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: hares_types::GridExportRule::Unrestricted,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                min_dwell_steps: 0,
            }),
        ));

        // Simulate existing actor with same name
        let existing_actor: Box<dyn crate::Actor> = Box::new(StubActor {
            name: "BatteryManagementActor:Battery1".to_string(),
        });
        let existing: Vec<Box<dyn crate::Actor>> = vec![existing_actor];

        let built_in = built_in_actors(&[eq], &existing, None, &derive_dwelling_rng(0, 0));
        assert!(
            built_in.is_empty(),
            "duplicate actor should not be registered"
        );
    }

    #[test]
    fn auto_register_multiple_batteries() {
        let eq1: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery1",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::SelfConsumption {
                    min_soc: 0.15,
                    max_soc: 0.95,
                    solar_only_charging: false,
                    surplus_deadband_w: 0.0,
                },
                grid_export_rule: hares_types::GridExportRule::Unrestricted,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                min_dwell_steps: 0,
            }),
        ));
        let eq2: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "Battery2",
            Some(ActorSeed::Battery {
                bms_mode: BmsMode::BackupReserve {
                    target_soc: 1.0,
                    charge_from_grid: true,
                    charge_rate_fraction: 0.5,
                    soc_deadband: 0.0,
                },
                grid_export_rule: hares_types::GridExportRule::Disabled,
                max_charge_w: 3000.0,
                max_discharge_w: 3000.0,
                min_dwell_steps: 0,
            }),
        ));

        let actors = built_in_actors(&[eq1, eq2], &[], None, &derive_dwelling_rng(0, 0));
        assert_eq!(actors.len(), 2);
        assert_eq!(actors[0].name(), "BatteryManagementActor:Battery1");
        assert_eq!(actors[1].name(), "BatteryManagementActor:Battery2");
    }

    #[test]
    fn auto_register_multiple_evs() {
        let eq1: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Nightly {
                    off_peak_start_hour: 23.0,
                    off_peak_end_hour: 6.0,
                    target_soc: 0.9,
                },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));
        let eq2: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV2",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::LowSoc {
                    threshold: 0.3,
                    target_soc: 0.8,
                },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 75.0 * 3.6e6,
                max_charge_w: 11_500.0,
                fuel_economy_j_per_m: 727.4055060172144,
                pack_preconditioning: None,
            }),
        ));

        let actors = built_in_actors(&[eq1, eq2], &[], None, &derive_dwelling_rng(0, 0));
        assert_eq!(actors.len(), 2);
        assert_eq!(actors[0].name(), "EvDriver:EV1");
        assert_eq!(actors[1].name(), "EvDriver:EV2");
    }

    #[test]
    fn v2g_without_tariff_falls_back_to_immediate() {
        let eq: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV1",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::V2G {
                    min_soc: 0.3,
                    max_export_w: 5000.0,
                    price_threshold: 0.15,
                },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));

        let actors = built_in_actors(&[eq], &[], None, &derive_dwelling_rng(0, 0));
        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].name(), "EvDriver:EV1");
    }

    #[test]
    fn ev_driver_similar_names_get_unique_rng_streams() {
        let eq1: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV_001",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Immediate { target_soc: 0.9 },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));
        let eq2: Box<dyn Equipment> = Box::new(SeedableTestEquipment::new(
            "EV_002",
            Some(ActorSeed::Ev {
                strategy: ChargingStrategy::Immediate { target_soc: 0.9 },
                plug_in_policy: hares_types::PlugInPolicy::Always,
                capacity_j: 60.0 * 3.6e6,
                max_charge_w: 7600.0,
                fuel_economy_j_per_m: 626.6045505724814,
                pack_preconditioning: None,
            }),
        ));

        let actors = built_in_actors(&[eq1, eq2], &[], None, &derive_dwelling_rng(42, 1));
        assert_eq!(actors.len(), 2);
        assert_eq!(actors[0].name(), "EvDriver:EV_001");
        assert_eq!(actors[1].name(), "EvDriver:EV_002");

        let pair0 = actors[0]
            .rng_pair()
            .expect("EvDriverActor must report its RNG pair");
        let pair1 = actors[1]
            .rng_pair()
            .expect("EvDriverActor must report its RNG pair");
        assert_ne!(
            pair0, pair1,
            "EV_001 and EV_002 must receive distinct (seed, stream) pairs, \
             but both actors share the same RNG state"
        );
    }

    #[test]
    #[should_panic(expected = "EV driver RNG stream collision")]
    fn ev_driver_seed_stream_collision_is_detected() {
        let rng = derive_dwelling_rng(42, 1);
        let sub = derive_sub_rng(&rng, RNG_STREAM_EV_DRIVER_BASE);

        let seed = sub.get_seed();
        let stream = sub.get_stream();

        let mut seen: HashMap<([u8; 32], u64), String> = HashMap::new();

        // First insertion — should succeed.
        check_ev_rng_stream_no_collision(&mut seen, seed, stream, "EvDriver:EV_001");

        // Second insertion with identical (seed, stream) — must panic.
        check_ev_rng_stream_no_collision(&mut seen, seed, stream, "EvDriver:EV_002");
    }

    #[test]
    fn ev_driver_seed_stream_collision_check_passes_for_unique_pairs() {
        let rng = derive_dwelling_rng(42, 1);
        let sub_a = derive_sub_rng(&rng, RNG_STREAM_EV_DRIVER_BASE);
        let sub_b = derive_sub_rng(&rng, RNG_STREAM_EV_DRIVER_BASE + 1);

        let mut seen: HashMap<([u8; 32], u64), String> = HashMap::new();

        // Different stream indices — must not panic.
        check_ev_rng_stream_no_collision(
            &mut seen,
            sub_a.get_seed(),
            sub_a.get_stream(),
            "EvDriver:EV_001",
        );
        check_ev_rng_stream_no_collision(
            &mut seen,
            sub_b.get_seed(),
            sub_b.get_stream(),
            "EvDriver:EV_002",
        );
    }

    /// The collision guard's registry half, at the dwelling level: a
    /// registry EV driver whose configured seed equals the run's master
    /// seed and whose dwelling id equals the building id keys its day roll
    /// on `driver_key_material`, byte-identical to the dwelling key, at
    /// the reserved stream nonce the first built-in driver already holds.
    /// The add is rejected with the collision named. Under a declared
    /// scenario the dwelling key's bytes 16..24 hold the scenario id the
    /// key material never carries, so the same configuration does not
    /// collide and the same add succeeds.
    #[test]
    fn registry_ev_driver_on_the_master_seed_and_building_id_is_caught() {
        use crate::actor_registry::{ActorConfig, ActorRegistry};
        use hares_equipment::config::ConfigValue;

        let (_dir, toml_path) = temp_toml("registry_driver_master_seed_collision");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        add_driven_ev(&mut dwelling, "EV1");
        // The built-in driver holds the dwelling key at the reserved base
        // stream: exactly the pair the colliding registry driver derives.
        assert_eq!(
            driver_stream(&dwelling, "EV1"),
            crate::rng::RNG_STREAM_EV_DRIVER_BASE,
            "the first built-in driver rides the reserved base stream"
        );

        let registry = ActorRegistry::new();
        // The configured seed 0 is the TOML's master seed, and the
        // dwelling id 9001 is the TOML's building id: the key material
        // equals the dwelling key byte for byte.
        let mut colliding = ActorConfig::new("Probe", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(0.0));
        colliding.dwelling_id = 9001;
        let err = dwelling
            .add_actor_by_name(&registry, colliding)
            .expect_err("the registry driver on the master seed and building id is caught");
        let msg = err.to_string();
        assert!(
            msg.contains("Probe") && msg.contains("already assigned"),
            "the rejection names the actor and the assignment it clashes with: {msg}"
        );
        // The rejected actor never joined: the roster holds the built-in
        // driver alone.
        assert_eq!(dwelling.actors.len(), 1, "the roster is unchanged");

        // A different configured seed derives a different key: the add
        // succeeds.
        let distinct = ActorConfig::new("Probe", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(7.0));
        dwelling
            .add_actor_by_name(&registry, distinct)
            .expect("a driver keyed on its own seed does not collide");

        // The scenario path is unaffected: bytes 16..24 hold the scenario
        // id, the key material never does, and the pairs differ.
        let (_scenario_dir, scenario_path) = temp_toml("registry_driver_master_seed_scenario");
        let mut scenario_toml = fs::read_to_string(&toml_path).expect("the minimal TOML reads");
        scenario_toml =
            scenario_toml.replacen("master_seed = 0", "master_seed = 0\nscenario_seed = 5", 1);
        fs::write(&scenario_path, scenario_toml).expect("the scenario TOML writes");
        let mut scenario_dwelling =
            Dwelling::from_toml_config(&scenario_path).expect("the scenario dwelling builds");
        add_driven_ev(&mut scenario_dwelling, "EV1");
        let mut same_seed = ActorConfig::new("Probe", "EvDriver")
            .with_param("target", ConfigValue::Text("EV1".into()))
            .with_param("seed", ConfigValue::Float(0.0));
        same_seed.dwelling_id = 9001;
        scenario_dwelling
            .add_actor_by_name(&registry, same_seed)
            .expect("under a declared scenario the key material does not collide");
    }

    #[test]
    fn occupancy_gains_scaled_by_number_of_occupants() {
        use hares_types::DomainUpdate;

        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        // Configure: occupancy column at index 0, scale = 4 occupants.
        dwelling.occupancy_column_idx = Some(0);
        dwelling.occupancy_scale = 4.0;

        // Inject a schedule domain update with occupancy fraction = 0.5.
        dwelling
            .latest_env
            .domains
            .schedule
            .set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: vec![],
                custom_payload: Some(vec![0.5]),
            });

        // Zero thermal ports so we can measure the contribution.
        for thermal in &mut dwelling.ports.thermal {
            thermal.zero();
        }

        dwelling
            .apply_occupancy_gains()
            .expect("apply_occupancy_gains");

        // Expected n_occupants = 0.5 * 4.0 = 2.0
        // Convective sensible = 2.0 × 75.0 × 0.70 = 105.0 W
        // Radiative sensible  = 2.0 × 75.0 × 0.30 = 45.0 W
        // Latent              = 2.0 × 55.0 = 110.0 W
        let expected_sensible = 2.0 * OCCUPANT_SENSIBLE_GAIN_W * OCCUPANT_CONVECTIVE_FRACTION;
        let expected_radiant = 2.0 * OCCUPANT_SENSIBLE_GAIN_W * OCCUPANT_RADIATIVE_FRACTION;
        let expected_latent = 2.0 * OCCUPANT_LATENT_GAIN_W;

        // Occupancy gains must be deposited into the indoor (conditioned)
        // zone ONLY — not broadcast to every zone.
        let indoor_zone = dwelling.thermal_solver.config().indoor_zone_id;

        let indoor_port = dwelling
            .ports
            .thermal
            .iter()
            .find(|t| t.zone == indoor_zone)
            .expect("indoor zone must have a thermal port");

        assert!(
            (indoor_port.sensible_gain_w - expected_sensible).abs() < 1e-9,
            "indoor zone convective sensible gain: expected {expected_sensible}, got {}",
            indoor_port.sensible_gain_w
        );
        assert!(
            (indoor_port.radiant_gain_w - expected_radiant).abs() < 1e-9,
            "indoor zone radiant sensible gain: expected {expected_radiant}, got {}",
            indoor_port.radiant_gain_w
        );
        assert!(
            (indoor_port.latent_gain_w - expected_latent).abs() < 1e-9,
            "indoor zone latent gain: expected {expected_latent}, got {}",
            indoor_port.latent_gain_w
        );

        // Occupancy gains are bucketed under InternalGain category.
        // If the category were changed (e.g. to HvacHeating), the
        // aggregate totals would be correct but the per-category
        // breakdown in the thermal output CSV would be silently wrong.
        assert!(
            (indoor_port.sensible_for_category(ThermalCategory::InternalGain) - expected_sensible)
                .abs()
                < 1e-9,
            "occupancy gain must be categorized as InternalGain convective sensible"
        );
        assert!(
            (indoor_port.radiant_for_category(ThermalCategory::InternalGain) - expected_radiant)
                .abs()
                < 1e-9,
            "occupancy gain must be categorized as InternalGain radiant sensible"
        );
        assert!(
            (indoor_port.latent_for_category(ThermalCategory::InternalGain) - expected_latent)
                .abs()
                < 1e-9,
            "occupancy gain must be categorized as InternalGain latent"
        );

        // Non-indoor zones must receive ZERO occupancy gains.
        for thermal in &dwelling.ports.thermal {
            if thermal.zone == indoor_zone {
                continue;
            }
            assert_eq!(
                thermal.sensible_gain_w, 0.0,
                "non-indoor zone {:?} must not receive convective sensible gain",
                thermal.zone
            );
            assert_eq!(
                thermal.radiant_gain_w, 0.0,
                "non-indoor zone {:?} must not receive radiant gain",
                thermal.zone
            );
            assert_eq!(
                thermal.latent_gain_w, 0.0,
                "non-indoor zone {:?} must not receive latent gain",
                thermal.zone
            );
        }
    }

    /// Verify that calling `apply_occupancy_gains` without a valid schedule domain
    /// payload in `latest_env` panics — the `.expect()` replaces the old silent
    /// `.unwrap_or(0.0)` because construction-time validation guarantees the
    /// schedule domain is always present when `occupancy_column_idx` is `Some`.
    ///
    /// With `occupancy_column_idx = Some(0)` and `occupancy_scale = 3.0`, but
    /// NO `SCHEDULE_DOMAIN_ID` update pushed into `latest_env`, the dwelling
    /// must panic rather than silently computing zero occupants.
    #[test]
    #[should_panic(
        expected = "SCHEDULE_DOMAIN_ID payload absent at step time: construction validated occupancy column exists in schedule"
    )]
    fn absent_schedule_domain_panics_instead_of_silent_zero() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        // Manually override to simulate an Occupancy spec with 3 occupants
        // and a valid schedule column index, but with NO schedule domain
        // update pushed into latest_env.  The `.expect()` in the hot path
        // must fire because construction validation guarantees this scenario
        // should never occur.
        dwelling.occupancy_column_idx = Some(0);
        dwelling.occupancy_scale = 3.0;

        for thermal in &mut dwelling.ports.thermal {
            thermal.zero();
        }

        // This must panic — the schedule domain payload is absent and the
        // `.expect()` replaces the old silent `.unwrap_or(0.0)`.
        let _ = dwelling.apply_occupancy_gains();
    }

    /// Verify that `apply_occupancy_gains` returns `Err` when the indoor
    /// zone accumulator is missing from `ports.thermal` — exercising the
    /// error path through `PortSlots::accumulate()`.
    #[test]
    fn occupancy_gains_errors_on_missing_accumulator() {
        use hares_types::DomainUpdate;

        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        dwelling.occupancy_column_idx = Some(0);
        dwelling.occupancy_scale = 2.0;

        dwelling
            .latest_env
            .domains
            .schedule
            .set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: vec![],
                custom_payload: Some(vec![0.5]),
            });

        let indoor_zone = dwelling.thermal_solver.config().indoor_zone_id;

        // Remove the indoor zone accumulator from ports to force the error path.
        dwelling.ports.thermal.retain(|t| t.zone != indoor_zone);
        assert!(
            !dwelling.ports.thermal.iter().any(|t| t.zone == indoor_zone),
            "indoor zone accumulator must be removed to trigger the error"
        );

        let result = dwelling.apply_occupancy_gains();
        assert!(
            result.is_err(),
            "apply_occupancy_gains must return Err when indoor zone accumulator is missing"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, HaresError::Equipment(_)),
            "error must be HaresError::Equipment, got: {err}"
        );
    }

    /// Verify that construct-time validation REJECTS a dwelling where the
    /// Occupancy spec is present but NO occupancy schedule data source exists
    /// (no CSV column, no HPXML extension fractions, and no default profile).
    ///
    /// This guards against a data integrity error: `inject_schedule_into_specs`
    /// should always generate the occupancy column when any data source is
    /// available, so this error path only triggers when all sources are missing.
    #[test]
    fn occupied_dwelling_no_occupancy_data_source_errors_at_construction() {
        use hares_input::hpxml::building::XmlNode;
        use std::collections::HashMap;

        // Load a fixture with occupants_present = false so the schedule
        // has no occupancy column.
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let toml_str = fs::read_to_string(&base_path).expect("read 600.toml");
        let config: SyntheticTomlConfig = toml::from_str(&toml_str).expect("parse 600.toml");
        assert!(
            !config.schedule.occupants_present,
            "600.toml must have occupants_present = false"
        );

        let mut building =
            build_synthetic_building(&config, None, None, None).expect("build synthetic building");
        let schedule_result = build_synthetic_schedule(&config).expect("build schedule");
        let weather = build_synthetic_weather(&config, &base_path).expect("build weather");

        // Inject BuildingOccupancy / NumberofResidents into the HPXML
        // details so resolve_equipment creates an Occupancy spec.  Without
        // this node the BESTEST 600 building has no Occupancy equipment at
        // all, and the construction path would succeed. That is exactly the happy
        // path that the other tests already cover. The synthetic builder
        // emits the building's BuildingSummary (its BuildingConstruction
        // states NumberofBedrooms), so the occupancy joins that node.
        {
            let n_residents = XmlNode {
                name: "NumberofResidents".to_string(),
                attrs: HashMap::new(),
                text: "3".to_string(),
                children: Vec::new(),
            };
            let building_occupancy = XmlNode {
                name: "BuildingOccupancy".to_string(),
                attrs: HashMap::new(),
                text: String::new(),
                children: vec![n_residents],
            };
            let building_summary = building
                .details_xml
                .children
                .iter_mut()
                .find(|node| node.name == "BuildingSummary")
                .expect("the synthetic builder emits BuildingSummary");
            building_summary.children.push(building_occupancy);
        }

        let sim_config = config.simulation.clone();
        sim_config.validate().expect("valid sim config");

        // Point defaults at a defaults directory whose store loads
        // (the shipped zip, generator-curve and EV-mapping files, the
        // multispeed and water-heating CSVs and the envelope LUT's three
        // CSVs: a store needs them) and whose profiles CSV carries no
        // 'Occupancy' profile, while the Occupancy spec has no HPXML
        // extension fractions (only NumberofResidents): no occupancy
        // source of any kind is available.
        let no_occupancy_defaults = tempfile::tempdir().expect("create temp dir");
        let shipped = shipped_defaults_dir();
        std::fs::create_dir_all(no_occupancy_defaults.path().join("ev"))
            .expect("create the ev defaults dir");
        std::fs::create_dir_all(no_occupancy_defaults.path().join("generator"))
            .expect("create the generator defaults dir");
        std::fs::create_dir_all(no_occupancy_defaults.path().join("water_heating"))
            .expect("create the water-heating defaults dir");
        std::fs::create_dir_all(no_occupancy_defaults.path().join("envelope"))
            .expect("create the envelope defaults dir");
        std::fs::copy(
            shipped.join("zip_parameters.toml"),
            no_occupancy_defaults.path().join("zip_parameters.toml"),
        )
        .expect("copy the shipped zip parameters");
        std::fs::copy(
            shipped.join("generator").join("efficiency_curve.toml"),
            no_occupancy_defaults
                .path()
                .join("generator")
                .join("efficiency_curve.toml"),
        )
        .expect("copy the shipped generator curve");
        std::fs::copy(
            shipped.join("ev").join("vehicle_mapping.csv"),
            no_occupancy_defaults
                .path()
                .join("ev")
                .join("vehicle_mapping.csv"),
        )
        .expect("copy the shipped EV vehicle mapping");
        for (relative, file) in [
            (
                "HVAC Multispeed Parameters.csv",
                "HVAC Multispeed Parameters.csv",
            ),
            (
                "water_heating/default_paramters.csv",
                "water_heating/default_paramters.csv",
            ),
            (
                "envelope/Envelope Boundary Types.csv",
                "envelope/Envelope Boundary Types.csv",
            ),
            (
                "envelope/Envelope Materials.csv",
                "envelope/Envelope Materials.csv",
            ),
            (
                "envelope/Envelope Boundaries.csv",
                "envelope/Envelope Boundaries.csv",
            ),
        ] {
            std::fs::copy(
                shipped.join(relative),
                no_occupancy_defaults.path().join(relative),
            )
            .unwrap_or_else(|err| panic!("copy the shipped {file}: {err}"));
        }
        std::fs::write(
            no_occupancy_defaults
                .path()
                .join("Default Schedule Parameters.csv"),
            // A valid but Occupancy-free profile file: the strict loader
            // requires every row present, so one complete dummy profile.
            concat!(
                "Category,Name,OCHRE Name,OCHRE Element,Values\n",
                "Schedules,Occupants,Dummy,weekday_fractions,\"",
                "0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, ",
                "0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1\"\n",
                "Schedules,Occupants,Dummy,weekend_fractions,\"",
                "0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, ",
                "0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1\"\n",
                "Schedules,Occupants,Dummy,month_multipliers,\"",
                "1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0\"\n",
            ),
        )
        .expect("write the Occupancy-free defaults CSV");
        let dwelling_config = DwellingConfig {
            hpxml: InputSource::Path(base_path.clone()),
            schedule: None,
            weather: WeatherInput::Path(base_path.clone()),
            defaults: DefaultsSource::directory(no_occupancy_defaults.path().to_path_buf()),
            settings: DwellingSettings::new(
                config.simulation.clone(),
                config.overrides.clone(),
                config.building_id.unwrap_or(0),
                None,
            ),
        };

        let inputs = hares_input::ParsedInputs::from_parts_with_zone(
            Arc::new(hares_input::ParsedHpxml::from_building(building)),
            Arc::new(hares_input::ParsedSchedule::from_series(
                schedule_result.schedule,
            )),
            Arc::new(hares_input::ParsedWeather::from_series(weather)),
            Arc::new(
                hares_input::ParsedDefaults::parse(&dwelling_config.defaults)
                    .expect("the no-occupancy defaults load"),
            ),
            None,
        );
        let builder = DwellingBlueprintBuilder::new(inputs, dwelling_config.settings.clone());

        match builder.and_then(|builder| builder.build()) {
            Err(HaresError::Dwelling(msg)) => {
                assert!(
                    msg.contains("no occupancy column found in schedule"),
                    "error must identify the missing occupancy schedule column; got: {msg}"
                );
            }
            Ok(_) => panic!("expected Err(HaresError::Dwelling(...)) but construction succeeded"),
            Err(e) => {
                panic!("expected Err(HaresError::Dwelling(...)) but got different error: {e}")
            }
        }
    }

    /// Parse 600.toml fixture and verify the internal gains radiative fraction
    /// matches the standard's case value.
    ///
    /// ASHRAE 140-2017 Addendum a Section 5.2.1.7 (the clause 140-2023
    /// Section 7's fabric specification carries) declares the BESTEST
    /// internal-gain load 200 W, 100% sensible, 60% radiative, 40%
    /// convective. The informative note names the load "equipment, lights,
    /// people, etc.", so the 60% figure is the standard's case-input contract
    /// and not an occupant-gain convention. The former 0.3 pin read the I/O
    /// Reference's generic OtherEquipment example (the IDD's Fraction Radiant
    /// default is 0) as the BESTEST case value; the adjudication is
    /// docs/PHYSICS_DECISIONS.md, "The BESTEST internal-gain radiant fraction
    /// is the standard's case input".
    #[test]
    fn bestest_600_internal_gains_radiant_fraction_matches_ashrae_140() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let toml_str = fs::read_to_string(&base_path).expect("read 600.toml");
        let config: SyntheticTomlConfig = toml::from_str(&toml_str).expect("parse 600.toml");

        assert!(
            config.internal_gains_w.is_some(),
            "600.toml must have internal_gains_w"
        );
        assert!(
            config.internal_gains_sensible_fraction.is_some(),
            "600.toml must have internal_gains_sensible_fraction"
        );
        assert!(
            config.internal_gains_radiant_fraction.is_some(),
            "600.toml must have internal_gains_radiant_fraction"
        );

        let sensible_frac = config.internal_gains_sensible_fraction.unwrap();
        let radiant_frac = config.internal_gains_radiant_fraction.unwrap();

        assert!(
            (sensible_frac - 1.0).abs() < 1e-9,
            "600.toml sensible_fraction = {sensible_frac}, expected 1.0 (all-sensible BESTEST gains)"
        );
        assert!(
            (radiant_frac - 0.6).abs() < 1e-9,
            "600.toml radiant_fraction = {radiant_frac}, expected 0.6 (ASHRAE 140-2017 \
             Addendum a Section 5.2.1.7: the 200 W gains are 60% radiative, 40% \
             convective)"
        );
    }

    /// The assembly hands each equipment the dwelling's resolved electrical
    /// service immediately before `init`: a stub that records what it saw
    /// during initialization observes the configured service, proving the
    /// injection order.
    #[test]
    fn initialize_equipment_hands_the_resolved_service_over_before_init() {
        let env = crate::actor::testing::test_env().build();
        let service = ElectricalService::iec_three_phase_400v();
        let mut equipment = TestEquipment::new("Service Observer", ControlCapabilities::empty());
        initialize_equipment(&mut equipment, service, &EquipmentConfig::default(), &env)
            .expect("the stub initializes");
        assert_eq!(
            equipment.service_at_init,
            Some(service),
            "the equipment observed the service during init, so it was set before init"
        );
    }

    #[test]
    fn dwelling_equipment_creation_errors_on_unknown_class() {
        let registry = EquipmentRegistry::new();
        let spec = hares_input::EquipmentSpec {
            instance_name: None,
            name: "Imaginary Widget".to_string(),
            fuel_type: hares_types::FuelType::Electric,
            parameters: Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
        };

        let base_cfg = equipment_config_from_spec(&spec).expect("raw spec conversion must succeed");
        let err = match create_equipment_from_config(&registry, base_cfg) {
            Err(err) => err,
            Ok(_) => panic!("unknown equipment class must return Err"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Imaginary Widget"),
            "error should preserve equipment name, got: {msg}"
        );
        assert!(
            msg.contains("unknown equipment class"),
            "error should preserve registry failure context, got: {msg}"
        );
    }

    #[test]
    fn actor_telemetry_columns_appended_to_schema_and_populated_in_output() {
        use crate::actors::Occupant;
        use crate::actors::Presence;

        // Create an actor with telemetry keys.
        let schedule = vec![Presence::Home, Presence::Home];
        let mut actor = Occupant::new("Occupant").with_presence_schedule(schedule);

        // decide() populates telemetry values.
        let env = crate::actor::testing::test_env().build();
        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        let actors: Vec<Box<dyn Actor>> = vec![Box::new(actor)];
        // The catalogue merges the actor's declarations: the schema at
        // verbosity 0 (minimum columns) carries the actor columns.
        let actor_refs: Vec<&dyn Actor> = actors.iter().map(AsRef::as_ref).collect();
        let input = hares_output::CatalogueInput {
            equipment: Vec::new(),
            zones: Vec::new(),
            actors: actor_refs
                .iter()
                .map(|a| hares_output::CatalogueActor {
                    name: std::sync::Arc::from(a.name()),
                    output_variables: a.output_variables().to_vec(),
                })
                .collect(),
            buses: Vec::new(),
            island_components: Vec::new(),
            has_immediate_transfer: false,
        };
        let catalogue = hares_output::build_catalogue(&input).expect("the actor catalogue builds");
        let extended = hares_output::build_schema(&catalogue, 0, false);
        let extended_fields = extended.fields().len();

        // Schema must gain columns (one per actor telemetry key) beside
        // Time and the verbosity-0 dwelling statics (the three totals and
        // the two context temperatures).
        let n_actor_keys = 5; // away, transition, signals_count, presence_changes, current_step
        assert_eq!(
            extended_fields,
            6 + n_actor_keys,
            "schema must include actor telemetry columns"
        );

        let field_names: Vec<&str> = extended
            .fields()
            .iter()
            .map(|f| f.name().as_str())
            .collect();

        for key in &[
            "away",
            "transition",
            "signals_count",
            "presence_changes",
            "current_step",
        ] {
            let col = format!("actor:Occupant:{key}");
            assert!(
                field_names.contains(&col.as_str()),
                "schema must contain '{col}'"
            );
        }

        // Build column index and exercise record_step pattern.
        let column_index = build_output_column_index(&extended);
        let mut scratch = vec![0.0; column_index.len()];

        for actor in &actors {
            if let Some(tel) = actor.telemetry() {
                for (key, value) in tel.iter_all() {
                    let col_name = format!("actor:{}:{}", actor.name(), key);
                    if let Some(&idx) = column_index.get(&col_name) {
                        scratch[idx] = value;
                    }
                }
            }
        }

        // Verify values populated in scratch at correct indices.
        for key in &["away", "transition", "signals_count", "presence_changes"] {
            let col = format!("actor:Occupant:{key}");
            let idx = column_index[&col];
            assert!(scratch[idx] >= 0.0,);
        }
    }

    #[test]
    fn zone_map_from_multi_zone_building_routes_equipment_correctly() {
        use chrono::TimeZone;
        use hares_equipment::scheduled_load::ScheduledLoad;
        use hares_input::hpxml::building::XmlNode;
        use hares_input::hpxml::{Site, Zone, ZoneType};
        use hares_types::{EndUse, ZoneMap, ZoneRole};
        use std::collections::HashMap;

        // Construct a multi-zone building: Conditioned, Garage, Foundation, Attic.
        // ZoneId = idx + 1 (matching initial_zones() / zone_sort_key convention).
        let building = Building {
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
            zones: vec![
                Zone {
                    zone_type: ZoneType::Conditioned,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                },
                Zone {
                    zone_type: ZoneType::Garage,
                    floor_area_m2: Some(40.0),
                    volume_m3: Some(90.0),
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                },
                Zone {
                    zone_type: ZoneType::Foundation,
                    floor_area_m2: Some(50.0),
                    volume_m3: Some(120.0),
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                },
                Zone {
                    zone_type: ZoneType::Attic,
                    floor_area_m2: Some(60.0),
                    volume_m3: Some(150.0),
                    attached_wall_ids: vec![],
                    duct_systems: vec![],
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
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
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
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
        };

        // Build ZoneMap from building zones (same logic as from_preparsed()).
        let mut zone_map = ZoneMap::new();
        for (idx, zone) in building.zones.iter().enumerate() {
            let id = ZoneId(u16::try_from(idx + 1).unwrap_or(u16::MAX));
            match &zone.zone_type {
                ZoneType::Conditioned => {
                    zone_map.insert(ZoneRole::Indoor, id);
                }
                ZoneType::Garage => {
                    zone_map.insert(ZoneRole::Garage, id);
                }
                ZoneType::Foundation => {
                    zone_map.insert(ZoneRole::Basement, id);
                    zone_map.insert(ZoneRole::Crawlspace, id);
                }
                ZoneType::Attic => {
                    zone_map.insert(ZoneRole::Attic, id);
                }
                ZoneType::Outdoor | ZoneType::Ground | ZoneType::Adjacent => {}
                ZoneType::Other(_) => {}
            }
        }

        // Verify ZoneMap has correct role-to-ZoneId mappings.
        assert_eq!(
            zone_map.get(ZoneRole::Indoor),
            Some(ZoneId(1)),
            "first zone (Conditioned) -> Indoor -> ZoneId(1)"
        );
        assert_eq!(
            zone_map.get(ZoneRole::Garage),
            Some(ZoneId(2)),
            "second zone (Garage) -> ZoneId(2)"
        );
        assert_eq!(
            zone_map.get(ZoneRole::Basement),
            Some(ZoneId(3)),
            "third zone (Foundation) -> Basement -> ZoneId(3)"
        );
        assert_eq!(
            zone_map.get(ZoneRole::Crawlspace),
            Some(ZoneId(3)),
            "third zone (Foundation) -> Crawlspace -> ZoneId(3)"
        );
        assert_eq!(
            zone_map.get(ZoneRole::Attic),
            Some(ZoneId(4)),
            "fourth zone (Attic) -> ZoneId(4)"
        );

        // Build a raw EquipmentConfig for a garage lighting load.
        let mut raw: HashMap<String, ConfigValue> = HashMap::new();
        raw.insert("power_schedule_source".to_string(), "constant".into());
        raw.insert("power_constant_w".to_string(), 1000.0.into());
        // sensible_gain_fraction is required by init(); set to zero since this
        // test only verifies zone routing, not thermal output.
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        let mut config = EquipmentConfig::raw(
            "Garage Lighting".to_string(),
            "Garage Lighting".to_string(),
            raw,
        );
        config.zone_map = Some(zone_map);

        let env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: (1..=4)
                .map(|id| ZoneState {
                    id: ZoneId(id),
                    temperature_c: 21.0,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                })
                .collect(),
            weather: hares_types::WeatherState::default(),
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
            equipment_core: HashMap::new(),
            dst_offset_secs: 0,
            current_time: chrono::FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: chrono::Duration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Garage Lighting");
        eq.init(&config, &env).unwrap();

        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(2)),
            "Garage Lighting should auto-route via ZoneMap to garage zone (ZoneId(2))"
        );
    }

    /// Verify that constructing a dwelling with a window U-factor >= ~10
    /// (which produces negative r_glass in `window_u_factor_decomposition`)
    /// returns `HaresError::Physics` rather than silently producing garbage
    /// or panicking.
    ///
    /// Integration test: T-0145 — regression protection for physics error
    /// propagation from solar model through dwelling construction.
    #[test]
    fn dwelling_construction_with_corrupted_window_u_returns_physics_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("corrupt-window.toml");

        fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[[windows]]
id = "Win1"
area_m2 = 4.0
azimuth_deg = 180
u_factor_w_m2_k = 10.0
shgc = 0.6

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let result = Dwelling::from_toml_config(&toml_path);

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("dwelling with U=10 window must return error"),
        };
        assert!(
            matches!(err, HaresError::Physics(_)),
            "error must be HaresError::Physics, got {:?}",
            err
        );
        let msg = err.to_string();
        assert!(
            msg.contains("r_glass"),
            "error message must mention r_glass, got: {msg}"
        );
    }

    /// Verify that calling `run_timestep` after the simulation has exhausted
    /// all steps returns `HaresError::Simulation`, not a spurious physics
    /// error. Regression: T-0144 reclassified the step-overflow guard from
    /// `HaresError::Physics` to `HaresError::Dwelling`; it was later moved to
    /// `HaresError::Simulation` so the Python boundary raises
    /// `HaresSimulationError` (a `RuntimeError`) for this runtime-state case
    /// instead of `HaresConfigError` (a `ValueError`).
    #[test]
    fn run_timestep_past_end_returns_simulation_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("step-overflow.toml");

        fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        let total = dwelling.clock.total_steps();
        for _ in 0..total {
            dwelling.run_timestep(false).expect("step within bounds");
        }

        let err = dwelling
            .run_timestep(false)
            .expect_err("step past end must error");
        assert!(
            matches!(err, HaresError::Simulation(_)),
            "step-past-end error must be HaresError::Simulation, got {:?}",
            err
        );
    }

    #[test]
    fn zone_temperature_delta_above_threshold_triggers_interest() {
        use chrono::{Duration, FixedOffset, TimeZone};
        use hares_types::{ElectricalSummary, GridState, WeatherState};
        use std::collections::HashMap;

        let zone = ZoneId(1);
        let threshold_c = 2.0;
        let interest = ActorInterest::ZoneTemperatureDelta { zone, threshold_c };
        let prev_price = PriceSignal::default();
        let prev_modes: HashMap<EquipmentId, Option<OperatingMode>> = HashMap::new();
        let id_by_name: HashMap<String, EquipmentId> = HashMap::new();
        let equipment: Vec<Box<dyn Equipment>> = vec![];

        fn env_with_zone(zone_id: ZoneId, temperature_c: f64) -> EnvironmentState {
            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: zone_id,
                    temperature_c,
                    humidity_ratio: 0.008,
                    volume_m3: 120.0,
                }],
                weather: WeatherState::default(),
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
                equipment_telemetry: Default::default(),
                equipment_core: Default::default(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .expect("UTC")
                    .with_ymd_and_hms(2024, 6, 15, 12, 0, 0)
                    .single()
                    .expect("valid timestamp"),
                time_res: Duration::minutes(1),
                price_signal: PriceSignal::default(),
                electrical: ElectricalSummary::default(),
            }
        }

        // Case 1: prior_zone_temps empty → first comparison, always triggers.
        {
            let env = env_with_zone(zone, 21.0);
            let prior_empty: HashMap<ZoneId, f64> = HashMap::new();
            let prev_empty: HashMap<ZoneId, f64> = HashMap::new();
            assert!(
                Dwelling::interest_triggered(
                    &interest,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_empty,
                        prior_zone_temps: &prior_empty,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "first step with empty prior_zone_temps must trigger"
            );
        }

        // Case 2: delta below threshold → should NOT trigger.
        {
            let env = env_with_zone(zone, 20.5);
            let mut prior = HashMap::new();
            prior.insert(zone, 20.0);
            let prev_dummy: HashMap<ZoneId, f64> = HashMap::new();
            assert!(
                !Dwelling::interest_triggered(
                    &interest,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_dummy,
                        prior_zone_temps: &prior,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "0.5°C delta below 2.0°C threshold must not trigger"
            );
        }

        // Case 3: delta above threshold (heating) → SHOULD trigger.
        {
            let env = env_with_zone(zone, 23.0);
            let mut prior = HashMap::new();
            prior.insert(zone, 20.0);
            let prev_dummy: HashMap<ZoneId, f64> = HashMap::new();
            assert!(
                Dwelling::interest_triggered(
                    &interest,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_dummy,
                        prior_zone_temps: &prior,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "3.0°C heating delta must trigger when >= 2.0°C threshold"
            );
        }

        // Case 4: negative delta above threshold (cooling) → SHOULD trigger via abs().
        {
            let env = env_with_zone(zone, 17.0);
            let mut prior = HashMap::new();
            prior.insert(zone, 20.0);
            let prev_dummy: HashMap<ZoneId, f64> = HashMap::new();
            assert!(
                Dwelling::interest_triggered(
                    &interest,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_dummy,
                        prior_zone_temps: &prior,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "3.0°C cooling delta must trigger (abs) when >= 2.0°C threshold"
            );
        }

        // Case 5: zone present in env but absent from prior → triggers (first comparison).
        {
            let env = env_with_zone(ZoneId(2), 30.0);
            let mut prior = HashMap::new();
            prior.insert(ZoneId(1), 20.0);
            let prev_dummy: HashMap<ZoneId, f64> = HashMap::new();
            let interest_z2 = ActorInterest::ZoneTemperatureDelta {
                zone: ZoneId(2),
                threshold_c: 2.0,
            };
            assert!(
                Dwelling::interest_triggered(
                    &interest_z2,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_dummy,
                        prior_zone_temps: &prior,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "zone in env but not in prior_zone_temps must trigger"
            );
        }

        // Case 6: zone absent from env → never triggers.
        {
            let env = env_with_zone(ZoneId(1), 20.0);
            let prior: HashMap<ZoneId, f64> = HashMap::new();
            let prev_dummy: HashMap<ZoneId, f64> = HashMap::new();
            let interest_z99 = ActorInterest::ZoneTemperatureDelta {
                zone: ZoneId(99),
                threshold_c: 2.0,
            };
            assert!(
                !Dwelling::interest_triggered(
                    &interest_z99,
                    &env,
                    &InterestFilterState {
                        prev_zone_temps: &prev_dummy,
                        prior_zone_temps: &prior,
                        prev_price_signal: &prev_price,
                        prev_equipment_modes: &prev_modes,
                        equipment_id_by_name: &id_by_name,
                        equipment: &equipment,
                    },
                ),
                "zone not present in env must never trigger"
            );
        }
    }

    /// `ActorInterest::TimeOfDay` reads the civil clock: at 23:00 standard
    /// the hour-23 interest fires; a +1 h DST offset makes the civil hour 0,
    /// so the hour-0 interest fires instead.
    #[test]
    fn time_of_day_interest_follows_the_civil_clock() {
        use chrono::{Duration, FixedOffset, TimeZone};
        use hares_types::{ElectricalSummary, GridState, WeatherState};
        use std::collections::HashMap;

        let prev_zone_temps: HashMap<ZoneId, f64> = HashMap::new();
        let prior_zone_temps: HashMap<ZoneId, f64> = HashMap::new();
        let prev_price = PriceSignal::default();
        let prev_modes: HashMap<EquipmentId, Option<OperatingMode>> = HashMap::new();
        let id_by_name: HashMap<String, EquipmentId> = HashMap::new();
        let equipment: Vec<Box<dyn Equipment>> = vec![];
        let filter = InterestFilterState {
            prev_zone_temps: &prev_zone_temps,
            prior_zone_temps: &prior_zone_temps,
            prev_price_signal: &prev_price,
            prev_equipment_modes: &prev_modes,
            equipment_id_by_name: &id_by_name,
            equipment: &equipment,
        };

        let mut env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![],
            weather: WeatherState::default(),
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
            equipment_telemetry: Default::default(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC")
                .with_ymd_and_hms(2026, 1, 31, 23, 0, 0)
                .single()
                .expect("valid timestamp"),
            time_res: Duration::minutes(1),
            price_signal: PriceSignal::default(),
            electrical: ElectricalSummary::default(),
        };

        let at_hour = |env: &EnvironmentState, hour: u8| {
            Dwelling::interest_triggered(&ActorInterest::TimeOfDay { hour }, env, &filter)
        };

        assert!(
            at_hour(&env, 23),
            "23:00 standard fires the hour-23 interest"
        );
        assert!(!at_hour(&env, 0));

        env.dst_offset_secs = 3600;
        assert!(
            !at_hour(&env, 23),
            "the civil hour is 0, so the hour-23 interest must not fire"
        );
        assert!(at_hour(&env, 0), "the civil hour 0 interest must fire");
    }

    /// Verify that `validate_equipment_zones` rejects a declaration targeting a zone
    /// absent from the environment model.  Deleting the validation block from
    /// `from_preparsed` would silently remove this protection; this test would fail.
    #[test]
    fn equipment_declaring_nonexistent_zone_is_rejected_at_construction() {
        let env_zones: HashSet<ZoneId> = [ZoneId(1), ZoneId(2)].into_iter().collect();

        // ZoneId(1) is valid.
        let valid = vec![PortDeclaration::thermal(ZoneId(1))];
        assert!(
            validate_equipment_zones(&valid, &env_zones).is_ok(),
            "declaration for an env zone must succeed"
        );

        // ZoneId(999) does not exist in the env.
        let bad = vec![
            PortDeclaration::thermal(ZoneId(1)),
            PortDeclaration::thermal(ZoneId(999)),
        ];
        let err = validate_equipment_zones(&bad, &env_zones)
            .expect_err("declaration for a nonexistent zone must return Err");
        match err {
            HaresError::Dwelling(msg) => {
                assert!(
                    msg.contains("ZoneId(999)"),
                    "error must name the offending zone; got: {msg}"
                );
                assert!(
                    msg.contains("does not exist in the environment model"),
                    "error must explain why; got: {msg}"
                );
            }
            other => panic!("expected HaresError::Dwelling, got {other:?}"),
        }

        // Declarations without a zone (Electrical, Fuel) are not zone-checked.
        let no_zone = vec![PortDeclaration::electrical(), PortDeclaration::fuel()];
        assert!(
            validate_equipment_zones(&no_zone, &env_zones).is_ok(),
            "non-zoned declarations must always pass zone validation"
        );
    }

    /// Verify that `validate_equipment_loops` rejects a fluid port declaration
    /// referencing a loop ID that was never allocated to any equipment spec.
    /// A fluid port with an unallocated loop ID indicates an equipment
    /// constructor that hardcoded a loop ID instead of using its typed config.
    #[test]
    fn equipment_declaring_unallocated_loop_is_rejected_at_construction() {
        // LoopId(1) and LoopId(2) were allocated.
        let allocated: HashSet<u16> = [1, 2].into_iter().collect();

        // LoopId(1) is valid.
        let valid = vec![PortDeclaration::fluid(LoopId(1), FluidType::Water)];
        assert!(
            validate_equipment_loops(&valid, &allocated).is_ok(),
            "declaration for an allocated loop must succeed"
        );

        // LoopId(999) was never allocated.
        let bad = vec![
            PortDeclaration::fluid(LoopId(1), FluidType::Water),
            PortDeclaration::fluid(LoopId(999), FluidType::Water),
        ];
        let err = validate_equipment_loops(&bad, &allocated)
            .expect_err("declaration for an unallocated loop must return Err");
        match err {
            HaresError::Dwelling(msg) => {
                assert!(
                    msg.contains("LoopId(999)"),
                    "error must name the offending loop; got: {msg}"
                );
                assert!(
                    msg.contains("has not been allocated"),
                    "error must explain why; got: {msg}"
                );
            }
            other => panic!("expected HaresError::Dwelling, got {other:?}"),
        }

        // Declarations without a loop_id (Electrical, Fuel, Thermal) are not loop-checked.
        let no_loop = vec![
            PortDeclaration::electrical(),
            PortDeclaration::fuel(),
            PortDeclaration::thermal(ZoneId(1)),
        ];
        assert!(
            validate_equipment_loops(&no_loop, &allocated).is_ok(),
            "non-fluid declarations must always pass loop validation"
        );
    }

    #[test]
    fn save_checkpoint_does_not_panic_on_minimal_dwelling() {
        // Build a minimal dwelling via TOML, step once, and verify
        // save_checkpoint() returns a Result (not a panic).
        let (_dir, toml_path) = temp_toml("save_checkpoint_no_panic");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling.step().expect("step succeeds");
        let result = dwelling.save_checkpoint();
        assert!(
            result.is_ok(),
            "save_checkpoint should succeed on minimal dwelling"
        );
    }

    /// The air conditioner's null-until-first-cooling telemetry timeline
    /// (`ac_config.rs`'s `default_telemetry`: the SHR key registers at the
    /// first cooling step) survives a dwelling checkpoint round trip: a
    /// home whose cooling equipment never cooled restores with the
    /// continuously-run twin's telemetry key set. The restore wrote
    /// `tk::SHR` unconditionally, so the restored home's equipment map grew
    /// an `shr` key (a 1.0 sentinel from the config fallback) the
    /// continuous home never holds.
    #[test]
    fn restored_never_cooled_ac_telemetry_matches_the_continuous_twin() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
        // Late February: the ASHP cooler sees no cooling call in five
        // overnight steps.
        let sim_config = SimulationConfig::from_toml(
            r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 4500
time_res = 900
warmup = "disabled"
master_seed = 0
"#,
        )
        .expect("sim config parses");
        let build = || {
            Dwelling::from_config(DwellingConfig {
                hpxml: InputSource::Path(home.join("building.xml")),
                schedule: Some(InputSource::Path(home.join("schedule.csv"))),
                weather: WeatherInput::Path(home.join("weather.epw")),
                defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
                settings: DwellingSettings::new(sim_config.clone(), None, 1, None),
            })
            .expect("dwelling builds")
        };

        let mut continuous = build();
        for _ in 0..5 {
            continuous.step().expect("step succeeds");
        }

        let mut saved = build();
        for _ in 0..5 {
            saved.step().expect("step succeeds");
        }
        let checkpoint = saved.save_checkpoint().expect("save checkpoint");
        let mut restored = build();
        restored
            .load_checkpoint(checkpoint)
            .expect("load checkpoint");

        let cooler_keys = |dwelling: &Dwelling| {
            let mut keys: Vec<String> = dwelling
                .equipment
                .iter()
                .find(|eq| eq.descriptor().name == "ASHP Cooler")
                .unwrap_or_else(|| panic!("the fixture home builds an ASHP cooler"))
                .telemetry()
                .keys()
                .map(str::to_string)
                .collect();
            keys.sort_unstable();
            keys
        };
        // The scenario's own pin: zero cooling steps on both sides, the
        // continuous home's map without the key.
        assert!(
            !cooler_keys(&continuous).iter().any(|key| key == tk::SHR),
            "the witness needs a never-cooled cooling unit"
        );
        assert_eq!(
            cooler_keys(&restored),
            cooler_keys(&continuous),
            "the restored never-cooled cooling unit's telemetry map ({} keys) must \
             carry exactly the continuous twin's keys ({} keys)",
            cooler_keys(&restored).len(),
            cooler_keys(&continuous).len()
        );
    }

    #[test]
    fn checkpoint_actor_state_round_trips_with_schema_version() {
        // An actor's mutable decision-state must survive a dwelling
        // checkpoint round-trip, and the checkpoint must record the actor's
        // snapshot schema version beside the blob so restore can gate on it.
        let (_dir, toml_path) = temp_toml("actor_state_round_trip");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 7)))
            .unwrap();
        dwelling_a.step().expect("step succeeds");

        let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        let actor_state = checkpoint
            .actor_states
            .iter()
            .find(|s| s.name == "StatefulActor")
            .expect("checkpoint must carry the actor's state");
        assert_eq!(
            actor_state.schema_version, 1,
            "the actor's checkpoint_version() must be recorded beside its blob"
        );

        // Restore into a second dwelling whose same-named actor holds
        // different state — the saved blob must win.
        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 0)))
            .unwrap();
        dwelling_b
            .load_checkpoint(checkpoint)
            .expect("load checkpoint");

        let counter = dwelling_b
            .telemetry()
            .unwrap()
            .actor_telemetry
            .get("StatefulActor")
            .and_then(|channels| channels.get("counter"))
            .copied();
        assert_eq!(
            counter,
            Some(7.0),
            "actor state must be restored from the checkpoint blob (visible via actor telemetry)"
        );
    }

    /// Equal actor counts do not make different rosters compatible: every
    /// live actor must find its own saved state, and a rejected restore leaves
    /// the live actor's current state untouched.
    #[test]
    fn checkpoint_rejects_an_equal_sized_actor_roster_with_a_missing_name() {
        let (_dir, toml_path) = temp_toml("actor_roster_name_mismatch");
        write_minimal_toml(&toml_path);

        let mut source = Dwelling::from_toml_config(&toml_path).expect("build source");
        source
            .add_actor(Box::new(StatefulStubActor::new("SavedActor", 7)))
            .expect("add the saved actor");
        source.step().expect("source step");
        let checkpoint = source.save_checkpoint().expect("save checkpoint");
        assert_eq!(checkpoint.actor_states.len(), 1);

        let mut target = Dwelling::from_toml_config(&toml_path).expect("build target");
        target
            .add_actor(Box::new(StatefulStubActor::new("DifferentActor", 11)))
            .expect("add the differently named live actor");
        let err = target
            .load_checkpoint(checkpoint)
            .expect_err("an equal-sized but differently named roster is incompatible");
        assert!(
            err.to_string()
                .contains("checkpoint missing actor state for 'DifferentActor'"),
            "the rejection must name the live actor whose state is absent, got: {err}"
        );
        assert_eq!(
            target
                .telemetry()
                .expect("telemetry")
                .actor_telemetry
                .get("DifferentActor")
                .and_then(|channels| channels.get("counter"))
                .copied(),
            Some(11.0),
            "the rejected restore must not overwrite the live actor's state"
        );
    }

    #[test]
    fn checkpoint_actor_schema_version_mismatch_rejected_with_named_error() {
        // A blob written against a different actor snapshot schema must be
        // rejected at the checkpoint boundary with a version-mismatch error
        // naming the actor and both versions — not surface as a postcard
        // decode failure from inside the actor's load_state.
        let (_dir, toml_path) = temp_toml("actor_version_mismatch");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 7)))
            .unwrap();
        dwelling_a.step().expect("step succeeds");

        let mut checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        // Tamper: pretend the blob was written by a schema generation the
        // live actor no longer understands.
        checkpoint
            .actor_states
            .iter_mut()
            .find(|s| s.name == "StatefulActor")
            .expect("checkpoint must carry the actor's state")
            .schema_version = 2;

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 0)))
            .unwrap();

        let err = dwelling_b
            .load_checkpoint(checkpoint)
            .expect_err("version mismatch must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("actor schema version mismatch")
                && msg.contains("StatefulActor")
                && msg.contains("blob=2")
                && msg.contains("expected=1"),
            "error must name the actor and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialize"),
            "the rejection must come from the version gate, not a postcard decode failure; got: {msg}"
        );
    }

    #[test]
    fn checkpoint_truncated_stateful_blob_must_not_restore_as_silent_success() {
        // A stateful actor's empty blob passes the schema-version gate (the
        // recorded version matches — truncation predates the stamp), so the
        // only thing between a truncated/corrupt checkpoint and a silent
        // partial restore is `load_state`'s empty-blob early return. That
        // guard exists for the "no mutable state" convention, but a stateful
        // actor handed an empty blob keeps its freshly-constructed decision
        // state while the restore reports success — the checkpoint's state
        // is silently discarded and the resumed run diverges from the
        // original with no error naming the loss.
        let (_dir, toml_path) = temp_toml("actor_blob_truncated");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 7)))
            .unwrap();
        dwelling_a.step().expect("step succeeds");

        let mut checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        let state = checkpoint
            .actor_states
            .iter_mut()
            .find(|s| s.name == "StatefulActor")
            .expect("checkpoint must carry the actor's state");
        assert!(
            !state.blob.is_empty(),
            "precondition: a stateful actor saves a non-empty blob"
        );
        state.blob = Vec::new();

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(StatefulStubActor::new("StatefulActor", 0)))
            .unwrap();

        let err = dwelling_b.load_checkpoint(checkpoint).expect_err(
            "a truncated stateful blob must not restore as silent success — the \
                 empty-blob guard turns it into a no-op and the dwelling continues on \
                 freshly-constructed decision-state with the restore reporting Ok",
        );
        assert!(
            err.to_string().contains("StatefulActor"),
            "the rejection must name the actor whose blob was lost; got: {err}"
        );
    }

    #[test]
    fn checkpoint_stateless_actor_empty_blob_restores_cleanly() {
        // The other side of the empty-blob rule: "actors with no mutable
        // state contribute an empty blob" is the `Actor::save_state`
        // convention, and the truncation gate must not over-reject it. A
        // stateless actor (trait-default `save_state` → empty blob, default
        // `load_state` → no-op) must round-trip through the dwelling
        // checkpoint unchanged.
        let (_dir, toml_path) = temp_toml("actor_stateless_round_trip");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(StubActor {
                name: "StatelessActor".to_string(),
            }))
            .unwrap();
        dwelling_a.step().expect("step succeeds");

        let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        let state = checkpoint
            .actor_states
            .iter()
            .find(|s| s.name == "StatelessActor")
            .expect("checkpoint must carry the stateless actor's entry");
        assert!(
            state.blob.is_empty(),
            "precondition: a stateless actor saves an empty blob"
        );

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(StubActor {
                name: "StatelessActor".to_string(),
            }))
            .unwrap();

        dwelling_b
            .load_checkpoint(checkpoint)
            .expect("a stateless actor's empty blob is the no-state convention, not truncation");
    }

    // Actor whose `save_state` fails, to drive the empty-blob probe's error
    // arm in `load_checkpoint`.
    struct FailingProbeActor {
        name: String,
    }
    impl crate::Actor for FailingProbeActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Err(HaresError::Control(
                "simulated serialization failure".to_string(),
            ))
        }
    }

    #[test]
    fn checkpoint_empty_blob_probe_failure_rejected_with_named_error() {
        // The empty-blob rule's third arm: when the checkpoint entry's blob
        // is empty, the restore probes the live actor's `save_state` to
        // tell "stateless convention" from "truncated stateful blob" — and
        // a probe that itself fails must be a named rejection, not an
        // unwrap/panic or a silent pass. (Saved with a stateless stub of
        // the same name so the checkpoint legitimately carries an empty
        // blob; the load side substitutes the failing-probe actor.)
        let (_dir, toml_path) = temp_toml("actor_blob_probe_failure");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(StubActor {
                name: "ProbeActor".to_string(),
            }))
            .unwrap();
        dwelling_a.step().expect("step succeeds");
        let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        assert!(
            checkpoint
                .actor_states
                .iter()
                .find(|s| s.name == "ProbeActor")
                .expect("checkpoint must carry the actor's entry")
                .blob
                .is_empty(),
            "precondition: the saved blob is empty"
        );

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(FailingProbeActor {
                name: "ProbeActor".to_string(),
            }))
            .unwrap();

        let err = dwelling_b.load_checkpoint(checkpoint).expect_err(
            "a failing empty-blob probe must reject the restore, not panic or silently pass",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("cannot verify"),
            "the rejection must name the probe failure; got: {err}"
        );
        assert!(
            msg.contains("ProbeActor"),
            "the rejection must name the actor whose blob could not be verified; got: {err}"
        );
    }

    // An actor whose statefulness is time-varying: constructed with a
    // non-empty state that legitimately drains to empty on the first
    // decide. Its checkpoint blob is empty because the state is *currently*
    // empty — the "no mutable state" convention's letter is satisfied even
    // though its spirit (a stateless actor) is not.
    struct DrainingStateActor {
        name: String,
        counter: u32,
        telemetry: Telemetry,
    }
    impl DrainingStateActor {
        /// The declared telemetry: the checkpointed counter.
        pub const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::step_count(
            "counter",
            "The checkpointed counter's value",
        )];

        fn new(name: &str, counter: u32) -> Self {
            let telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
            let mut telemetry = telemetry;
            telemetry.set("counter", counter as f64);
            Self {
                name: name.to_string(),
                counter,
                telemetry,
            }
        }
    }
    impl crate::Actor for DrainingStateActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            Self::OUTPUT_VARIABLES
        }
        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
            self.counter = 0;
            self.telemetry.insert("counter", 0.0);
        }
        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            if self.counter == 0 {
                return Ok(Vec::new());
            }
            postcard::to_allocvec(&self.counter)
                .map_err(|e| HaresError::Io(format!("DrainingStateActor save_state: {e}")))
        }
        fn load_state(&mut self, data: &[u8]) -> std::result::Result<(), HaresError> {
            if data.is_empty() {
                return Ok(());
            }
            self.counter = postcard::from_bytes(data)
                .map_err(|e| HaresError::Io(format!("DrainingStateActor load_state: {e}")))?;
            self.telemetry.insert("counter", self.counter as f64);
            Ok(())
        }
    }

    #[test]
    fn checkpoint_drained_state_actor_must_not_resume_on_fresh_state() {
        // The empty-blob rule's fourth arm — the misuse shape the probe's
        // ownership rule does not model: an actor whose `save_state` is
        // empty *at save time* (the state legitimately drained) but
        // non-empty on the freshly-constructed restore-time actor. The
        // probe cannot distinguish this from truncation, and the
        // empty-blob `load_state` no-op would silently keep the fresh
        // state — contradicting the checkpoint, which says the state is
        // drained. Whatever the resolution (reject, or restore the drained
        // state), the restore must not report success while the actor
        // carries state the checkpoint says it does not have.
        let (_dir, toml_path) = temp_toml("actor_drained_state");
        write_minimal_toml(&toml_path);

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a
            .add_actor(Box::new(DrainingStateActor::new("DrainActor", 5)))
            .unwrap();
        dwelling_a.step().expect("step succeeds");

        let mut checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        let state = checkpoint
            .actor_states
            .iter_mut()
            .find(|s| s.name == "DrainActor")
            .expect("checkpoint must carry the actor's entry");
        assert!(
            state.blob.is_empty(),
            "precondition: the drained actor legitimately saves an empty blob"
        );

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b
            .add_actor(Box::new(DrainingStateActor::new("DrainActor", 5)))
            .unwrap();

        match dwelling_b.load_checkpoint(checkpoint) {
            Ok(()) => {
                let counter = dwelling_b
                    .telemetry()
                    .unwrap()
                    .actor_telemetry
                    .get("DrainActor")
                    .and_then(|channels| channels.get("counter"))
                    .copied();
                assert_eq!(
                    counter,
                    Some(0.0),
                    "a successful restore must leave the actor in the checkpointed \
                     (drained) state, not the freshly-constructed state"
                );
            }
            Err(err) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("DrainActor"),
                    "if the restore rejects the empty blob, the rejection must name \
                     the actor; got: {err}"
                );
            }
        }
    }

    #[test]
    fn an_ev_driver_blob_from_an_earlier_schema_is_rejected_by_name() {
        // A driver blob stamped with an earlier snapshot schema version, as
        // an earlier build writes it, must be rejected at the checkpoint
        // boundary with the named mismatch error, not accepted into a
        // postcard decode that fails (or silently misdecodes) inside
        // `load_state`. The stub-actor gate tests above exercise the gate
        // mechanism but would still pass if this actor's
        // `checkpoint_version()` override were dropped back to the trait
        // default of 1; this test pins the real actor's participation.
        let (_dir, toml_path) = temp_toml("ev_driver_earlier_schema_blob");
        write_minimal_toml(&toml_path);

        let make_driver = || {
            Box::new(EvDriverActor::new(
                "EvDriver:EV1",
                "EV1",
                EvDriverParams {
                    strategy: hares_types::equipment::ChargingStrategy::Immediate {
                        target_soc: 0.9,
                    },
                    plug_in_policy: hares_types::PlugInPolicy::Always,
                    daily_drive_distance_m: ScheduleSource::Constant(48_280.32),
                    departure_time: ScheduleSource::Constant(480.0),
                    trip_duration: ScheduleSource::Constant(600.0),
                    arrival_time: None,
                    event_day_ratio: 0.8,
                    fuel_economy_j_per_m: 626.6045505724814,
                    capacity_j: 216_000_000.0,
                    max_charge_w: 7200.0,
                    average_speed_m_per_s: 13.4112,
                    range_anxiety_distance_m: 32_186.88,
                    away_charge_fraction: 0.0,
                    away_charge_power_w: 6600.0,
                },
                ChaCha8Rng::seed_from_u64(42),
            )) as Box<dyn crate::Actor>
        };

        let mut dwelling_a = Dwelling::from_toml_config(&toml_path).expect("build dwelling A");
        dwelling_a.add_actor(make_driver()).unwrap();
        dwelling_a.step().expect("step succeeds");

        let mut checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");
        let entry = checkpoint
            .actor_states
            .iter_mut()
            .find(|s| s.name == "EvDriver:EV1")
            .expect("checkpoint must carry the EV driver's state");
        assert_eq!(
            entry.schema_version, 6,
            "the EV driver snapshot schema is version 6 (the HomeUnplugged phase; \
             v5 held the schedule sources without it)"
        );
        // Tamper: pretend the blob was written by the immediately previous
        // build, whose phase enum has no `HomeUnplugged`.
        entry.schema_version = 5;

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path).expect("build dwelling B");
        dwelling_b.add_actor(make_driver()).unwrap();

        let err = dwelling_b
            .load_checkpoint(checkpoint)
            .expect_err("a v5 EV driver blob must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("actor schema version mismatch")
                && msg.contains("EvDriver:EV1")
                && msg.contains("blob=5")
                && msg.contains("expected=6"),
            "error must name the actor and both versions; got: {msg}"
        );
        assert!(
            !msg.contains("postcard") && !msg.contains("deserialize"),
            "the rejection must come from the version gate, not a postcard decode failure; got: {msg}"
        );
    }

    #[test]
    fn save_checkpoint_propagates_equipment_error() {
        // Build a minimal dwelling, inject equipment whose save_state() always
        // fails, and verify save_checkpoint() returns Err rather than panicking.
        let (_dir, toml_path) = temp_toml("save_checkpoint_failure");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling.step().expect("step succeeds");

        #[derive(Clone)]
        struct BadSer {
            descriptor: EquipmentDescriptor,
            ports: Vec<PortDeclaration>,
            telemetry: Telemetry,
            core_output: CoreOutput,
        }

        impl Equipment for BadSer {
            fn descriptor(&self) -> &EquipmentDescriptor {
                &self.descriptor
            }

            fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
                Vec::new()
            }
            fn rename(&mut self, name: String) {
                self.descriptor.name = name;
            }
            fn set_equipment_id(
                &mut self,
                id: EquipmentId,
            ) -> std::result::Result<(), hares_types::HaresError> {
                hares_equipment::apply_identity_write(
                    self.is_initialized(),
                    &mut self.descriptor,
                    id,
                )
            }
            fn ports(&self) -> &[PortDeclaration] {
                &self.ports
            }
            fn init(
                &mut self,
                _: &EquipmentConfig,
                _: &EnvironmentState,
            ) -> std::result::Result<(), HaresError> {
                Ok(())
            }
            fn update_control(&mut self, _: &EnvironmentState) -> OperatingMode {
                OperatingMode::Off
            }
            fn step(
                &mut self,
                _: &EnvironmentState,
                _: Duration,
                _: &mut PortSlots,
            ) -> std::result::Result<(), HaresError> {
                Ok(())
            }
            fn telemetry(&self) -> &Telemetry {
                &self.telemetry
            }
            fn core_output(&self) -> &CoreOutput {
                &self.core_output
            }
            fn apply_signal(&mut self, _: &ControlSignal) -> std::result::Result<(), HaresError> {
                Ok(())
            }
            fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
                Err(HaresError::Equipment("serialization failed".to_string()))
            }
            fn load_state(&mut self, _: &[u8]) -> std::result::Result<(), HaresError> {
                Ok(())
            }
        }

        let bad = BadSer {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(9999),
                name: "BadSer".to_string(),
                end_use: EndUse::OTHER,
                equipment_type: Cow::Borrowed("BadSer"),
                zone: Some(ZoneId(1)),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Independent,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: vec![],
                zone_type: None,
            },
            ports: vec![],
            telemetry: Telemetry::with_capacity(0),
            core_output: CoreOutput::default(),
        };

        replace_equipment_for_test(&mut dwelling, vec![Box::new(bad)]);
        let result = dwelling.save_checkpoint();
        assert!(
            result.is_err(),
            "save_checkpoint should return Err when equipment save_state fails"
        );
    }

    /// Steps the dwelling to its horizon, collecting the per-step results
    /// (the step history is gone; the caller's loop is the accumulator).
    fn simulate_collecting_steps(dwelling: &mut Dwelling) -> Vec<StepResult> {
        let mut steps = Vec::new();
        for _ in 0..dwelling.clock.total_steps() {
            steps.push(dwelling.step().expect("step"));
        }
        steps
    }

    fn temp_toml(tag: &str) -> (tempfile::TempDir, PathBuf) {
        crate::temp_file::temp_file(&format!("{tag}.toml"))
    }

    fn write_minimal_toml(path: &Path) {
        let content = r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#;
        fs::write(path, content).expect("failed to write synthetic TOML");
    }

    // --- Port rollback test equipment ---

    struct FailingPortEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        ports: Vec<PortDeclaration>,
    }

    impl FailingPortEquipment {
        fn new(name: &str, stage: ExecutionStage) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(999),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("FailingPortEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                ports: vec![
                    PortDeclaration::electrical(),
                    PortDeclaration::thermal(ZoneId(1)),
                ],
            }
        }
    }

    impl Equipment for FailingPortEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            // Write electrical contribution then fail — this exercises the
            // rollback path.
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: 500.0000,
                reactive_power_var: 0.1,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            ports.accumulate(&PortContribution::Thermal {
                zone: ZoneId(1),
                sensible_gain_w: 1000.0,
                radiant_gain_w: 200.0,
                latent_gain_w: 50.0,
                category: ThermalCategory::InternalGain,
            })?;
            self.core_output.flows.thermal_output_w = Some(1000.0);
            Err(HaresError::Equipment("simulated step failure".to_string()))
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    struct FunctionalPortEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        power_w: f64,
        ports: Vec<PortDeclaration>,
    }

    impl FunctionalPortEquipment {
        fn new(name: &str, power_w: f64, stage: ExecutionStage) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(1000),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("FunctionalPortEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                power_w,
                ports: vec![PortDeclaration::electrical()],
            }
        }
    }

    impl Equipment for FunctionalPortEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: self.power_w,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            // Keep CoreOutput consistent with the port contribution above
            // (validate_port_core_electrical_consistency is unconditional).
            self.core_output.flows.electric_w =
                Some(hares_types::ElectricPower::consumption(self.power_w)?);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    struct SpyPortEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        ports: Vec<PortDeclaration>,
    }

    impl SpyPortEquipment {
        fn new(name: &str, stage: ExecutionStage) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(1001),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("SpyPortEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                ports: vec![PortDeclaration::electrical()],
            }
        }
    }

    impl Equipment for SpyPortEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            // Record the electrical load state this equipment observes.
            self.telemetry
                .insert("observed_load_power_w", ports.electrical.load_power_w);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    /// The failing double writes `thermal_output_w` before it errors: the
    /// environment must keep the entry seeded at registration, never the
    /// failed step's output.
    fn assert_failed_output_not_snapshotted(dwelling: &Dwelling, id: EquipmentId) {
        let entry = dwelling
            .latest_env
            .equipment_core
            .get(&id)
            .expect("registration seeds every equipment's entry");
        assert_eq!(
            entry.flows.thermal_output_w, None,
            "the failed step's output must not be snapshotted; id={id:?}"
        );
    }

    /// The failure streaks are index-aligned with the equipment: a save
    /// whose streaks do not match the equipment is refused, never zipped
    /// short (which would drop equipment states from the checkpoint).
    #[test]
    fn save_checkpoint_refuses_streaks_misaligned_with_the_equipment() {
        let (_dir, toml_path) = temp_toml("save_checkpoint_misaligned_streaks");
        write_minimal_toml(&toml_path);
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        dwelling.step().expect("step succeeds");
        dwelling.save_checkpoint().expect("aligned streaks save");

        dwelling.consecutive_step_failures.push(0);
        assert!(matches!(
            dwelling.save_checkpoint(),
            Err(HaresError::InvalidState(_))
        ));
    }

    #[test]
    fn failed_equipment_step_prevents_snapshot_and_surfaces_warning() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let failing = FailingPortEquipment::new("FailingEq", ExecutionStage::Independent);
        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing)]);

        dwelling.run_timestep(false).expect("dwelling step");

        assert_failed_output_not_snapshotted(&dwelling, EquipmentId(999));

        // Warning must be pushed.
        assert!(
            dwelling
                .warnings
                .iter()
                .any(|w| w.message.contains("FailingEq")),
            "warning must contain failing equipment name; warnings: {:?}",
            dwelling.warnings
        );
    }

    #[test]
    fn failing_equipment_does_not_contaminate_downstream_equipment_ports() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        // Failing equipment writes 500 W to electrical port, then Err.
        let failing = FailingPortEquipment::new("FailingEq", ExecutionStage::Independent);
        // Spy observes the electrical port state when its step() is called.
        let spy = SpyPortEquipment::new("SpyEq", ExecutionStage::Electrical);

        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing), Box::new(spy)]);

        dwelling.run_timestep(false).expect("dwelling step");

        // After rollback, the spy should see 0 W from the failing equipment.
        // If rollback didn't happen, spy would see 500 W.
        assert_eq!(dwelling.equipment[1].descriptor().name, "SpyEq",);
        // The spy records observed_load_power_w in telemetry during step().
        let spy_observed = dwelling.equipment[1]
            .telemetry()
            .get("observed_load_power_w")
            .unwrap_or(-1.0);
        assert_eq!(
            spy_observed, 0.0,
            "spy should observe 0 W load power after rollback; got {}",
            spy_observed
        );
        assert!(
            dwelling
                .warnings
                .iter()
                .any(|w| w.message.contains("FailingEq")),
            "warning must contain failing equipment name"
        );
        assert_failed_output_not_snapshotted(&dwelling, EquipmentId(999));
        let spy_id = EquipmentId(1001);
        assert!(
            dwelling.latest_env.equipment_core.contains_key(&spy_id),
            "spy equipment core output must be snapshotted; id={:?}",
            spy_id
        );
    }

    #[test]
    fn failed_equipment_core_output_not_snapshotted_to_environment() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");

        let failing = FailingPortEquipment::new("FailingEq", ExecutionStage::Independent);
        let functional =
            FunctionalPortEquipment::new("FunctionalEq", 100.0, ExecutionStage::Independent);

        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing), Box::new(functional)]);

        dwelling.run_timestep(false).expect("dwelling step");

        assert_failed_output_not_snapshotted(&dwelling, EquipmentId(999));
        let functional_id = EquipmentId(1000);
        assert!(
            dwelling
                .latest_env
                .equipment_core
                .contains_key(&functional_id),
            "functional equipment's core output must be snapshotted; id={:?}",
            functional_id
        );
    }

    /// Equipment that follows a scripted outcome per step (`true` succeeds,
    /// `false` fails, every step after the script fails). A successful step
    /// books its electrical power and core_output; a failing one writes its
    /// port contribution first and then errors, so the rollback path runs
    /// with a committed core_output from an earlier step.
    struct FlakyPortEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        power_w: f64,
        outcomes: std::collections::VecDeque<bool>,
        /// Energy the internal state carries [J]: `stored_energy_j`'s
        /// reading. A step that will fail moves it first, the window the
        /// discarded-state-energy counter measures (the tank's standby
        /// pass mutating before the per-injection validation fails).
        state_energy_j: f64,
        /// Per-step state-energy deltas [J] when scripted (popped one per
        /// step, 0.0 once exhausted); `None` keeps the default +3600 J
        /// every step. Scripting negative deltas probes the signed
        /// counter's warn-once latch across canceling failures.
        state_energy_deltas: Option<std::collections::VecDeque<f64>>,
        ports: Vec<PortDeclaration>,
        heats_zone: bool,
        /// Book and claim the power as generation (the PV pose): the port
        /// receives a negative active power and the core output claims
        /// `ElectricPower::Generation`.
        generation: bool,
        /// Telemetry a successful step writes (key, value).
        step_telemetry: Vec<(&'static str, f64)>,
    }

    impl FlakyPortEquipment {
        fn new(name: &str, power_w: f64, outcomes: &[bool]) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(1002),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("FlakyPortEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::ELECTRIC,
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: {
                    let mut telemetry = Telemetry::default();
                    telemetry.insert("steps_taken", 0.0);
                    telemetry
                },
                core_output: CoreOutput::default(),
                power_w,
                outcomes: outcomes.iter().copied().collect(),
                state_energy_j: 0.0,
                state_energy_deltas: None,
                ports: vec![PortDeclaration::electrical()],
                heats_zone: false,
                generation: false,
                step_telemetry: Vec::new(),
            }
        }

        /// Carries `energy_j` of internal state energy from construction:
        /// `stored_energy_j`'s reading, moved again by every step (the
        /// tank's standby-then-validate window).
        fn with_state_energy(mut self, energy_j: f64) -> Self {
            self.state_energy_j = energy_j;
            self
        }

        /// Scripts the per-step state-energy deltas [J] (one per step, 0.0
        /// once exhausted; unscripted steps default to +3600 J).
        fn with_state_energy_deltas(mut self, deltas: &[f64]) -> Self {
            self.state_energy_deltas = Some(deltas.iter().copied().collect());
            self
        }

        fn with_id(mut self, id: u32) -> Self {
            self.descriptor.id = EquipmentId(id);
            self
        }

        /// An electric heater: it also delivers `power_w` of HVAC heating to
        /// zone 1 and reports it as `thermal_output_w`. It declares the
        /// pan heater power, the heat-pump-heater family's defining
        /// telemetry declaration (the defrost/ER columns' typed gate).
        fn heating_zone(mut self) -> Self {
            self.descriptor.end_use = EndUse::HVAC_HEATING;
            self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC
                | CoreCapabilities::THERMAL
                | CoreCapabilities::HAS_SPEED;
            self.descriptor
                .telemetry_fields
                .push(TelemetryField::power_kw(
                    tk::PAN_HEATER_KW,
                    "Minisplit pan/crankcase heater power",
                ));
            self.core_output.state.speed_index = Some(0);
            let compressor_w = self.power_w;
            self.ports.push(PortDeclaration::thermal(ZoneId(1)));
            self.heats_zone = true;
            self.writes_telemetry(&[
                (tk::DEFROST_CYCLE_STATE, 1.0),
                (tk::SUPPLY_TEMP_C, 35.0),
                (tk::RETURN_TEMP_C, 21.0),
                (tk::MIN_ON_TIME_S, 300.0),
                (tk::MIN_OFF_TIME_S, 240.0),
                (tk::SUPPLY_AIR_TEMP_C, 38.0),
                (tk::COMPRESSOR_KW, compressor_w),
            ])
        }

        /// Each successful step writes `values` into these telemetry keys.
        fn writes_telemetry(mut self, values: &[(&'static str, f64)]) -> Self {
            for &(key, value) in values {
                self.telemetry.insert(key, 0.0);
                self.step_telemetry.push((key, value));
            }
            self
        }

        /// A battery charging at `power_w` with a fixed state of charge.
        fn battery(mut self) -> Self {
            self.descriptor.end_use = EndUse::BATTERY;
            self.descriptor.core_capabilities =
                CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_SOC;
            self.core_output.state.soc =
                Some(hares_types::Soc::try_from(0.5).expect("valid state of charge"));
            self
        }

        /// An EV: the EV end use (the EV column family's gate) with the
        /// storage capability, a published state of charge and the four
        /// static EV telemetry keys the `ev_capacity_degraded` gate reads
        /// (fade 0, pack at the derate model's reference 25 °C, so the
        /// usable capacity is rated · 1.001), like the real EV's.
        fn ev(mut self) -> Self {
            self.descriptor.end_use = EndUse::EV;
            self.descriptor.core_capabilities =
                CoreCapabilities::ELECTRIC | CoreCapabilities::HAS_SOC;
            self.core_output.state.soc =
                Some(hares_types::Soc::try_from(0.5).expect("valid state of charge"));
            self.writes_telemetry(&[
                (tk::CAPACITY_KWH, 60.06),
                (tk::CAPACITY_KWH_RATED, 60.0),
                (tk::CAPACITY_FADE_PCT, 0.0),
                (tk::BATTERY_TEMP_C, 25.0),
            ])
        }

        /// A PV system: the PV end use (the PV column family's gate) and
        /// the generation pose the end use carries (the electrical
        /// summary's PV observation rejects PV equipment drawing power),
        /// so the probe books its power as generation.
        fn pv(mut self) -> Self {
            self.descriptor.end_use = EndUse::PV;
            self.power_w = -self.power_w;
            self.generation = true;
            self
        }

        fn book(&self, ports: &mut PortSlots) -> std::result::Result<(), HaresError> {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: self.power_w,
                reactive_power_var: 0.0,
                bus_id: BusId::MAIN,
                switchover_unserved_w: 0.0,
            })?;
            if self.heats_zone {
                ports.accumulate(&PortContribution::Thermal {
                    zone: ZoneId(1),
                    sensible_gain_w: self.power_w,
                    radiant_gain_w: 0.0,
                    latent_gain_w: 0.0,
                    category: ThermalCategory::HvacHeating,
                })?;
            }
            Ok(())
        }
    }

    impl Equipment for FlakyPortEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            let steps_taken = self.telemetry.get("steps_taken").unwrap_or(0.0);
            self.telemetry.set("steps_taken", steps_taken + 1.0);
            // The state mutates before the step's outcome is known (the
            // tank's standby pass runs before the per-injection
            // validation can fail): a failing step keeps this move while
            // the port draw is rolled back. The delta is scripted per
            // step when the probe scripts one (canceling-failure
            // probes), else the default +3600 J.
            let state_delta_j = match &mut self.state_energy_deltas {
                Some(deltas) => deltas.pop_front().unwrap_or(0.0),
                None => 3600.0,
            };
            self.state_energy_j += state_delta_j;
            self.book(ports)?;
            if !self.outcomes.pop_front().unwrap_or(false) {
                return Err(HaresError::Equipment("simulated step failure".to_string()));
            }
            self.core_output.flows.electric_w = if self.generation {
                Some(hares_types::ElectricPower::generation(-self.power_w)?)
            } else {
                Some(hares_types::ElectricPower::consumption(self.power_w)?)
            };
            if self.heats_zone {
                self.core_output.flows.thermal_output_w = Some(self.power_w);
                self.core_output.state.speed_index = Some(2);
            }
            for &(key, value) in &self.step_telemetry {
                self.telemetry.set(key, value);
            }
            Ok(())
        }

        fn stored_energy_j(&self) -> Option<f64> {
            Some(self.state_energy_j)
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }
    }

    fn dwelling_with(equipment: FlakyPortEquipment) -> Dwelling {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(&mut dwelling, vec![Box::new(equipment)]);
        dwelling
    }

    /// A tolerated equipment step failure must reconcile the electrical
    /// accounting: the rollback removes the failed equipment's port
    /// contributions, so its stale core_output power must not be summed
    /// against the solver total.
    #[test]
    fn tolerated_step_failure_reconciles_the_electrical_sum() {
        let mut dwelling = dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[true]));

        // Step 1: the equipment succeeds and books 500 W.
        dwelling.run_timestep(false).expect("first dwelling step");

        // Step 2: the equipment writes its port contribution, then fails. The
        // step is tolerated (rollback + warning); the electrical consistency
        // check must see the same equipment set on both sides: the sum skips
        // the failed equipment exactly as the rolled-back ports do.
        dwelling
            .run_timestep(false)
            .expect("a tolerated equipment failure must not desync the electrical sum");

        assert_eq!(dwelling.health.port_rollbacks, 1, "the failure is counted");
        assert!(
            dwelling
                .warnings
                .iter()
                .any(|w| w.message.contains("FlakyEq")),
            "the failure stays loud as a warning; warnings: {:?}",
            dwelling.warnings.iter().collect::<Vec<_>>()
        );
    }

    /// A tolerated equipment-step failure's kept state mutation is
    /// counted: the rollback restores the port contributions (the metered
    /// draw disappears from the accounts) while the equipment's internal
    /// state keeps the mutation it committed before erroring, so the
    /// state's energy delta across the failed step is energy the step's
    /// accounts no longer explain. `RunHealth::discarded_state_energy_wh`
    /// carries the delta and the run's first event is warned naming the
    /// equipment and the energy.
    #[test]
    fn tolerated_step_failure_counts_the_state_energy_the_rollback_cannot_account() {
        let mut dwelling = dwelling_with(
            FlakyPortEquipment::new("FlakyTank", 500.0, &[true]).with_state_energy(9_000.0),
        );
        // The default budget ends the run at the second consecutive
        // failure; the counter's accumulation needs two tolerated ones.
        dwelling.sim_config.max_consecutive_step_failures = 4;

        // Step 1: the equipment succeeds and its state energy moves with it
        // (committed, accounted: no discarded energy).
        dwelling.run_timestep(false).expect("first dwelling step");
        assert_eq!(
            dwelling.health.port_rollbacks, 0,
            "the first step commits normally"
        );
        assert_eq!(
            dwelling.health.discarded_state_energy_wh, 0.0,
            "a committed step discards nothing"
        );

        // Step 2: the equipment moves its state (3600 J) then fails. The
        // rollback restores the ports; the state keeps the move. The
        // counter carries the state's energy delta (3600 J = 1 Wh) and
        // the first event is warned naming the equipment and the energy.
        dwelling
            .run_timestep(false)
            .expect("a tolerated equipment failure must not end the run");

        assert_eq!(dwelling.health.port_rollbacks, 1, "the failure is counted");
        assert!(
            (dwelling.health.discarded_state_energy_wh - 1.0).abs() < 1e-9,
            "the kept state mutation's energy is counted: {} Wh",
            dwelling.health.discarded_state_energy_wh
        );
        let warned = dwelling
            .warnings
            .iter()
            .find(|w| w.message.contains("state energy"))
            .expect("the first discarded-state event is warned");
        assert!(
            warned.message.contains("FlakyTank") && warned.message.contains("1.000000 Wh"),
            "the warning names the equipment and the energy: {}",
            warned.message
        );

        // A second failure only bumps the counter (the first event was
        // the warned one).
        dwelling
            .run_timestep(false)
            .expect("a second tolerated failure");
        assert!(
            (dwelling.health.discarded_state_energy_wh - 2.0).abs() < 1e-9,
            "each failure's delta accumulates: {} Wh",
            dwelling.health.discarded_state_energy_wh
        );
        assert_eq!(
            dwelling
                .warnings
                .iter()
                .filter(|w| w.message.contains("state energy"))
                .count(),
            1,
            "only the run's first event is warned"
        );
    }

    /// The EV's mutate-then-fail window is counted: the EV moves its SoC in
    /// `apply_soc_and_thermal` and only then runs `update_degradation`, whose
    /// guards can fail the step, so a tolerated EV failure keeps a moved
    /// charge the rollback cannot account for. The EV reports its stored
    /// energy (the battery reporter's convention), so the discarded counter
    /// carries the delta in signed Wh, bit-faithful, instead of silently
    /// missing it.
    #[test]
    fn tolerated_ev_step_failure_counts_the_soc_energy_the_rollback_cannot_account() {
        let mut dwelling = bestest_dwelling();
        // A real EV driven out of the degradation model's temperature
        // envelope ([-100, +130] °C) by its own 5 kW pack heater while a
        // binding 6 kW power setpoint keeps a small charge leg alive: step 1
        // succeeds (the pack lands inside the envelope, a core output with
        // SOC is published), the heater's per-step rise crosses the envelope
        // on a later step and `update_degradation` fails it while the SoC is
        // still moving (the charge leg and the heater share the setpoint's
        // budget). UA 0 pins the pack temperature to the heater's rise (no
        // ambient relaxation), so the failure repeats identically and the
        // SoC keeps moving every remaining step until the target.
        let config: hares_equipment::EvConfig = serde_json::from_value(serde_json::json!({
            "capacity_j": 216000000.0,
            "max_charging_power_w": 7200.0,
            "initial_soc": 0.5,
            "battery_temp_c": 110.0,
            "ua_w_per_k": 0.0,
            "heater_power_w": 5000.0,
            "heater_threshold_c": 200.0,
        }))
        .expect("minimal EvConfig");
        let config = EquipmentConfig::from_typed("HotEv".to_string(), "EV".to_string(), config)
            .expect("typed EV config");
        let mut ev = EquipmentRegistry::new()
            .create("EV", config.clone())
            .expect("create EV");
        ev.init(&config, &dwelling.latest_env).expect("init EV");
        dwelling.add_equipment(ev).expect("add EV");
        // The binding setpoint: below the 7.2 kW EVSE rating, above the
        // heater's AC equivalent (5 kW / 0.9), so the charge leg keeps its
        // remainder and the SoC moves in every step.
        dwelling.apply_control(
            "HotEv",
            ControlSignal::PowerSetpoint {
                active_power_w: 6000.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
        );

        let ev_idx = dwelling
            .equipment()
            .iter()
            .position(|e| e.descriptor().name == "HotEv")
            .expect("the EV is registered");

        // Step 1 must commit (the soc_bounds invariant reads a published
        // core output; a first-step failure would end the run instead of
        // tolerating it).
        dwelling
            .run_timestep(false)
            .expect("the first EV step commits");
        assert_eq!(
            dwelling.health.port_rollbacks, 0,
            "the first step lands inside the envelope"
        );

        // Run to the first tolerated failure: the pack leaves the envelope
        // while the charge leg is still moving the SoC.
        let mut pre_j = None;
        for _ in 0..10 {
            pre_j =
                Some(dwelling.equipment()[ev_idx].stored_energy_j().expect(
                    "the EV reports its stored energy (the battery reporter's convention)",
                ));
            dwelling
                .run_timestep(false)
                .expect("a tolerated EV failure must not end the run");
            if dwelling.health.port_rollbacks == 1 {
                break;
            }
        }
        assert_eq!(
            dwelling.health.port_rollbacks, 1,
            "the EV's step failed and was rolled back"
        );
        let kept_j = dwelling.equipment()[ev_idx]
            .stored_energy_j()
            .expect("the EV still reports its stored energy after the rollback");
        // The SoC moved (the charge leg) before the degradation error path
        // failed the step; the rollback restored the ports but kept the
        // charge.
        let discarded_wh = (kept_j - pre_j.unwrap()) / 3600.0;
        assert!(
            discarded_wh > 0.0,
            "the EV's stored energy moved in the failed step: {discarded_wh} Wh"
        );
        // f64-faithful: the counter's accumulation is exactly this delta in
        // Wh (the same arithmetic `count_discarded_state_energy` runs).
        assert_eq!(
            dwelling.health.discarded_state_energy_wh.to_bits(),
            discarded_wh.to_bits(),
            "the kept SoC energy is counted, signed Wh, bit-faithful: expected \
             {discarded_wh} Wh, counted {} Wh",
            dwelling.health.discarded_state_energy_wh
        );
        let warned = dwelling
            .warnings
            .iter()
            .find(|w| w.message.contains("state energy"))
            .expect("the first discarded-state event is warned");
        assert!(
            warned.message.contains("HotEv"),
            "the warning names the EV: {}",
            warned.message
        );
    }

    /// The discarded-state-energy warning warns once per run on an explicit
    /// latch, not on the counter's zero: two tolerated failures whose signed
    /// deltas cancel exactly (+1 Wh then -1 Wh) return the counter to exactly
    /// 0.0, and a later failure must stay silent (the run's first event was
    /// already warned). Keyed on the counter reading exactly 0.0, that later
    /// failure re-warns a warning the run already carried.
    #[test]
    fn discarded_state_energy_warns_once_across_canceling_failures() {
        let mut dwelling = dwelling_with(
            FlakyPortEquipment::new("CancelingProbe", 0.0, &[true, false, false, false])
                .with_state_energy_deltas(&[0.0, 3600.0, -3600.0, 3600.0]),
        );
        // Three consecutive tolerated failures: raise the budget above them.
        dwelling.sim_config.max_consecutive_step_failures = 4;

        // Step 1 commits (its 0 J move is accounted, nothing discarded).
        // Steps 2 to 4 fail and are tolerated: +1 Wh, then -1 Wh (the
        // counter returns to exactly 0.0), then +1 Wh.
        dwelling
            .run_timestep(false)
            .expect("the first step commits");
        for step in 2..=4 {
            dwelling
                .run_timestep(false)
                .expect("a tolerated failure must not end the run");
            assert_eq!(
                dwelling.health.port_rollbacks,
                step - 1,
                "step {step}'s failure is tolerated and counted"
            );
        }
        assert_eq!(
            dwelling.health.discarded_state_energy_wh.to_bits(),
            1.0f64.to_bits(),
            "the canceling pair sums to exactly 0.0 and the later event lands: {} Wh",
            dwelling.health.discarded_state_energy_wh
        );
        assert_eq!(
            dwelling
                .warnings
                .iter()
                .filter(|w| w.message.contains("state energy"))
                .count(),
            1,
            "the run's first event is the only warned one: the later event \
             must not re-warn across the canceling pair"
        );
    }

    /// The HVAC thermal check skips a heater whose step failed: its rolled-back
    /// port delivered nothing while its core_output still holds the last
    /// committed heat.
    #[test]
    fn tolerated_heater_failure_reconciles_the_hvac_thermal_sum() {
        let mut dwelling =
            dwelling_with(FlakyPortEquipment::new("FlakyHeater", 500.0, &[true]).heating_zone());
        dwelling.run_timestep(false).expect("the heater succeeds");
        dwelling
            .run_timestep(false)
            .expect("a tolerated heater failure must not desync the zone thermal sum");
        assert_eq!(dwelling.health.port_rollbacks, 1);
    }

    #[test]
    fn consecutive_failures_beyond_the_budget_end_the_run() {
        let mut dwelling = dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[true]));
        dwelling
            .run_timestep(false)
            .expect("the equipment succeeds");
        dwelling
            .run_timestep(false)
            .expect("one failure is within the default budget");
        let err = dwelling
            .run_timestep(false)
            .expect_err("a second consecutive failure ends the run");
        let msg = err.to_string();
        assert!(
            msg.contains("FlakyEq") && msg.contains("2 consecutive steps"),
            "{msg}"
        );
        assert_eq!(dwelling.health.port_rollbacks, 2);
    }

    /// A failed step's row reports no flow for the failed heater (its own
    /// power and compressor columns, and its share of the end-use
    /// aggregate), while its state columns keep the committed state.
    #[test]
    fn a_failed_step_records_no_flow_and_keeps_the_committed_state() {
        let (_dir, toml_path) = temp_toml("failed_step_row");
        let csv_path = toml_path.with_extension("csv");
        fs::write(
            &toml_path,
            format!(
                r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1
master_seed = 0

[[simulation.reports]]
name = "frame"
selection = {{ verbosity = 8 }}
destination = "memory"

[[simulation.reports]]
name = "file"
selection = {{ verbosity = 8 }}
destination = {{ csv = {{ path = "{}" }} }}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#,
                csv_path.display()
            ),
        )
        .expect("write TOML");
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        let heater = "Heat Pump Heater";
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new(heater, 500.0, &[true]).heating_zone(),
            ))
            .expect("register the equipment");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("EV", 300.0, &[true])
                    .with_id(1004)
                    .ev()
                    .writes_telemetry(&[(tk::CONNECTION_STATE, 1.0), (tk::CHARGING_LEVEL, 2.0)]),
            ))
            .expect("register the EV");
        dwelling
            .add_equipment(Box::new(
                FlakyPortEquipment::new("PV", 200.0, &[true])
                    .with_id(1005)
                    .pv()
                    .writes_telemetry(&[(tk::IRRADIANCE_W_M2, 640.0), (tk::DC_POWER_KW, 200.0)]),
            ))
            .expect("register the PV");
        dwelling.step().expect("the equipment succeeds");
        dwelling
            .step()
            .expect("one failure is within the default budget");

        use arrow::array::Array as _;
        let recorded = |column: &str| -> Vec<(f64, bool)> {
            let mut cells = Vec::new();
            for batch in dwelling.flushed_batches() {
                let values = batch
                    .column_by_name(column)
                    .unwrap_or_else(|| panic!("the frame has a {column} column"))
                    .as_any()
                    .downcast_ref::<arrow::array::Float64Array>()
                    .expect("numeric columns are f64");
                cells
                    .extend((0..values.len()).map(|row| (values.value(row), values.is_valid(row))));
            }
            cells
        };
        // The PV's irradiance is the absorbed (soiled, capacity-weighted)
        // irradiance its step computes, an output of the step like its
        // power: a failed step computed none. Nullable flow cells stay
        // null; non-nullable flows and aggregates carry a valid zero.
        for (flow, delivered, failed_valid) in [
            (format!("{heater} {ELECTRIC_POWER_SUFFIX}"), 0.5, true),
            (format!("{heater} {COMPRESSOR_POWER_KW_SUFFIX}"), 0.5, false),
            (
                end_use_electric_power_column(&EndUse::HVAC_HEATING),
                0.5,
                true,
            ),
            (format!("PV {PV_IRRADIANCE_SUFFIX}"), 640.0, false),
            (format!("PV {PV_DC_POWER_SUFFIX}"), 0.2, false),
        ] {
            assert_eq!(
                recorded(&flow),
                vec![(delivered, true), (0.0, failed_valid)],
                "{flow}"
            );
        }
        assert_eq!(
            recorded("HVAC Duct Losses (W)"),
            vec![(0.0, true); 2],
            "the aggregate's zero stays valid across the failed step"
        );
        for (column, committed) in [
            (format!("{heater} {SPEED_SUFFIX}"), 2.0),
            (format!("{heater} {DEFROST_STATE_SUFFIX}"), 1.0),
            (format!("{heater} {SUPPLY_TEMP_SUFFIX}"), 35.0),
            (format!("{heater} {RETURN_TEMP_SUFFIX}"), 21.0),
            (format!("{heater} {MIN_ON_TIME_SUFFIX}"), 300.0),
            (format!("{heater} {MIN_OFF_TIME_SUFFIX}"), 240.0),
            (format!("{heater} {SUPPLY_AIR_TEMP_SUFFIX}"), 38.0),
            (format!("EV {EV_CONNECTION_STATE_SUFFIX}"), 1.0),
            (format!("EV {EV_CHARGING_LEVEL_SUFFIX}"), 2.0),
        ] {
            assert_eq!(recorded(&column), vec![(committed, true); 2], "{column}");
        }
    }

    /// The envelope-resolution stage belongs to the domain solvers: no
    /// stage loop steps equipment there, so registering one is rejected
    /// rather than leaving it silently never stepped.
    #[test]
    fn equipment_in_the_envelope_resolution_stage_is_rejected_at_registration() {
        let mut dwelling = bestest_dwelling();
        let mut unsteppable = FlakyPortEquipment::new("Unsteppable", 500.0, &[]);
        unsteppable.descriptor.stage = ExecutionStage::EnvelopeResolution;
        unsteppable.descriptor.id = EquipmentId(0);
        let err = dwelling
            .add_equipment(Box::new(unsteppable))
            .expect_err("no stage loop steps envelope-resolution equipment");
        assert!(err.to_string().contains("EnvelopeResolution"), "{err}");
        assert!(
            dwelling
                .equipment
                .iter()
                .all(|eq| eq.descriptor().name != "Unsteppable")
        );

        let mut replacement = FlakyPortEquipment::new("Unsteppable", 500.0, &[]);
        replacement.descriptor.stage = ExecutionStage::EnvelopeResolution;
        replacement.descriptor.id = EquipmentId(0);
        let existing = dwelling.equipment[0].descriptor().name.clone();
        assert!(
            dwelling
                .replace_equipment(&existing, Box::new(replacement))
                .is_err(),
            "replacement is held to the same rule"
        );
    }

    fn pv_spec(tilt_deg: Option<f64>, resolution_deg: Option<f64>) -> hares_input::EquipmentSpec {
        let config = hares_equipment::PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w: 5000.0,
            tilt_deg,
            azimuth_deg: Some(200.0),
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            power_factor: None,
            surface_resolution_deg: resolution_deg,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: None,
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        };
        hares_input::hpxml::build_typed_spec(
            "PV".to_string(),
            FuelType::Electric,
            config,
            &hares_input::DefaultsStore::empty(),
        )
        .expect("PV spec")
    }

    /// The roof-attachment guard sees an explicit null on the instance
    /// layer without treating it as a class-wide detachment.
    #[test]
    fn instance_null_attachment_is_visible_to_the_roof_guard() {
        let mut targeted = pv_spec(Some(27.0), None);
        targeted.instance_name = Some("PV #2".to_string());
        let mut sibling = pv_spec(Some(27.0), None);
        sibling.instance_name = Some("PV #1".to_string());
        let overrides = serde_json::json!({"PV #2": {"attached_boundary_id": null}});

        assert!(
            override_sets_attached_boundary_id(&overrides, &targeted, &[])
                .expect("the instance layer resolves")
        );
        assert!(
            !override_sets_attached_boundary_id(&overrides, &sibling, &[])
                .expect("the sibling's layers resolve")
        );
    }

    /// A PV without a tilt has none to register: before, it silently became
    /// 20°, which matched neither the input nor the PV's own fallback.
    #[test]
    fn a_pv_surface_without_a_tilt_is_a_missing_input() {
        let mut dwelling = bestest_dwelling();
        let err = register_pv_surfaces(
            &[pv_spec(None, None)],
            &mut dwelling.environment,
            &Value::Object(Map::new()),
        )
        .expect_err("no tilt, no surface");
        assert!(
            matches!(err, HaresError::MissingInput { ref field, .. } if field == "tilt_deg"),
            "{err}"
        );
    }

    /// The registered surface is the one the PV reads: its configured
    /// resolution, not a fixed 5°.
    #[test]
    fn a_pv_surface_follows_the_configured_resolution() {
        let mut dwelling = bestest_dwelling();
        register_pv_surfaces(
            &[pv_spec(Some(27.0), Some(1.0))],
            &mut dwelling.environment,
            &Value::Object(Map::new()),
        )
        .expect("registers");
        let expected =
            hares_equipment::pv::surface_id_for_orientation(27.0, 200.0, 1.0).expect("valid");
        assert!(
            dwelling
                .environment
                .surface_geometry()
                .iter()
                .any(|s| s.surface_id == expected)
        );
    }

    /// The budget error ends the run: every later step returns it without
    /// stepping any equipment again, so nothing is stepped twice for one
    /// timestep.
    #[test]
    fn the_run_stays_ended_after_the_failure_budget_error() {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(
            &mut dwelling,
            vec![
                Box::new(FlakyPortEquipment::new("Steady", 500.0, &[true; 10]).with_id(1003)),
                Box::new(FlakyPortEquipment::new(
                    "Flaky",
                    300.0,
                    &[true, false, false, true],
                )),
            ],
        );
        dwelling.run_timestep(false).expect("both succeed");
        dwelling
            .run_timestep(false)
            .expect("one failure is tolerated");
        let ended = dwelling
            .run_timestep(false)
            .expect_err("the second consecutive failure ends the run")
            .to_string();
        let steady_steps = |d: &Dwelling| d.equipment[0].telemetry().get("steps_taken");
        assert_eq!(steady_steps(&dwelling), Some(3.0));
        for _ in 0..2 {
            let again = dwelling
                .run_timestep(false)
                .expect_err("the run has ended")
                .to_string();
            assert!(again.contains(&ended), "{again}");
            assert_eq!(steady_steps(&dwelling), Some(3.0));
        }
        let refused = dwelling
            .save_checkpoint()
            .expect_err("a half-stepped dwelling is not a resumable state")
            .to_string();
        assert!(refused.contains(&ended), "{refused}");
    }

    /// After a failed step the reported output carries no stale power: its
    /// flows read zero, while its state stays the committed one.
    #[test]
    fn a_failed_step_reports_no_flow_and_the_committed_state() {
        let mut dwelling =
            dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[true]).battery());
        dwelling
            .run_timestep(false)
            .expect("the equipment succeeds");
        let committed = dwelling.reported_core_output(0);
        assert_eq!(
            committed.flows.electric_w.map(|e| e.net_consumption_w()),
            Some(500.0)
        );
        dwelling
            .run_timestep(false)
            .expect("one failure is within the default budget");
        let reported = dwelling.reported_core_output(0);
        assert_eq!(
            reported.flows.electric_w.map(|e| e.net_consumption_w()),
            Some(0.0)
        );
        assert_eq!(reported.state, committed.state);
        assert!(reported.state.soc.is_some());
    }

    /// A full checkpoint restore replaces every piece of the half-stepped
    /// state, so it resumes an ended run; the partial building-state restore
    /// keeps the half-stepped equipment and is refused.
    #[test]
    fn a_checkpoint_restore_resumes_an_ended_run() {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(
            &mut dwelling,
            vec![
                Box::new(FlakyPortEquipment::new("Steady", 500.0, &[true; 10]).with_id(1003)),
                Box::new(FlakyPortEquipment::new(
                    "Flaky",
                    300.0,
                    &[true, false, false, true],
                )),
            ],
        );
        let start = dwelling.save_checkpoint().expect("checkpoint at the start");
        dwelling.run_timestep(false).expect("both succeed");
        dwelling
            .run_timestep(false)
            .expect("one failure is tolerated");
        let ended = dwelling
            .run_timestep(false)
            .expect_err("the second consecutive failure ends the run")
            .to_string();

        let refused = dwelling
            .restore_building_state(&start)
            .expect_err("a partial restore leaves the half-stepped equipment")
            .to_string();
        assert!(refused.contains(&ended), "{refused}");

        dwelling
            .load_checkpoint(start)
            .expect("a full restore resumes the run");
        assert_eq!(dwelling.clock.current_step(), 0);
        dwelling
            .run_timestep(false)
            .expect("the restored run steps, with no contribution left from the ended step");
    }

    /// A load replaces the failed step's state, so the restored equipment
    /// reports its output again before the next step.
    #[test]
    fn a_checkpoint_load_clears_the_failed_step_flags() {
        let mut dwelling = dwelling_with(FlakyPortEquipment::new("FlakyEq", 300.0, &[true]));
        let start = dwelling.save_checkpoint().expect("checkpoint at the start");
        dwelling
            .run_timestep(false)
            .expect("the equipment succeeds");
        dwelling
            .run_timestep(false)
            .expect("one failure is within the default budget");
        assert_eq!(
            dwelling.reported_core_output(0).flows.electric_w,
            Some(hares_types::ElectricPower::Consumption(0.0))
        );
        dwelling.load_checkpoint(start).expect("load");
        assert_eq!(
            dwelling.reported_core_output(0).flows.electric_w,
            Some(hares_types::ElectricPower::Consumption(300.0)),
            "the restored equipment reports its output"
        );
    }

    #[test]
    fn a_zero_budget_tolerates_no_failure() {
        let mut dwelling = dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[]));
        dwelling.sim_config.max_consecutive_step_failures = 0;
        let err = dwelling
            .run_timestep(false)
            .expect_err("the first failure exceeds a zero budget");
        assert!(err.to_string().contains("1 consecutive steps"), "{err}");
    }

    #[test]
    fn the_failure_streak_survives_a_checkpoint() {
        let mut continuous = dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[true]));
        continuous
            .run_timestep(false)
            .expect("the equipment succeeds");
        continuous
            .run_timestep(false)
            .expect("one failure is within the default budget");
        let checkpoint = continuous.save_checkpoint().expect("save checkpoint");

        let mut restored = dwelling_with(FlakyPortEquipment::new("FlakyEq", 500.0, &[]));
        restored
            .load_checkpoint(checkpoint)
            .expect("restore checkpoint");
        continuous
            .run_timestep(false)
            .expect_err("the continuous run ends at the second consecutive failure");
        restored
            .run_timestep(false)
            .expect_err("the restored run ends at the same step");
    }

    // ── Checkpoints carry billing, metrics, reports, health and warnings ──

    /// A bestest dwelling carrying one flaky test equipment whose step
    /// outcomes are `outcomes`.
    fn flaky_bestest(outcomes: &[bool]) -> Dwelling {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(
                FlakyPortEquipment::new("Flaky", 300.0, outcomes).with_id(1003),
            )],
        );
        dwelling
    }

    /// A restored run's health counters continue the interrupted run's: a
    /// rollback on one step before the checkpoint and one after report 2.
    #[test]
    fn restore_resumes_health_counters() {
        // A tolerated step failure returns Ok and counts one rollback;
        // the budget ends the run only on consecutive failures.
        let mut continuous = flaky_bestest(&[false, true, false]);
        let mut interrupted = flaky_bestest(&[false, true, false]);
        continuous
            .run_timestep(false)
            .expect("the failed step tolerates");
        interrupted
            .run_timestep(false)
            .expect("the failed step tolerates");
        assert_eq!(interrupted.health().port_rollbacks, 1);
        continuous
            .run_timestep(false)
            .expect("the second step succeeds");
        interrupted
            .run_timestep(false)
            .expect("the second step succeeds");
        let checkpoint = interrupted.save_checkpoint().expect("checkpoint");

        let mut resumed = flaky_bestest(&[false, true, false]);
        resumed.load_checkpoint(checkpoint).expect("restore");
        resumed
            .run_timestep(false)
            .expect("the failed step tolerates");
        continuous
            .run_timestep(false)
            .expect("the failed step tolerates");

        assert_eq!(
            resumed.health().port_rollbacks,
            2,
            "one rollback before the checkpoint and one after restore"
        );
        assert_eq!(
            continuous.health().port_rollbacks,
            2,
            "the uninterrupted run reports the same two"
        );
    }

    /// A test actor that sends an out-of-bounds control signal on the
    /// steps the dwelling's clock has reached in `bad_at`: one rejection
    /// and one warning per such step.
    struct SignallingActor {
        name: String,
        bad_at: Vec<u64>,
        bad_calls: u64,
    }

    impl crate::Actor for SignallingActor {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(&mut self, _env: &hares_types::EnvironmentState, out: &mut Vec<DispatchRequest>) {
            if self.bad_at.contains(&self.bad_calls) {
                out.push(DispatchRequest {
                    target: DispatchTarget::ByName(std::sync::Arc::from("Load")),
                    signal: ControlSignal::SOCTarget {
                        target_soc: 1.5,
                        min_soc: None,
                        max_soc: None,
                    },
                    priority: PriorityTier::Schedule,
                });
            }
            self.bad_calls += 1;
        }
    }

    #[test]
    fn restore_resumes_warnings() {
        // The continuous run warns on steps 2 and 4; the interrupted run
        // warns on step 2, checkpoints after 3, and the resumed run warns
        // on the post-restore step. Every run drains per step (the gym's
        // pattern), so the pending buffer is empty at the checkpoint.
        let build = |bad_at: &[u64]| {
            let mut dwelling = bestest_dwelling();
            let mut eq = TestEquipment::new(
                "Load",
                ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
            );
            eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
                .expect("init Load");
            replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);
            dwelling
                .add_actor(Box::new(SignallingActor {
                    name: "Signaller".to_string(),
                    bad_at: bad_at.to_vec(),
                    bad_calls: 0,
                }))
                .expect("add the actor");
            dwelling
        };
        let run_with_drains = |dwelling: &mut Dwelling, steps: u64| -> Vec<Warning> {
            let mut drained = Vec::new();
            for _ in 0..steps {
                dwelling.run_timestep(false).expect("step");
                drained.extend(dwelling.take_warnings());
            }
            drained
        };

        let mut continuous = build(&[1, 3]);
        run_with_drains(&mut continuous, 4);
        let continuous_result = continuous.finish().expect("the continuous run finishes");

        let mut interrupted = build(&[1]);
        run_with_drains(&mut interrupted, 3);
        let checkpoint = interrupted.save_checkpoint().expect("checkpoint");

        let mut resumed = build(&[0]);
        resumed.load_checkpoint(checkpoint).expect("restore");
        // The drain right after the restore: the pre-checkpoint warning is
        // in the run record, not the pending drain, so the drain returns
        // nothing until the post-restore step warns.
        assert!(
            resumed.take_warnings().is_empty(),
            "the restore carries no undrained warning"
        );
        run_with_drains(&mut resumed, 1);
        let resumed_result = resumed.finish().expect("the resumed run finishes");

        assert_eq!(
            continuous_result.warnings, resumed_result.warnings,
            "the resumed run's warning record equals the uninterrupted run's"
        );
        assert_eq!(
            continuous_result.warnings_dropped, resumed_result.warnings_dropped,
            "the dropped counts agree"
        );
        assert!(
            !continuous_result.warnings.is_empty(),
            "the run's out-of-bounds signals warned"
        );
        let warned_steps: std::collections::HashSet<_> = continuous_result
            .warnings
            .iter()
            .filter_map(|warning| warning.step_index)
            .collect();
        assert_eq!(
            warned_steps.len(),
            2,
            "the record holds one step's warning before the checkpoint and one after, however many entries a rejection emits"
        );
    }

    /// A run stepped past a checkpoint, restored to it, holds the
    /// checkpoint step's memory rows: the rows recorded after the
    /// checkpoint are discarded.
    #[test]
    fn restore_truncates_memory_results_to_checkpoint_step() {
        let memory_reports = || {
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Memory,
            }]
        };
        let mut past = bestest_with_reports(memory_reports());
        let mut twin = bestest_with_reports(memory_reports());
        for _ in 0..5 {
            past.step().expect("step");
            twin.step().expect("step");
        }
        let checkpoint = twin.save_checkpoint().expect("checkpoint at step 5");
        for _ in 0..5 {
            past.step().expect("step");
        }
        assert_eq!(past.recorded_rows(), Some(10));

        past.load_checkpoint(checkpoint).expect("restore");
        assert_eq!(
            past.recorded_rows(),
            Some(5),
            "the memory rows after the checkpoint step are discarded"
        );
        assert_eq!(
            past.recorders[0].buffered_rows(),
            5,
            "the five rows before the checkpoint step remain, buffered as they were"
        );
        let batch_rows: usize = past.recorders[0]
            .flushed_batches()
            .iter()
            .map(|batch| batch.num_rows())
            .sum();
        assert_eq!(batch_rows, 0, "no batch was flushed below the chunk size");
    }

    /// A bestest dwelling carrying one report per `specs`.
    fn bestest_with_reports(specs: Vec<hares_input::ReportSpec>) -> Dwelling {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        Dwelling::from_toml_config_with_reports(&base_path, Some(specs)).expect("build bestest")
    }

    /// A checkpoint whose run wrote a file report is refused by a
    /// restoring dwelling that writes one, naming the report, and the
    /// refused restore changes nothing: the run steps on with its own rows.
    #[test]
    fn restore_with_file_destination_is_a_typed_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let csv_reports = || {
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Csv {
                    path: tmp.path().join("frame.csv"),
                    overwrite: true,
                },
            }]
        };
        let mut source = bestest_with_reports(csv_reports());
        for _ in 0..3 {
            source.run_timestep(false).expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restoring = bestest_with_reports(csv_reports());
        restoring.run_timestep(false).expect("step");
        let rows_before = restoring.recorded_rows();

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("a file-destination report refuses the restore");
        assert!(
            err.to_string().contains("frame"),
            "the refusal names the report: {err}"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// The Parquet and callback arms of the destination refusal (the CSV
    /// arm is the test above; all three ride the one destination
    /// check): a checkpoint whose run wrote to either is refused by a
    /// restoring dwelling that writes to it, naming the report, and the
    /// refused restore changes nothing: the run steps on with its own
    /// rows.
    #[test]
    fn restore_with_parquet_destination_is_a_typed_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let parquet_reports = || {
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Parquet {
                    path: tmp.path().join("frame.parquet"),
                    overwrite: true,
                },
            }]
        };
        let mut source = bestest_with_reports(parquet_reports());
        for _ in 0..3 {
            source.run_timestep(false).expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restoring = bestest_with_reports(parquet_reports());
        restoring.run_timestep(false).expect("step");
        let rows_before = restoring.recorded_rows();

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("a parquet-destination report refuses the restore");
        assert!(
            err.to_string().contains("frame"),
            "the refusal names the report: {err}"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// A callback that keeps nothing: the attachment a callback-destination
    /// run needs to step, a pin's construction detail, never read.
    struct SilentCallback;

    impl BatchCallback for SilentCallback {
        fn on_batch(
            &mut self,
            _ctx: &hares_output::callback::BatchContext<'_>,
            _batch: &arrow::array::RecordBatch,
        ) -> std::result::Result<(), hares_output::callback::CallbackError> {
            Ok(())
        }
    }

    #[test]
    fn restore_with_callback_destination_is_a_typed_error() {
        let callback_reports = || {
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Callback,
            }]
        };
        let mut source = bestest_with_reports(callback_reports());
        // The callback-destination run steps only with an attachment (the
        // first-step refusal), and the restore refusal reads the
        // destination alone, so the attachment rides both dwellings as
        // construction detail.
        source
            .attach_callback("frame", Box::new(SilentCallback))
            .expect("the callback attaches");
        for _ in 0..3 {
            source.run_timestep(false).expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint saves");

        let mut restoring = bestest_with_reports(callback_reports());
        restoring
            .attach_callback("frame", Box::new(SilentCallback))
            .expect("the callback attaches");
        restoring.run_timestep(false).expect("step");
        let rows_before = restoring.recorded_rows();

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("a callback-destination report refuses the restore");
        assert!(
            err.to_string().contains("frame"),
            "the refusal names the report: {err}"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// A report's chunk size travels in its checkpoint section: a restore
    /// into a dwelling built at another chunk size is a typed error
    /// naming the report and both sizes (the same rows would rebuild into
    /// batches of different shapes), and the refused restore changes
    /// nothing: the run steps on with its own rows.
    #[test]
    fn restore_into_a_run_at_another_chunk_size_is_a_typed_error() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 4);
        for _ in 0..5 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut restoring = cz4a_with_metrics_chunk(false, 900, 2);
        restoring.step().expect("step");
        let rows_before = restoring.recorded_rows();

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("the chunk size refuses the restore");
        let message = err.to_string();
        assert!(
            message.contains("frame")
                && message.contains("chunk size 4")
                && message.contains("this run uses 2"),
            "the refusal names the report and both chunk sizes: {message}"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// A metrics section written at another time resolution is refused
    /// before anything changes: the input plan is resolution-free and two
    /// resolutions can size the rolling peak's ring identically, so the
    /// section carries the resolution itself, and the refusal must land
    /// in the pre-mutation gate. A restore that got as far as the metrics
    /// accumulator would have applied the checkpoint's physics, clock,
    /// RNG and tariff already: the dwelling would be half the
    /// checkpoint's and half its own.
    #[test]
    fn restore_into_a_run_at_another_time_resolution_changes_nothing() {
        let mut source = cz4a_with_metrics_chunk(true, 900, 4);
        for _ in 0..2 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut restoring = cz4a_with_metrics_chunk(true, 300, 4);
        restoring.step().expect("step");
        let rows_before = restoring.recorded_rows();
        let rows_fed_before = restoring
            .metrics_calculator
            .as_ref()
            .map(MetricsCalculator::rows_fed);

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("the time resolution refuses the restore");
        let message = err.to_string();
        assert!(
            message.contains("time resolution 900 s") && message.contains("is 300 s"),
            "the refusal names both resolutions: {message}"
        );
        assert_eq!(
            restoring.clock.current_step, 1,
            "the refused restore leaves the clock where the run was"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        assert_eq!(
            restoring
                .metrics_calculator
                .as_ref()
                .map(MetricsCalculator::rows_fed),
            rows_fed_before,
            "the refused restore changes no metrics accumulator state"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// A corrupted metrics section (a ring the resolution cannot produce)
    /// is refused before anything changes too: the resolution gate passes
    /// it, so the ring's own check must sit in the pre-mutation gate, not
    /// behind it where the checkpoint's physics and clock are already
    /// applied.
    #[test]
    fn restore_with_a_corrupted_ring_changes_nothing() {
        let mut source = cz4a_with_metrics_chunk(true, 900, 4);
        for _ in 0..3 {
            source.step().expect("step");
        }
        let mut checkpoint = source.save_checkpoint().expect("checkpoint");
        checkpoint
            .metrics
            .as_mut()
            .expect("the section is present")
            .accumulators
            .rolling_peak
            .buffer
            .push(0.0);

        let mut restoring = cz4a_with_metrics_chunk(true, 900, 4);
        restoring.step().expect("step");
        let rows_before = restoring.recorded_rows();
        let rows_fed_before = restoring
            .metrics_calculator
            .as_ref()
            .map(MetricsCalculator::rows_fed);

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("the corrupted ring refuses the restore");
        assert!(
            err.to_string().contains("rolling peak ring"),
            "the refusal names the ring: {err}"
        );
        assert_eq!(
            restoring.clock.current_step, 1,
            "the refused restore leaves the clock where the run was"
        );
        assert_eq!(
            restoring.recorded_rows(),
            rows_before,
            "the refused restore changes no recorded row"
        );
        assert_eq!(
            restoring
                .metrics_calculator
                .as_ref()
                .map(MetricsCalculator::rows_fed),
            rows_fed_before,
            "the refused restore changes no metrics accumulator state"
        );
        restoring.step().expect("the run steps on");
    }

    /// A metrics section whose end-use key set does not match the run's is
    /// refused before anything changes: the plan, resolution and ring can
    /// all agree while a hand-edited map lost or gained an end use, and a
    /// restore that reached the accumulator would have applied the
    /// checkpoint's physics, clock and RNG already.
    #[test]
    fn restore_with_mismatched_end_use_keys_changes_nothing() {
        let mut source = cz4a_with_metrics_chunk(true, 900, 4);
        for _ in 0..3 {
            source.step().expect("step");
        }
        let mut checkpoint = source.save_checkpoint().expect("checkpoint");
        checkpoint
            .metrics
            .as_mut()
            .expect("the section is present")
            .accumulators
            .energy_by_end_use
            .insert("ghost".to_string(), 0.0);

        let mut restoring = cz4a_with_metrics_chunk(true, 900, 4);
        restoring.step().expect("step");
        let state_before = restoring
            .save_checkpoint()
            .expect("the pre-restore state saves");

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("the end-use key set refuses the restore");
        assert!(
            err.to_string().contains("end use"),
            "the refusal names the end-use key set: {err}"
        );
        assert_eq!(
            restoring
                .save_checkpoint()
                .expect("the refused state saves"),
            state_before,
            "the refused restore leaves the complete checkpointed dwelling state unchanged"
        );
        restoring.step().expect("the run steps on");
    }

    /// A report section whose batch count disagrees with its rows' flushed
    /// shape is refused before anything changes, like the section's other
    /// fit refusals: a restore that reached the recorder would already
    /// have applied the checkpoint's physics and clock.
    #[test]
    fn restore_with_a_disagreeing_batch_count_changes_nothing() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 4);
        for _ in 0..5 {
            source.step().expect("step");
        }
        let mut checkpoint = source.save_checkpoint().expect("checkpoint");
        checkpoint.reports[0].rows.batches_built = 99;

        let mut restoring = cz4a_with_metrics_chunk(false, 900, 4);
        restoring.run_timestep(false).expect("step");

        let err = restoring
            .load_checkpoint(checkpoint)
            .expect_err("the batch count refuses the restore");
        let message = err.to_string();
        assert!(
            message.contains("99") && message.contains("rebuild 1"),
            "the refusal names the disagreeing count and the rebuilt one: {message}"
        );
        assert_eq!(
            restoring.clock.current_step, 1,
            "the refused restore leaves the clock where the run was"
        );
        restoring.run_timestep(false).expect("the run steps on");
    }

    /// A cz4a dwelling with `metrics` as requested, one verbosity-2
    /// memory report, at the default chunk size.
    fn cz4a_with_metrics(metrics: bool) -> Dwelling {
        cz4a_with_metrics_chunk(metrics, 900, 10_000)
    }

    /// A cz4a dwelling with `metrics` as requested, one verbosity-2
    /// memory report, at `time_res` seconds and `output_chunk_size` (the
    /// recorders build at assembly from the config).
    fn cz4a_with_metrics_chunk(metrics: bool, time_res: u32, output_chunk_size: usize) -> Dwelling {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let home = root.join("tests/fixtures/parity/cz4a_ashp_hpwh");
        let sim_toml = format!(
            r#"
start_time = "2023-01-25T00:00:00-07:00"
duration = 86400
time_res = {time_res}
metrics = {metrics}
output_chunk_size = {output_chunk_size}

[[reports]]
name = "frame"
selection = {{ verbosity = 2 }}
destination = "memory"
"#
        );
        Dwelling::from_config(DwellingConfig {
            hpxml: InputSource::Path(home.join("building.xml")),
            schedule: Some(InputSource::Path(home.join("schedule.csv"))),
            weather: WeatherInput::Path(home.join("weather.epw")),
            defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
            settings: DwellingSettings::new(
                hares_input::SimulationConfig::from_toml(&sim_toml).expect("sim config parses"),
                None,
                1,
                None,
            ),
        })
        .expect("dwelling builds")
    }

    /// The two-phase restore commits the same state the single-dwelling
    /// restore does, and the committed dwelling continues to the source's
    /// step: the staged prepare and the delegating `load_checkpoint` are one
    /// implementation.
    #[test]
    fn two_phase_restore_commit_matches_load_checkpoint_and_the_source() {
        let mut source = cz4a_with_metrics_chunk(true, 900, 4);
        for _ in 0..3 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut via_load = cz4a_with_metrics_chunk(true, 900, 4);
        via_load.step().expect("step");
        via_load
            .load_checkpoint(checkpoint.clone())
            .expect("the single-dwelling restore loads");

        let mut via_commit = cz4a_with_metrics_chunk(true, 900, 4);
        via_commit.step().expect("step");
        let runtime = via_commit.save_runtime_state();
        let prepared = via_commit
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the restore prepares");
        via_commit.commit_prepared_restore(prepared);

        assert_eq!(
            via_commit.save_checkpoint().expect("save"),
            via_load.save_checkpoint().expect("save"),
            "the prepared commit restores the same checkpointed state"
        );
        // The two paths differ by design only in the between-steps published
        // views: `load_checkpoint` keeps its legacy reconciled/cleared view,
        // while this commit adopted the live sidecar's published views. The
        // sidecar's inputs and shift registers still match.
        let mut commit_runtime = via_commit.save_runtime_state();
        let load_runtime = via_load.save_runtime_state();
        commit_runtime.published_grid = load_runtime.published_grid.clone();
        commit_runtime.published_price_signal = load_runtime.published_price_signal.clone();
        commit_runtime.published_electrical = load_runtime.published_electrical.clone();
        assert_eq!(
            commit_runtime, load_runtime,
            "the prepared commit restores the same runtime sidecar inputs and registers"
        );

        // Both continue to the source's next step.
        source.step().expect("step");
        via_load.step().expect("step");
        via_commit.step().expect("step");
        assert_eq!(
            via_commit.save_checkpoint().expect("save"),
            source.save_checkpoint().expect("save"),
            "the committed dwelling continues the source's trajectory"
        );
    }

    /// Rolling a prepared restore back leaves the dwelling exactly as it
    /// was: the checkpointed state and the runtime sidecar are unchanged, and
    /// the run steps on.
    #[test]
    fn rollback_prepared_restore_leaves_the_dwelling_unchanged() {
        let mut source = cz4a_with_metrics_chunk(true, 900, 4);
        for _ in 0..3 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut target = cz4a_with_metrics_chunk(true, 900, 4);
        target.step().expect("step");
        let state_before = target.save_checkpoint().expect("save");
        let runtime_before = target.save_runtime_state();

        let runtime = target.save_runtime_state();
        let prepared = target
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the restore prepares");
        target
            .rollback_prepared_restore(prepared)
            .expect("the rollback reloads the saved state");

        assert_eq!(
            target.save_checkpoint().expect("save"),
            state_before,
            "a rolled-back restore leaves the checkpointed state unchanged"
        );
        assert_eq!(
            target.save_runtime_state(),
            runtime_before,
            "a rolled-back restore leaves the runtime sidecar unchanged"
        );
        target.step().expect("the rolled-back run steps on");
    }

    /// A Phase-1 error leaves the dwelling unchanged: out-of-band runtime
    /// overrides, a non-finite price, and an inconsistent published grid are
    /// refused before any staging, and the run steps on.
    #[test]
    fn prepare_restore_rejects_invalid_runtime_state_without_mutation() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        for _ in 0..2 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut target = cz4a_with_metrics_chunk(false, 900, 10_000);
        target.step().expect("step");
        let state_before = target.save_checkpoint().expect("save");
        let runtime_before = target.save_runtime_state();

        let mutators: [fn(&mut FleetDwellingRuntimeState); 4] = [
            |runtime| runtime.grid_voltage_override_pu = Some(3.0),
            |runtime| runtime.grid_frequency_override_hz = Some(0.0),
            |runtime| runtime.price_signal.electricity_price = Some(f64::NAN),
            |runtime| {
                runtime
                    .published_grid
                    .sub_buses
                    .push(hares_types::SubBusGridState::new(BusId(1)));
            },
        ];
        for mutate in mutators {
            let mut runtime = target.save_runtime_state();
            mutate(&mut runtime);
            target
                .prepare_checkpoint_restore(&checkpoint, &runtime, None)
                .map(|_| ())
                .expect_err("the invalid runtime state refuses the restore");
            assert_eq!(
                target.save_checkpoint().expect("save"),
                state_before,
                "the refused restore leaves the checkpointed state unchanged"
            );
            assert_eq!(
                target.save_runtime_state(),
                runtime_before,
                "the refused restore leaves the runtime sidecar unchanged"
            );
        }
        target.step().expect("the run steps on");
    }

    /// A checkpoint whose equipment blob is corrupted is refused by Phase 1,
    /// and the component-load rollback reloads the pre-call blobs so the
    /// dwelling is left exactly as it was.
    #[test]
    fn prepare_restore_with_a_corrupt_component_blob_leaves_the_dwelling_unchanged() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        for _ in 0..3 {
            source.step().expect("step");
        }
        let mut checkpoint = source.save_checkpoint().expect("checkpoint");
        assert!(
            !checkpoint.equipment_states.is_empty(),
            "the fixture must carry equipment state for its corruption to be the case under test"
        );
        // An equipment blob whose version preamble is garbage is bit-rot the
        // equipment's `load_state` must reject.
        checkpoint.equipment_states[0].blob = vec![0xFF, 0xFF, 0xFF, 0xFF];

        let mut target = cz4a_with_metrics_chunk(false, 900, 10_000);
        target.step().expect("step");
        let state_before = target.save_checkpoint().expect("save");

        let runtime = target.save_runtime_state();
        target
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .map(|_| ())
            .expect_err("the corrupted blob refuses the restore");
        assert_eq!(
            target.save_checkpoint().expect("save"),
            state_before,
            "a refused component load leaves the checkpointed state unchanged"
        );
        target.step().expect("the run steps on");
    }

    /// Humidity entries for zones outside the live environment are not
    /// restored into the solver. The established single-dwelling restore
    /// ignores those foreign entries; the two-phase path must do the same.
    #[test]
    fn prepared_restore_ignores_humidity_for_unknown_zones() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        source.step().expect("source step");
        let mut checkpoint = source.save_checkpoint().expect("source checkpoint");
        let foreign_zone = ZoneId(u16::MAX);
        checkpoint.humidity_states.push((foreign_zone, 0.5));

        let mut target = cz4a_with_metrics_chunk(false, 900, 10_000);
        let runtime = target.save_runtime_state();
        let prepared = target
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the known zones validate and prepare");
        target.commit_prepared_restore(prepared);

        assert!(
            !target
                .humidity_solver
                .humidity_ratios
                .contains_key(&foreign_zone),
            "a foreign humidity entry must not enter the live solver"
        );
    }

    /// A reseed that fails during Phase 1 is rolled back: the component blobs
    /// and the RNG return to their pre-call state, so the dwelling is
    /// unchanged and the run steps on.
    #[test]
    fn prepare_restore_with_a_failing_reseed_leaves_the_dwelling_unchanged() {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        let mut target = Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build dwelling");
        replace_equipment_for_test(
            &mut target,
            vec![Box::new(NonReseedingEquipment::new("StreamlessEq"))],
        );
        target.step().expect("step");
        // The checkpoint is the target's own, so validation and the component
        // load pass and the failure under test is the reseed.
        let checkpoint = target.save_checkpoint().expect("checkpoint");
        let state_before = target.save_checkpoint().expect("save");
        let streams_before = target.seeded_streams();

        let runtime = target.save_runtime_state();
        target
            .prepare_checkpoint_restore(&checkpoint, &runtime, Some(7))
            .map(|_| ())
            .expect_err("the non-reseeding equipment refuses the seeded restore");
        assert_eq!(
            target.save_checkpoint().expect("save"),
            state_before,
            "a failed reseed leaves the checkpointed state unchanged"
        );
        assert_eq!(
            target.seeded_streams(),
            streams_before,
            "a failed reseed leaves every random stream as it was"
        );
        target.step().expect("the run steps on");
    }

    /// A prepared restore with a seed re-derives every stream from the new
    /// seed: equal seeds restore to identical seeded streams, distinct seeds
    /// to divergent ones.
    #[test]
    fn prepared_restore_with_a_seed_reseeds_deterministically() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        for _ in 0..2 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let restore_with_seed = |seed: u64| -> Dwelling {
            let mut dwelling = cz4a_with_metrics_chunk(false, 900, 10_000);
            dwelling.step().expect("step");
            let runtime = dwelling.save_runtime_state();
            let prepared = dwelling
                .prepare_checkpoint_restore(&checkpoint, &runtime, Some(seed))
                .expect("the seeded restore prepares");
            dwelling.commit_prepared_restore(prepared);
            dwelling
        };

        let a = restore_with_seed(7);
        let b = restore_with_seed(7);
        let c = restore_with_seed(8);
        assert_eq!(
            a.seeded_streams(),
            b.seeded_streams(),
            "equal seeds restore to identical seeded streams"
        );
        assert_ne!(
            a.seeded_streams(),
            c.seeded_streams(),
            "distinct seeds restore to divergent seeded streams"
        );
    }

    /// The two-phase restore adopts the source's runtime sidecar: the grid
    /// overrides, stored price signal, queued controls and interest shift
    /// registers captured from the source are the restored dwelling's, and
    /// its between-steps public views (grid, price and electrical summary)
    /// are the source's published ones, plus the `StateRestored` replay
    /// blocker the restore records.
    #[test]
    fn two_phase_restore_adopts_the_source_runtime_sidecar() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        for _ in 0..2 {
            source.step().expect("step");
        }
        let checkpoint = source.save_checkpoint().expect("checkpoint");
        // External inputs the checkpoint schema does not carry: they must ride
        // the runtime sidecar for the twin to match.
        source.set_grid_voltage(0.95).expect("voltage override");
        source.set_frequency(59.5).expect("frequency override");
        source.set_price_signal(PriceSignal {
            electricity_price: Some(0.21),
            export_price: Some(0.04),
            ghg_intensity: Some(0.35),
        });
        let runtime = source.save_runtime_state();

        let mut target = cz4a_with_metrics_chunk(false, 900, 10_000);
        target.step().expect("step");
        let prepared = target
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("the restore prepares");
        target.commit_prepared_restore(prepared);

        let mut expected = runtime.clone();
        if !expected
            .replay_blockers
            .contains(&hares_types::ReplayBlocker::StateRestored)
        {
            expected
                .replay_blockers
                .push(hares_types::ReplayBlocker::StateRestored);
        }
        assert_eq!(
            target.save_runtime_state(),
            expected,
            "the restored dwelling carries the source's runtime sidecar"
        );
        assert_eq!(target.price_signal(), source.price_signal());
        // The overrides changed after the checkpoint's last step. Until the
        // next step, the source still publishes that step's grid; the new
        // inputs must not leak into the restored between-step view early.
        assert_eq!(
            target.latest_env().grid,
            source.latest_env().grid,
            "the restored between-step grid is the source's last published grid"
        );
        assert_eq!(
            target.latest_env().electrical,
            source.latest_env().electrical,
            "the restored between-step electrical summary is the source's last published"
        );

        source.step().expect("source applies the new overrides");
        target
            .step()
            .expect("restored twin applies the new overrides");
        assert_eq!(target.latest_env().grid, source.latest_env().grid);
        assert_eq!(target.latest_env().grid.voltage_pu, 0.95);
        assert_eq!(target.latest_env().grid.frequency_hz, 59.5);
    }

    /// A caller-driven warm-up replays the explicit price but resets the
    /// interest shift register for production. The restored step-0 public
    /// view must carry the price the source actually published, not infer it
    /// from the reset register.
    #[test]
    fn restored_step_zero_after_warmup_preserves_the_published_price() {
        let price = PriceSignal {
            electricity_price: Some(0.2),
            export_price: Some(0.05),
            ghg_intensity: Some(0.4),
        };
        let mut source = bestest_dwelling();
        source.set_price_signal(price.clone());
        source
            .run_warmup_converged(&hares_input::WarmupConfig {
                min_days: 1,
                max_days: 1,
                ..hares_input::WarmupConfig::default()
            })
            .expect("one warm-up day runs");
        assert_eq!(source.clock.current_step(), 0);
        assert_eq!(source.prev_price_signal, PriceSignal::default());
        assert_eq!(source.latest_env().price_signal, price);

        let checkpoint = source.save_checkpoint().expect("source checkpoint");
        let runtime = source.save_runtime_state();
        let mut restored = bestest_dwelling();
        let prepared = restored
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("prepare step-0 restore");
        restored.commit_prepared_restore(prepared);

        assert_eq!(
            restored.latest_env().price_signal,
            source.latest_env().price_signal,
            "the restored public view carries the price published by warm-up"
        );
    }

    /// The single-dwelling `load_checkpoint` keeps its established
    /// between-steps price view: the environment update leaves the price
    /// cleared, and the restoring dwelling's own stored signal (not the
    /// checkpointed run's published price) governs the next step. The
    /// two-phase fleet restore is the path that adopts a source's published
    /// price.
    #[test]
    fn load_checkpoint_keeps_the_cleared_between_steps_price_view() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        source.set_price_signal(PriceSignal {
            electricity_price: Some(0.2),
            export_price: Some(0.05),
            ghg_intensity: Some(0.4),
        });
        source.step().expect("step");
        assert_eq!(
            source.latest_env().price_signal.electricity_price,
            Some(0.2),
            "the source published its explicit price"
        );
        let checkpoint = source.save_checkpoint().expect("checkpoint");

        let mut restored = cz4a_with_metrics_chunk(false, 900, 10_000);
        restored.set_price_signal(PriceSignal {
            electricity_price: Some(0.99),
            export_price: None,
            ghg_intensity: None,
        });
        restored.load_checkpoint(checkpoint).expect("restore");
        assert_eq!(
            restored.latest_env().price_signal,
            PriceSignal::default(),
            "the single-dwelling restore leaves the between-steps price cleared"
        );
        assert_eq!(
            *restored.price_signal(),
            PriceSignal {
                electricity_price: Some(0.99),
                export_price: None,
                ghg_intensity: None,
            },
            "the restoring dwelling's own stored signal is unchanged, not the source's"
        );
    }

    /// A restored twin replays the source's queued control and sparse actor
    /// history, not the target's branch: the next step matches the source,
    /// including no spurious price-change decision when the price is unchanged.
    #[test]
    fn restored_runtime_sidecar_replays_pending_control_and_interest_history() {
        let build = || {
            let mut dwelling = bestest_dwelling();
            let mut equipment = TestEquipment::new("Load", ControlCapabilities::POWER_SETPOINT);
            equipment
                .init(&EquipmentConfig::default(), &dwelling.latest_env)
                .expect("init Load");
            replace_equipment_for_test(&mut dwelling, vec![Box::new(equipment)]);
            dwelling
                .add_actor(Box::new(
                    WarmupCountingActor::new("Price watcher")
                        .with_interest(ActorInterest::PriceSignalChange),
                ))
                .expect("add price-interest actor");
            dwelling
        };
        let power_setpoint = |watts| ControlSignal::PowerSetpoint {
            active_power_w: watts,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        };

        let mut continuous = build();
        continuous.set_grid_voltage(0.95).expect("source voltage");
        continuous.set_price_signal(PriceSignal {
            electricity_price: Some(0.2),
            export_price: Some(0.05),
            ghg_intensity: Some(0.4),
        });
        continuous.run_timestep(false).expect("source step 1");
        continuous.run_timestep(false).expect("source step 2");
        let checkpoint = continuous.save_checkpoint().expect("source checkpoint");
        continuous.apply_control("Load", power_setpoint(3_000.0));
        let runtime = continuous.save_runtime_state();

        let mut restored = build();
        restored.run_timestep(false).expect("target step 1");
        restored.run_timestep(false).expect("target step 2");
        restored.apply_control("Load", power_setpoint(9_000.0));
        assert_ne!(restored.save_runtime_state(), runtime);
        let prepared = restored
            .prepare_checkpoint_restore(&checkpoint, &runtime, None)
            .expect("prepare twin restore");
        restored.commit_prepared_restore(prepared);
        assert_eq!(
            restored.latest_env().price_signal,
            continuous.latest_env().price_signal,
            "the restored between-step view carries the source's last published price"
        );

        let expected = continuous.run_timestep(false).expect("continuous step");
        let actual = restored.run_timestep(false).expect("restored step");
        assert_eq!(actual, expected);
        assert_eq!(
            restored.save_checkpoint().expect("restored checkpoint"),
            continuous.save_checkpoint().expect("continuous checkpoint"),
            "the source's pending control and interest history drive the same next step"
        );
        assert_eq!(
            restored.latest_env().price_signal,
            PriceSignal {
                electricity_price: Some(0.2),
                export_price: Some(0.05),
                ghg_intensity: Some(0.4),
            }
        );
    }

    /// Rolling back a successfully reseeded prepare restores the pre-call
    /// component states and every random-stream cursor, not just the streams
    /// left behind by a reseed that failed part way through.
    #[test]
    fn rollback_after_successful_reseed_restores_all_random_streams() {
        let mut source = cz4a_with_metrics_chunk(false, 900, 10_000);
        source.run_timestep(false).expect("source step 1");
        source.run_timestep(false).expect("source step 2");
        let checkpoint = source.save_checkpoint().expect("source checkpoint");

        let mut target = cz4a_with_metrics_chunk(false, 900, 10_000);
        target.run_timestep(false).expect("target step");
        let state_before = target.save_checkpoint().expect("target checkpoint");
        let runtime_before = target.save_runtime_state();
        let streams_before = target.seeded_streams();
        assert!(
            streams_before.len() > 1,
            "the fixture must exercise component streams as well as the dwelling RNG"
        );

        let prepared = target
            .prepare_checkpoint_restore(&checkpoint, &runtime_before, Some(7))
            .expect("seeded restore prepares");
        assert_ne!(target.seeded_streams(), streams_before);
        target
            .rollback_prepared_restore(prepared)
            .expect("seeded rollback succeeds");

        assert_eq!(target.seeded_streams(), streams_before);
        assert_eq!(
            target.save_checkpoint().expect("rolled-back checkpoint"),
            state_before
        );
        assert_eq!(target.save_runtime_state(), runtime_before);
        target.run_timestep(false).expect("rolled-back run steps");
    }

    /// The prepared restore and the runtime sidecar are `Send`: the fleet
    /// runs Phase 1 and Phase 2 in parallel on its step pool, so a prepared
    /// restore must move between worker threads.
    #[test]
    fn prepared_restore_and_runtime_state_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<PreparedDwellingRestore>();
        assert_send::<FleetDwellingRuntimeState>();
    }

    /// A metrics section restores only into a run that requested metrics,
    /// and a run that requested them refuses a checkpoint without one:
    /// either mismatch is a typed error naming the section.
    #[test]
    fn restore_metrics_section_into_run_without_metrics_is_a_typed_error() {
        let mut requested = cz4a_with_metrics(true);
        requested.run_timestep(false).expect("step");
        let checkpoint = requested.save_checkpoint().expect("checkpoint");

        let mut without = cz4a_with_metrics(false);
        without.run_timestep(false).expect("step");
        let err = without
            .load_checkpoint(checkpoint)
            .expect_err("the section refuses a run without the request");
        assert!(
            err.to_string().contains("metrics"),
            "the refusal names the section: {err}"
        );

        // The reverse: a run that requested metrics refuses a checkpoint
        // without the section.
        let mut plain = cz4a_with_metrics(false);
        plain.run_timestep(false).expect("step");
        let plain_checkpoint = plain.save_checkpoint().expect("checkpoint");
        let mut with = cz4a_with_metrics(true);
        with.run_timestep(false).expect("step");
        let err = with
            .load_checkpoint(plain_checkpoint)
            .expect_err("a run with the request refuses a checkpoint without it");
        assert!(
            err.to_string().contains("metrics"),
            "the refusal names the section: {err}"
        );
    }

    #[test]
    fn a_successful_step_resets_the_failure_streak() {
        let mut dwelling = dwelling_with(FlakyPortEquipment::new(
            "FlakyEq",
            500.0,
            &[false, true, false, true, false, true],
        ));
        for _ in 0..6 {
            dwelling
                .run_timestep(false)
                .expect("isolated failures are tolerated");
        }
        assert_eq!(dwelling.health.port_rollbacks, 3);
    }

    #[test]
    fn a_failed_step_reports_no_power_for_the_failed_equipment() {
        let mut dwelling =
            dwelling_with(FlakyPortEquipment::new("FlakyBattery", 500.0, &[true]).battery());
        dwelling.run_timestep(false).expect("the battery succeeds");
        assert_eq!(dwelling.prior_electrical_summary.battery_power_w, 500.0);
        assert_eq!(dwelling.telemetry().unwrap().equipment_power_w, vec![500.0]);
        dwelling
            .run_timestep(false)
            .expect("one failure is tolerated");
        assert_eq!(dwelling.prior_electrical_summary.battery_power_w, 0.0);
        assert_eq!(dwelling.telemetry().unwrap().equipment_power_w, vec![0.0]);
    }

    // ── Run-health counters and always-on invariant enforcement ──

    /// Equipment that writes a non-finite value to a telemetry key during
    /// step; drives the Telemetry non-finite latch through the dwelling's
    /// enforcement.
    struct NonFiniteTelemetryEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl NonFiniteTelemetryEquipment {
        fn new(name: &str) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("NonFiniteTelemetryEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for NonFiniteTelemetryEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> std::result::Result<(), HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            // The non-finite write is rejected and latched by Telemetry in
            // every build profile; the dwelling turns the latch into a run
            // failure.
            self.telemetry.insert("corrupted_w", f64::NAN);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }
    }

    /// Equipment that registers one telemetry key at init and then `set`s
    /// an unregistered key during step; drives the dwelling's unknown-key
    /// step-end check the same way [`NonFiniteTelemetryEquipment`] drives
    /// the non-finite one.
    struct UnknownKeyTelemetryEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl UnknownKeyTelemetryEquipment {
        fn new(name: &str) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("UnknownKeyTelemetryEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for UnknownKeyTelemetryEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> std::result::Result<(), HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            // The one registered key: `set` may only target keys
            // pre-populated here.
            self.telemetry.insert("registered_w", 0.0);
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            // The unknown-key write is dropped and latched by Telemetry in
            // every build profile; the dwelling turns the latch into a run
            // failure.
            self.telemetry.set("unregistered_w", 1.0);
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }
    }

    /// Equipment that deposits a NaN sensible gain into a zone's thermal
    /// port during step; drives the zone-temperature NaN check.
    struct NanThermalGainEquipment {
        descriptor: EquipmentDescriptor,
        telemetry: Telemetry,
        core_output: CoreOutput,
        zone: ZoneId,
        ports: [PortDeclaration; 1],
    }

    impl NanThermalGainEquipment {
        fn new(name: &str, zone: ZoneId) -> Self {
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("NanThermalGainEquipment"),
                    zone: Some(zone),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
                zone,
                ports: [PortDeclaration::thermal(zone)],
            }
        }
    }

    impl Equipment for NanThermalGainEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(&mut self, id: EquipmentId) -> std::result::Result<(), HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &self.ports
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            ports.accumulate(&PortContribution::Thermal {
                zone: self.zone,
                sensible_gain_w: f64::NAN,
                radiant_gain_w: 0.0,
                latent_gain_w: 0.0,
                category: ThermalCategory::InternalGain,
            })?;
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![])
        }

        fn load_state(&mut self, _state: &[u8]) -> std::result::Result<(), HaresError> {
            Ok(())
        }

        fn apply_signal(&mut self, _signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            Ok(())
        }
    }

    fn bestest_dwelling() -> Dwelling {
        let base_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/bestest/600.toml");
        Dwelling::from_toml_config_with_reports(&base_path, Some(Vec::new()))
            .expect("build bestest dwelling")
    }

    /// Builds an initialized Electric Boiler declaring `loop_id` with
    /// `fluid_type`: a real, fully-functional fluid-port equipment, not a
    /// stub, so a dwelling carrying one can step for real.
    fn boiler_on_loop(
        name: &str,
        loop_id: u16,
        fluid_type: FluidType,
        env: &EnvironmentState,
    ) -> Box<dyn Equipment> {
        let config = EquipmentConfig::from_typed(
            name.to_string(),
            "Electric Boiler".to_string(),
            hares_equipment::ElectricBoilerConfig {
                zone_id: Some(1),
                loop_id: Some(loop_id),
                capacity_w: 0.0,
                fluid_type,
                ..hares_equipment::ElectricBoilerConfig::default()
            },
        )
        .expect("boiler config");
        let registry = EquipmentRegistry::new();
        let mut eq = registry
            .create("Electric Boiler", config.clone())
            .expect("boiler equipment");
        eq.init(&config, env).expect("init boiler");
        eq
    }

    /// The reason inside the `RejectedEquipment` every rejected add or
    /// replace returns.
    fn rejection_reason(err: &HaresError) -> &HaresError {
        match err {
            HaresError::RejectedEquipment { reason, .. } => reason,
            other => panic!("a rejected add or replace returns RejectedEquipment, got {other:?}"),
        }
    }

    /// `add_equipment` rejecting a fluid-type-conflicting candidate must
    /// leave the dwelling exactly as it was: it must not push the candidate
    /// and then fail.
    #[test]
    fn rejected_add_leaves_roster_unchanged() {
        let mut dwelling = bestest_dwelling();
        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling
            .add_equipment(water)
            .expect("the first declarer of loop 7 is accepted");

        let names_before: Vec<String> = dwelling
            .equipment()
            .iter()
            .map(|e| e.descriptor().name.clone())
            .collect();
        let loop_type_before = dwelling.fluid_solver.loop_fluid_type(LoopId(7));

        let glycol = boiler_on_loop("Boiler-Glycol", 7, FluidType::Glycol, &dwelling.latest_env);
        let err = dwelling
            .add_equipment(glycol)
            .expect_err("a second declarer of loop 7 with a conflicting fluid type is rejected");
        assert!(
            matches!(rejection_reason(&err), HaresError::Envelope(_)),
            "got: {err:?}"
        );

        let names_after: Vec<String> = dwelling
            .equipment()
            .iter()
            .map(|e| e.descriptor().name.clone())
            .collect();
        assert_eq!(
            names_before, names_after,
            "a rejected add must not leave the candidate in the vector"
        );
        assert_eq!(
            dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
            loop_type_before,
            "a rejected add must not perturb the fluid-loop map"
        );
    }

    /// A fully rejected `add_equipment` must not advance the never-reused
    /// equipment-id counter: the candidate's identity is only assigned in
    /// the plan, and only written to `self.next_equipment_id` once the
    /// plan is accepted and installed.
    #[test]
    fn rejected_add_does_not_advance_the_equipment_id_counter() {
        let mut dwelling = bestest_dwelling();
        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling
            .add_equipment(water)
            .expect("the first declarer of loop 7 is accepted");

        let next_id_before = dwelling.next_equipment_id;

        let glycol = boiler_on_loop("Boiler-Glycol", 7, FluidType::Glycol, &dwelling.latest_env);
        dwelling
            .add_equipment(glycol)
            .expect_err("a second declarer of loop 7 with a conflicting fluid type is rejected");

        assert_eq!(
            dwelling.next_equipment_id, next_id_before,
            "a fully rejected add must not advance the never-reused equipment id counter"
        );
    }

    /// A fully rejected `replace_equipment` must not advance the
    /// never-reused equipment-id counter either: the same identity
    /// assignment, planned but not written until the replacement is
    /// actually installed.
    #[test]
    fn rejected_replace_does_not_advance_the_equipment_id_counter() {
        let mut dwelling = bestest_dwelling();
        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling.add_equipment(water).expect("accepted");
        let furnace = FunctionalPortEquipment::new("Furnace", 0.0, ExecutionStage::Independent);
        dwelling.add_equipment(Box::new(furnace)).expect("accepted");

        let next_id_before = dwelling.next_equipment_id;

        let glycol_replacement =
            boiler_on_loop("Furnace", 7, FluidType::Glycol, &dwelling.latest_env);
        match dwelling.replace_equipment("Furnace", glycol_replacement) {
            Err(_) => {}
            Ok(_) => panic!("a replacement conflicting with loop 7's fluid type must be rejected"),
        }

        assert_eq!(
            dwelling.next_equipment_id, next_id_before,
            "a fully rejected replace must not advance the never-reused equipment id counter"
        );
    }

    /// `replace_equipment` rejecting a fluid-type-conflicting candidate
    /// must keep the original equipment installed, not destroy it and
    /// install the rejected replacement.
    #[test]
    fn rejected_replace_keeps_the_original() {
        let mut dwelling = bestest_dwelling();
        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling.add_equipment(water).expect("accepted");
        let furnace = FunctionalPortEquipment::new("Furnace", 0.0, ExecutionStage::Independent);
        dwelling.add_equipment(Box::new(furnace)).expect("accepted");
        let count_before = dwelling.equipment().len();
        let furnace_id = dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == "Furnace")
            .expect("Furnace present")
            .descriptor()
            .id;

        let glycol_replacement =
            boiler_on_loop("Furnace", 7, FluidType::Glycol, &dwelling.latest_env);
        let err = match dwelling.replace_equipment("Furnace", glycol_replacement) {
            Err(err) => err,
            Ok(_) => panic!("a replacement conflicting with loop 7's fluid type must be rejected"),
        };
        assert!(
            matches!(rejection_reason(&err), HaresError::Envelope(_)),
            "got: {err:?}"
        );

        let furnace = dwelling
            .equipment()
            .iter()
            .find(|e| e.descriptor().name == "Furnace")
            .expect("the original Furnace must still be installed");
        assert_eq!(
            furnace.descriptor().id,
            furnace_id,
            "the surviving equipment must be the original instance, not the rejected replacement"
        );
        assert_eq!(
            dwelling.equipment().len(),
            count_before,
            "no equipment must be lost or gained"
        );
    }

    /// A dwelling whose every roster plan fails: one row is already
    /// recorded, so the schema is frozen with the output file, and the
    /// frozen schema carries "Battery"'s Electric Power and Mode columns
    /// but not the SOC column its end-use class demands at verbosity 3 (the
    /// drift `row_plan_rejects_unplaceable_expected_variable` pins). The
    /// returned directory owns the recorder's file.
    fn dwelling_whose_roster_plans_drift() -> (Dwelling, tempfile::TempDir) {
        let mut dwelling = bestest_dwelling();
        let mut battery = TestEquipment::new("Battery", ControlCapabilities::empty());
        battery.descriptor.end_use = EndUse::BATTERY;
        // The storage capability the SOC column's typed gate reads: the
        // verbosity-3 tier demands the SOC column of equipment that
        // declares it (the real Battery class does).
        battery.descriptor.core_capabilities |= CoreCapabilities::HAS_SOC;
        replace_equipment_for_test(&mut dwelling, vec![Box::new(battery)]);

        let tmp = tempfile::tempdir().expect("tempdir");
        let schema = arrow::datatypes::Schema::new(vec![
            arrow::datatypes::Field::new("Time", arrow::datatypes::DataType::Utf8, false),
            arrow::datatypes::Field::new(
                "Battery Electric Power (kW)",
                arrow::datatypes::DataType::Float64,
                true,
            ),
            arrow::datatypes::Field::new(
                "Battery Mode (-)",
                arrow::datatypes::DataType::Float64,
                true,
            ),
        ]);
        let mut recorder = StreamingRecorder::new(
            schema.clone(),
            10,
            hares_input::Destination::Csv {
                path: tmp.path().join("drift.csv"),
                overwrite: false,
            },
        )
        .expect("recorder");
        recorder
            .push_row(0, &[0.0, 0.0], &[true, true])
            .expect("push row");
        dwelling.recorders = vec![recorder];
        // The plan must reach the bindings rebuild (not stop at the
        // no-reports gate): one report whose selection promises the
        // verbosity-3 tier. The frozen schema the bindings resolve against
        // spans the Electric Power and Mode columns but not the SOC column
        // the tier promises.
        dwelling.reports = vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(3),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Csv {
                path: tmp.path().join("drift.csv"),
                overwrite: false,
            },
        }];
        dwelling.roster.union_schema = schema;
        dwelling.roster.expected_columns = [
            "Battery Electric Power (kW)".to_string(),
            "Battery Mode (-)".to_string(),
            "Battery SOC (-)".to_string(),
        ]
        .into_iter()
        .collect();
        (dwelling, tmp)
    }

    fn actor_names(dwelling: &Dwelling) -> Vec<String> {
        dwelling
            .actors
            .iter()
            .map(|a| a.name().to_string())
            .collect()
    }

    /// Any entrance whose plan fails, not only a fluid-loop conflict,
    /// must leave the actor roster and schedule untouched.
    #[test]
    fn rejected_actor_add_leaves_roster_unchanged() {
        let (mut dwelling, _output_dir) = dwelling_whose_roster_plans_drift();

        let actors_before = dwelling.actor_count();
        let err = dwelling
            .add_actor(Box::new(StubActor {
                name: "Observer".to_string(),
            }))
            .expect_err("a plan drifting on pre-existing equipment must reject the actor add");
        assert!(
            matches!(&err, HaresError::InvariantViolation { check_name, .. }
                if check_name.contains("Battery")),
            "got: {err:?}"
        );
        assert_eq!(
            dwelling.actor_count(),
            actors_before,
            "a rejected actor add must not leave the actor registered"
        );
    }

    /// Before the first step, removing a loop's only declarer frees its
    /// fluid type: the loop-type map must come from the live equipment's
    /// declarations, not from a retained port-slot accumulator.
    #[test]
    fn removed_loop_declarer_frees_its_fluid_type_before_first_step() {
        let mut dwelling = bestest_dwelling();
        let glycol = boiler_on_loop("Boiler-Glycol", 7, FluidType::Glycol, &dwelling.latest_env);
        dwelling.add_equipment(glycol).expect("accepted");
        assert_eq!(
            dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
            Some(FluidType::Glycol)
        );

        dwelling
            .remove_equipment("Boiler-Glycol")
            .expect("remove the only declarer of loop 7");

        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling
            .add_equipment(water)
            .expect("loop 7 is free once its only declarer left");
        assert_eq!(
            dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
            Some(FluidType::Water),
            "the loop-type map must resolve from the live declaration alone"
        );
    }

    /// After the first step, a candidate declaring a running loop with a
    /// conflicting fluid type is rejected by the frozen-table guard
    /// (`ensure_ports_satisfied`), and the rejection leaves the roster,
    /// the fluid-loop map and the output schema exactly as they were.
    #[test]
    fn post_step_conflicting_fluid_declaration_is_rejected() {
        let mut dwelling = bestest_dwelling();
        let water = boiler_on_loop("Boiler-Water", 7, FluidType::Water, &dwelling.latest_env);
        dwelling.add_equipment(water).expect("accepted pre-step");

        dwelling
            .run_timestep(false)
            .expect("the dwelling steps once, freezing the port-slot table");

        let names_before: Vec<String> = dwelling
            .equipment()
            .iter()
            .map(|e| e.descriptor().name.clone())
            .collect();
        let loop_type_before = dwelling.fluid_solver.loop_fluid_type(LoopId(7));
        let row_plan_before = dwelling.frozen_output_fingerprint();

        let glycol = boiler_on_loop("Boiler-Glycol", 7, FluidType::Glycol, dwelling.latest_env());
        let err = dwelling
            .add_equipment(glycol)
            .expect_err("a post-step conflicting fluid declaration is rejected");
        assert!(
            matches!(rejection_reason(&err), HaresError::Equipment(_)),
            "got: {err:?}"
        );

        let names_after: Vec<String> = dwelling
            .equipment()
            .iter()
            .map(|e| e.descriptor().name.clone())
            .collect();
        assert_eq!(
            names_before, names_after,
            "a rejected post-step add must not leave the candidate in the vector"
        );
        assert_eq!(
            dwelling.fluid_solver.loop_fluid_type(LoopId(7)),
            loop_type_before,
            "a rejected post-step add must not perturb the frozen fluid-loop map"
        );
        assert_eq!(
            dwelling.frozen_output_fingerprint(),
            row_plan_before,
            "a rejected post-step add must not perturb the frozen output schema"
        );
    }

    /// `set_tariff` is all-or-nothing: when the roster plan for the
    /// tariff's built-in actors is rejected, the dwelling keeps no tariff
    /// and the tariff's parse warnings stay out of the run's log.
    #[test]
    fn rejected_set_tariff_leaves_no_tariff_and_no_parse_warnings() {
        let (mut dwelling, _output_dir) = dwelling_whose_roster_plans_drift();
        let warnings_before = dwelling.warnings.to_vec();
        let actors_before = actor_names(&dwelling);

        let tariff = ElectricTariff {
            parse_warnings: vec!["test tariff parse warning".to_string()],
            ..ElectricTariff::default()
        };
        dwelling
            .set_tariff(tariff, chrono_tz::Tz::UTC)
            .expect_err("a drifting roster plan rejects the tariff");

        assert!(
            dwelling.tariff_evaluator().is_none(),
            "a rejected set_tariff must not leave the tariff attached"
        );
        assert_eq!(dwelling.warnings.to_vec(), warnings_before);
        assert_eq!(actor_names(&dwelling), actors_before);
    }

    fn warning_candidate(name: &str, env: &EnvironmentState) -> Box<dyn Equipment> {
        let mut candidate = TestWarningEquipment::new(name);
        candidate
            .init(&EquipmentConfig::default(), env)
            .expect("init warning test equipment");
        Box::new(candidate)
    }

    /// A rejected candidate never joined the dwelling: the warnings its
    /// own `init` raised come back in the error, and the run's warning log
    /// is unchanged.
    #[test]
    fn rejected_add_returns_the_candidate_warnings_and_leaves_the_log_unchanged() {
        let mut dwelling = bestest_dwelling();
        let existing = dwelling
            .equipment()
            .first()
            .expect("bestest assembles equipment")
            .descriptor()
            .name
            .clone();
        let warnings_before = dwelling.warnings.to_vec();

        let err = dwelling
            .add_equipment(warning_candidate(&existing, &dwelling.latest_env))
            .expect_err("a duplicate name is rejected");

        assert_eq!(dwelling.warnings.to_vec(), warnings_before);
        assert!(
            err.to_string().contains("test equipment init warning"),
            "the rejection carries the candidate's init warning: {err}"
        );
    }

    #[test]
    fn rejected_replace_returns_the_candidate_warnings_and_leaves_the_log_unchanged() {
        let mut dwelling = bestest_dwelling();
        let warnings_before = dwelling.warnings.to_vec();

        let err = match dwelling.replace_equipment(
            "No Such Equipment",
            warning_candidate("Replacement", &dwelling.latest_env),
        ) {
            Err(err) => err,
            Ok(_) => panic!("replacing a missing equipment is rejected"),
        };

        assert_eq!(dwelling.warnings.to_vec(), warnings_before);
        assert!(
            err.to_string().contains("test equipment init warning"),
            "the rejection carries the candidate's init warning: {err}"
        );
    }

    fn battery_seed() -> ActorSeed {
        ActorSeed::Battery {
            bms_mode: BmsMode::SelfConsumption {
                min_soc: 0.15,
                max_soc: 0.95,
                solar_only_charging: false,
                surplus_deadband_w: 0.0,
            },
            grid_export_rule: hares_types::GridExportRule::Unrestricted,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            min_dwell_steps: 0,
        }
    }

    fn ev_seed() -> ActorSeed {
        ActorSeed::Ev {
            strategy: ChargingStrategy::Immediate { target_soc: 1.0 },
            plug_in_policy: hares_types::PlugInPolicy::Always,
            capacity_j: 60.0 * 3.6e6,
            max_charge_w: 7600.0,
            fuel_economy_j_per_m: 626.6045505724814,
            pack_preconditioning: None,
        }
    }

    /// A target by `name` that requires no capability.
    fn bound_to(name: &str) -> [crate::ActorTarget; 1] {
        [crate::ActorTarget {
            target: DispatchTarget::ByName(Arc::from(name)),
            required: ControlCapabilities::empty(),
        }]
    }

    struct TargetingStubActor {
        name: String,
        target: [crate::ActorTarget; 1],
    }
    impl crate::Actor for TargetingStubActor {
        fn name(&self) -> &str {
            &self.name
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn dispatch_targets(&self) -> &[crate::ActorTarget] {
            &self.target
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }
    }

    /// Equipment whose actor seed builds a built-in actor gets that actor
    /// whenever it joins the dwelling, so removing it and adding it back
    /// restores the actor the removal evicted.
    #[test]
    fn re_added_equipment_gets_its_built_in_actor_back() {
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_equipment(Box::new(SeedableTestEquipment::new("EV1", Some(ev_seed()))))
            .expect("add the EV");
        assert!(actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()));

        let ev = dwelling.remove_equipment("EV1").expect("remove the EV");
        assert!(!actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()));

        dwelling.add_equipment(ev).expect("re-add the EV");
        assert_eq!(
            actor_names(&dwelling)
                .iter()
                .filter(|n| n.as_str() == "EvDriver:EV1")
                .count(),
            1,
            "the re-added EV is driven by exactly one driver: {:?}",
            actor_names(&dwelling)
        );
    }

    /// Replacing equipment under a different name leaves no actor bound to
    /// the old name: its built-in actor and the user actors targeting it
    /// are evicted, and the replacement gets its own built-in actor.
    #[test]
    fn replace_under_a_new_name_drops_actors_bound_to_the_old_name() {
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_equipment(Box::new(SeedableTestEquipment::new(
                "Battery1",
                Some(battery_seed()),
            )))
            .expect("add the battery");
        dwelling
            .auto_register_actors()
            .expect("register the battery's built-in actor");
        dwelling
            .add_actor(Box::new(TargetingStubActor {
                name: "Scheduler".to_string(),
                target: bound_to("Battery1"),
            }))
            .expect("add a user actor targeting the battery");

        if let Err(err) = dwelling.replace_equipment(
            "Battery1",
            Box::new(SeedableTestEquipment::new("Battery2", Some(battery_seed()))),
        ) {
            panic!("replace under a new name: {err}");
        }

        let names = actor_names(&dwelling);
        assert!(
            !names.contains(&"BatteryManagementActor:Battery1".to_string())
                && !names.contains(&"Scheduler".to_string()),
            "no actor stays bound to the replaced name: {names:?}"
        );
        assert!(
            names.contains(&"BatteryManagementActor:Battery2".to_string()),
            "the replacement gets its own built-in actor: {names:?}"
        );
    }

    /// Removing equipment drops its entry from the environment snapshot at
    /// once, so nothing reads the removed equipment's output afterwards.
    #[test]
    fn removed_equipment_leaves_the_environment_snapshot_at_removal() {
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_equipment(Box::new(TestEquipment::new(
                "Removed",
                ControlCapabilities::empty(),
            )))
            .expect("add");
        let id = dwelling.equipment_id_by_name["Removed"];
        // A step populates both snapshot maps from the live roster; removal
        // must evict the core output and the telemetry entry together.
        dwelling.run_timestep(false).expect("step");
        assert!(dwelling.latest_env().equipment_core.contains_key(&id));
        assert!(
            dwelling
                .latest_env()
                .equipment_telemetry
                .contains_key("Removed")
        );

        dwelling.remove_equipment("Removed").expect("remove");

        assert!(
            !dwelling.latest_env().equipment_core.contains_key(&id),
            "the removed equipment's core output must leave the snapshot at removal"
        );
        assert!(
            !dwelling
                .latest_env()
                .equipment_telemetry
                .contains_key("Removed"),
            "the removed equipment's telemetry must leave the snapshot at removal"
        );
    }

    /// Replacing equipment drops the replaced equipment's entry from the
    /// environment snapshot at once, so nothing reads the old equipment's
    /// output under its old name afterwards.
    #[test]
    fn replaced_equipment_leaves_the_environment_snapshot_at_replacement() {
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_equipment(Box::new(TestEquipment::new(
                "Original",
                ControlCapabilities::empty(),
            )))
            .expect("add");
        let old_id = dwelling.equipment_id_by_name["Original"];
        dwelling.run_timestep(false).expect("step");
        assert!(dwelling.latest_env().equipment_core.contains_key(&old_id));
        assert!(
            dwelling
                .latest_env()
                .equipment_telemetry
                .contains_key("Original")
        );

        dwelling
            .replace_equipment(
                "Original",
                Box::new(TestEquipment::new(
                    "Replacement",
                    ControlCapabilities::empty(),
                )),
            )
            .expect("replace");

        assert!(
            !dwelling.latest_env().equipment_core.contains_key(&old_id),
            "the replaced equipment's core output must leave the snapshot at replacement"
        );
        assert!(
            !dwelling
                .latest_env()
                .equipment_telemetry
                .contains_key("Original"),
            "the replaced equipment's telemetry must leave the snapshot at replacement"
        );
    }

    /// Replacement-in-kind must not leave the evicted equipment's state in
    /// the actor-facing snapshot, including when the replacement explicitly
    /// reuses the evictee's id.
    #[test]
    fn replacement_in_kind_refreshes_core_and_telemetry_snapshots() {
        let mut dwelling = bestest_dwelling();
        let mut original = TestEquipment::new("Original", ControlCapabilities::empty());
        original.descriptor.core_capabilities = CoreCapabilities::HAS_MODE;
        original.telemetry.insert("last_power_kw", 7.0);
        original.core_output.state.operating_mode = Some(OperatingMode::Off);
        dwelling.add_equipment(Box::new(original)).expect("add");
        let id = dwelling.equipment_id_by_name["Original"];
        dwelling.run_timestep(false).expect("step");
        assert_eq!(
            dwelling.latest_env().equipment_telemetry["Original"].get("last_power_kw"),
            Some(7.0)
        );

        let mut replacement = TestEquipment::new("Original", ControlCapabilities::empty());
        replacement.descriptor.core_capabilities = CoreCapabilities::HAS_MODE;
        replacement.descriptor.id = id;
        replacement.telemetry.insert("last_power_kw", 37.5);
        replacement.core_output.state.operating_mode = Some(OperatingMode::Standby);
        dwelling
            .replace_equipment("Original", Box::new(replacement))
            .expect("replace in kind");

        let env = dwelling.latest_env();
        assert_eq!(
            env.equipment_telemetry["Original"].get("last_power_kw"),
            Some(37.5),
            "the replacement's telemetry must replace the evicted equipment's snapshot"
        );
        assert_eq!(
            env.equipment_core[&id].state.operating_mode,
            Some(OperatingMode::Standby),
            "reusing the id must not retain the evicted equipment's core output"
        );
    }

    /// A real EV with the default charging strategy, initialised against
    /// `env`: its actor seed builds an `EvDriver:<name>` that rolls driving
    /// days from its RNG stream.
    fn driven_ev(name: &str, env: &EnvironmentState) -> Box<dyn Equipment> {
        driven_ev_with_driver_mode(name, env, None)
    }

    /// A real EV initialised against `env` with an explicit `driver_mode`
    /// override (`None` keeps the config default of `Auto`).
    fn driven_ev_with_driver_mode(
        name: &str,
        env: &EnvironmentState,
        driver_mode: Option<&str>,
    ) -> Box<dyn Equipment> {
        let mut payload = serde_json::json!({
            "capacity_j": 216000000.0,
            "charging_level": "L2",
            "max_charging_power_w": 7200.0,
        });
        if let Some(mode) = driver_mode {
            payload["driver_mode"] = serde_json::json!(mode);
        }
        let config: hares_equipment::EvConfig =
            serde_json::from_value(payload).expect("minimal EvConfig");
        let config = EquipmentConfig::from_typed(name.to_string(), "EV".to_string(), config)
            .expect("typed EV config");
        let mut ev = EquipmentRegistry::new()
            .create("EV", config.clone())
            .expect("create EV");
        ev.init(&config, env).expect("init EV");
        ev
    }

    fn add_driven_ev(dwelling: &mut Dwelling, name: &str) {
        let ev = driven_ev(name, &dwelling.latest_env);
        dwelling
            .add_equipment(ev)
            .unwrap_or_else(|err| panic!("add {name}: {err}"));
    }

    fn driver_stream(dwelling: &Dwelling, ev: &str) -> u64 {
        let name = format!("EvDriver:{ev}");
        dwelling
            .actors
            .iter()
            .find(|a| a.name() == name)
            .and_then(|a| a.rng_pair())
            .unwrap_or_else(|| panic!("{name} is registered and owns an RNG stream"))
            .1
    }

    fn net_power_w(dwelling: &mut Dwelling, steps: usize) -> Vec<f64> {
        (0..steps)
            .map(|_| dwelling.step().expect("step").net_electric_power_w)
            .collect()
    }

    /// The billing summaries as a bit-level digest: a rejected set_tariff
    /// must leave them, the outgoing period's close included, bitwise
    /// unchanged.
    fn billing_summary_digest(dwelling: &Dwelling) -> String {
        use std::fmt::Write as _;
        let mut digest = String::new();
        for summary in dwelling.billing_summaries() {
            let _ = write!(
                digest,
                "{}..{}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x};",
                summary.period_start,
                summary.period_end,
                summary.energy_charge_usd.to_bits(),
                summary.demand_charge_usd.to_bits(),
                summary.fixed_charge_usd.to_bits(),
                summary.export_credit_usd.to_bits(),
                summary.net_bill_usd.to_bits(),
                summary.peak_demand_kw.to_bits(),
                summary.total_import_kwh.to_bits(),
                summary.total_export_kwh.to_bits(),
            );
        }
        digest
    }

    /// Everything a rejected roster change must leave as it was.
    fn roster_fingerprint(dwelling: &Dwelling) -> String {
        let equipment: Vec<(String, EquipmentId)> = dwelling
            .equipment()
            .iter()
            .map(|e| (e.descriptor().name.clone(), e.descriptor().id))
            .collect();
        let mut core_ids: Vec<EquipmentId> =
            dwelling.latest_env.equipment_core.keys().copied().collect();
        core_ids.sort();
        let mut telemetry_names: Vec<&String> =
            dwelling.latest_env.equipment_telemetry.keys().collect();
        telemetry_names.sort();
        let mut auto_names: Vec<&String> = dwelling.auto_registered_actor_names.iter().collect();
        auto_names.sort();
        format!(
            "{equipment:?}|{:?}|{auto_names:?}|{:?}|{}|{}|{core_ids:?}|{telemetry_names:?}|\
             {:?}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}",
            actor_names(dwelling),
            dwelling.scheduler.plan(),
            dwelling.next_equipment_id,
            dwelling.next_ev_driver_stream,
            dwelling.warnings.to_vec(),
            dwelling.frozen_output_fingerprint(),
            dwelling.roster.zone_temp_scratch.len(),
            dwelling.roster.equipment_execution_order,
            dwelling.roster.equipment_ids,
            dwelling.ports,
            dwelling.rollback_ports,
            dwelling
                .recorders
                .first()
                .map(|r| (r.total_rows(), r.schema().fields().len())),
            dwelling.tariff_evaluator.is_some(),
            billing_summary_digest(dwelling),
        )
    }

    /// A pre-step dwelling with a report whose output file cannot be
    /// created, so every roster plan fails at its last step.
    fn dwelling_whose_recorder_cannot_be_created() -> (Dwelling, tempfile::TempDir) {
        let mut dwelling = bestest_dwelling();
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing_parent = tmp.path().join("missing").join("out.csv");
        for report in &mut dwelling.reports {
            report.destination = hares_input::Destination::Csv {
                path: missing_parent.clone(),
                overwrite: false,
            };
        }
        if dwelling.reports.is_empty() {
            dwelling.reports = vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Csv {
                    path: missing_parent,
                    overwrite: false,
                },
            }];
        }
        (dwelling, tmp)
    }

    /// Every roster entrance rejects a change whose plan fails, and leaves
    /// the dwelling as it was: rosters, ids, schedule, caches, environment
    /// snapshot, ports, recorder, tariff and warning log.
    #[test]
    fn every_roster_entrance_leaves_the_dwelling_unchanged_when_its_plan_fails() {
        let (mut dwelling, _tmp) = dwelling_whose_recorder_cannot_be_created();
        let existing = dwelling
            .equipment()
            .first()
            .expect("bestest assembles equipment")
            .descriptor()
            .clone();
        let before = roster_fingerprint(&dwelling);
        let mut attempts: Vec<(&str, Result<()>)> = vec![
            (
                "remove_equipment",
                dwelling.remove_equipment(&existing.name).map(drop),
            ),
            (
                "remove_equipment_by_end_use",
                dwelling
                    .remove_equipment_by_end_use(std::slice::from_ref(&existing.end_use))
                    .map(drop),
            ),
            ("clear_equipment", dwelling.clear_equipment()),
            ("auto_register_actors", dwelling.auto_register_actors()),
            (
                "add_actor",
                dwelling.add_actor(Box::new(StubActor {
                    name: "Observer".to_string(),
                })),
            ),
            (
                "set_tariff",
                dwelling.set_tariff(ElectricTariff::default(), chrono_tz::Tz::UTC),
            ),
        ];
        let added = TestEquipment::new("Added", ControlCapabilities::empty());
        attempts.push(("add_equipment", dwelling.add_equipment(Box::new(added))));
        let replacement = TestEquipment::new("Replacement", ControlCapabilities::empty());
        attempts.push((
            "replace_equipment",
            dwelling
                .replace_equipment(&existing.name, Box::new(replacement))
                .map(drop),
        ));
        for (entrance, result) in attempts {
            assert!(result.is_err(), "{entrance} must be rejected");
        }
        assert_eq!(roster_fingerprint(&dwelling), before);
    }

    /// A set_tariff rejected at the roster plan leaves the billing
    /// summaries bitwise unchanged: no outgoing close, no accrued-charge
    /// loss, nothing appended.
    #[test]
    fn a_rejected_set_tariff_leaves_the_billing_summaries_unchanged() {
        let tz = chrono_tz::America::Denver;
        let mut dwelling = bestest_dwelling();
        dwelling
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");
        // Past the January close (step 744): one summary exists, and the
        // open February period holds accruals.
        net_power_w(&mut dwelling, 800);
        assert!(
            !dwelling.billing_summaries().is_empty(),
            "the January close produced a summary"
        );

        // The next roster plan fails at the recorder: the summary digest
        // before and after the rejected set_tariff must match on bits.
        let tmp = tempfile::tempdir().expect("tempdir");
        dwelling.reports = vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(2),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Csv {
                path: tmp.path().join("missing").join("out.csv"),
                overwrite: false,
            },
        }];
        let fingerprint_before = roster_fingerprint(&dwelling);
        let digest_before = billing_summary_digest(&dwelling);

        let err = dwelling
            .set_tariff(flat_tariff(), tz)
            .expect_err("the recorder plan fails");

        assert!(err.to_string().contains("recorder"), "got: {err}");
        assert_eq!(roster_fingerprint(&dwelling), fingerprint_before);
        assert_eq!(billing_summary_digest(&dwelling), digest_before);
    }

    /// Two EVs added after assembly drive on distinct RNG streams: the
    /// stream cursor advances with each driver built.
    #[test]
    fn ev_drivers_added_after_assembly_take_distinct_streams() {
        let mut dwelling = bestest_dwelling();
        add_driven_ev(&mut dwelling, "EV1");
        add_driven_ev(&mut dwelling, "EV2");
        assert_ne!(
            driver_stream(&dwelling, "EV1"),
            driver_stream(&dwelling, "EV2")
        );
    }

    /// A dwelling resumed from a checkpoint continues the stream cursor of
    /// the run that wrote it: after EV1 is removed and added back (its
    /// driver taking a second stream), an EV added after the resume gets
    /// the stream and the trajectory of the continuous run, never the
    /// restored EV1 driver's stream.
    #[test]
    fn a_resumed_dwelling_gives_a_new_ev_driver_the_stream_of_the_continuous_run() {
        let mut continuous = bestest_dwelling();
        add_driven_ev(&mut continuous, "EV1");
        let ev1 = continuous.remove_equipment("EV1").expect("remove EV1");
        continuous.add_equipment(ev1).expect("add EV1 back");
        net_power_w(&mut continuous, 4);
        let checkpoint = continuous.save_checkpoint().expect("checkpoint");

        let mut resumed = bestest_dwelling();
        add_driven_ev(&mut resumed, "EV1");
        resumed.load_checkpoint(checkpoint).expect("restore");

        add_driven_ev(&mut continuous, "EV2");
        add_driven_ev(&mut resumed, "EV2");
        assert_eq!(
            driver_stream(&resumed, "EV2"),
            driver_stream(&continuous, "EV2")
        );
        assert_ne!(
            driver_stream(&resumed, "EV2"),
            driver_stream(&resumed, "EV1")
        );
        let resumed_power = net_power_w(&mut resumed, 96);
        let continuous_power = net_power_w(&mut continuous, 96);
        let first_difference = resumed_power
            .iter()
            .zip(&continuous_power)
            .position(|(r, c)| r != c);
        assert_eq!(
            first_difference, None,
            "resumed {resumed_power:?}\ncontinuous {continuous_power:?}"
        );
    }

    /// Between steps a restored dwelling reports the time and weather of
    /// its last completed step, as the run that wrote the checkpoint does,
    /// so equipment initialised against it after the resume starts alike.
    #[test]
    fn a_restored_dwelling_reports_the_environment_of_its_last_step() {
        let mut continuous = bestest_dwelling();
        net_power_w(&mut continuous, 4);
        let checkpoint = continuous.save_checkpoint().expect("checkpoint");

        let mut resumed = bestest_dwelling();
        resumed.load_checkpoint(checkpoint).expect("restore");

        assert_eq!(
            resumed.latest_env.current_time,
            continuous.latest_env.current_time
        );
        assert_eq!(
            format!("{:?}", resumed.latest_env.weather),
            format!("{:?}", continuous.latest_env.weather)
        );
    }

    /// Built-in EV drivers draw from a bounded range of RNG streams below
    /// the event loads' streams; a dwelling that has used them all rejects
    /// the next EV instead of aliasing another stream.
    #[test]
    fn exhausted_ev_driver_streams_reject_the_next_ev() {
        let mut dwelling = bestest_dwelling();
        dwelling.next_ev_driver_stream = crate::rng::EV_DRIVER_STREAM_COUNT;
        let before = roster_fingerprint(&dwelling);

        let ev = driven_ev("EV1", &dwelling.latest_env);
        let err = dwelling
            .add_equipment(ev)
            .expect_err("no EV driver stream is left");

        assert!(err.to_string().contains("RNG stream"), "got: {err}");
        assert_eq!(roster_fingerprint(&dwelling), before);
    }

    /// Attaching a tariff mid-run rebuilds the built-in actors with its
    /// prices but keeps each existing EV driver's state, RNG position
    /// included: a flat tariff leaves the default-strategy EV's trajectory
    /// exactly as it is without one.
    #[test]
    fn a_mid_run_tariff_keeps_existing_ev_driver_state() {
        let mut with_tariff = bestest_dwelling();
        let mut without = bestest_dwelling();
        for dwelling in [&mut with_tariff, &mut without] {
            add_driven_ev(dwelling, "EV1");
        }
        // Step until the driver is charging, so its telemetry differs from
        // a freshly built driver's.
        let charging = |dwelling: &Dwelling| {
            actor_telemetry(dwelling, "EvDriver:EV1")
                .iter()
                .any(|(key, bits)| key == "charge_kw" && f64::from_bits(*bits) > 0.0)
        };
        for _ in 0..200 {
            if charging(&with_tariff) {
                break;
            }
            net_power_w(&mut with_tariff, 1);
            net_power_w(&mut without, 1);
        }
        assert!(
            charging(&with_tariff),
            "the driver charges within 200 steps"
        );
        let stream = driver_stream(&with_tariff, "EV1");
        let telemetry = actor_telemetry(&with_tariff, "EvDriver:EV1");
        with_tariff
            .set_tariff(ElectricTariff::default(), chrono_tz::Tz::UTC)
            .expect("attach a tariff");

        assert_eq!(driver_stream(&with_tariff, "EV1"), stream);
        assert_eq!(
            actor_telemetry(&with_tariff, "EvDriver:EV1"),
            telemetry,
            "between the rebuild and the next step the driver reports its carried state"
        );
        assert_eq!(
            net_power_w(&mut with_tariff, 96),
            net_power_w(&mut without, 96)
        );
    }

    /// An actor's telemetry as sorted `(key, bits)` pairs, for bitwise
    /// comparison.
    fn actor_telemetry(dwelling: &Dwelling, actor: &str) -> Vec<(String, u64)> {
        let telemetry = dwelling
            .actors
            .iter()
            .find(|a| a.name() == actor)
            .and_then(|a| a.telemetry())
            .unwrap_or_else(|| panic!("{actor} is registered and publishes telemetry"));
        let mut entries: Vec<(String, u64)> = telemetry
            .iter_all()
            .map(|(key, value)| (key.to_string(), value.to_bits()))
            .collect();
        entries.sort();
        entries
    }

    const PGE_E_TOU_C: &str = include_str!("../../../../tests/fixtures/urdb/pge_e_tou_c.json");

    /// A battery whose management actor optimises against time-of-use
    /// prices, with a three-step minimum dwell.
    fn tou_battery(env: &EnvironmentState) -> Box<dyn Equipment> {
        let bms_mode = serde_json::json!({ "TimeOfUseOptimization": {
            "reserve_soc": 0.2,
            "charge_threshold_percentile": 0.3,
            "discharge_threshold_percentile": 0.7,
            "solar_only_charging": false,
            "min_duration_steps": 3,
        }});
        let config: hares_equipment::BatteryConfig = serde_json::from_value(serde_json::json!({
            "capacity_j": 48600000.0,
            "max_charge_w": 5000.0,
            "max_discharge_w": 5000.0,
            "bms_mode": bms_mode.to_string(),
            "min_dwell_steps": 3,
        }))
        .expect("BatteryConfig");
        let config = EquipmentConfig::from_typed("Bat".to_string(), "Battery".to_string(), config)
            .expect("typed battery config");
        let mut battery = EquipmentRegistry::new()
            .create("Battery", config.clone())
            .expect("create battery");
        battery.init(&config, env).expect("init battery");
        battery
    }

    /// Re-attaching the tariff a dwelling already has rebuilds its battery
    /// management actor from the same prices with its decision state
    /// carried over, and the new tariff prices from the current step, so
    /// nothing changes: the actor's telemetry right after the rebuild and
    /// every later step are bitwise those of the dwelling that kept its
    /// actor and tariff.
    #[test]
    fn reattaching_the_same_tariff_mid_run_changes_nothing() {
        let tariff = || hares_tariff::parse_urdb(PGE_E_TOU_C).expect("parse the URDB tariff");
        let tz = chrono_tz::America::Los_Angeles;
        let mut continuous = bestest_dwelling();
        let mut reattached = bestest_dwelling();
        for dwelling in [&mut continuous, &mut reattached] {
            dwelling
                .set_tariff(tariff(), tz)
                .expect("attach the tariff");
            let battery = tou_battery(&dwelling.latest_env);
            dwelling.add_equipment(battery).expect("add the battery");
            net_power_w(dwelling, 40);
        }

        reattached
            .set_tariff(tariff(), tz)
            .expect("attach the same tariff again");

        let bms = "BatteryManagementActor:Bat";
        assert_eq!(
            actor_telemetry(&reattached, bms),
            actor_telemetry(&continuous, bms)
        );
        assert_eq!(
            net_power_w(&mut reattached, 96),
            net_power_w(&mut continuous, 96)
        );
        assert_eq!(
            actor_telemetry(&reattached, bms),
            actor_telemetry(&continuous, bms)
        );
    }

    const FLAT_TARIFF_JSON: &str =
        include_str!("../../../../tests/fixtures/golden/flat_tariff.json");

    /// The golden fixture's flat tariff: one all-hours period at 0.15
    /// USD/kWh, a 10.00 USD monthly fixed charge, monthly billing.
    fn flat_tariff() -> ElectricTariff {
        serde_json::from_str(FLAT_TARIFF_JSON).expect("parse the flat tariff fixture")
    }

    /// A TOU tariff whose demand charges make the demand-window and
    /// ratchet state load-bearing: a coincident rate and a peak-period
    /// rate, both with a two-month ratchet, over a 30 minute demand
    /// window.
    fn tou_demand_tariff() -> ElectricTariff {
        use hares_tariff::types::{DemandRate, EnergyRate, FixedCharges, RatchetConfig};
        use hares_types::{DayFilter, SeasonFilter, TimeWindow, TouPeriod};

        let ratchet = RatchetConfig {
            lookback_months: 2,
            minimum_fraction: 0.6,
        };
        ElectricTariff {
            name: Some("tou-demand-ratchet".into()),
            tou_schedule: vec![
                TouPeriod {
                    name: "peak".into(),
                    schedule: vec![TimeWindow::new(DayFilter::Any, 960, 1260, 0.0)],
                    season: SeasonFilter::All,
                },
                TouPeriod {
                    name: "off-peak".into(),
                    schedule: vec![TimeWindow::new(DayFilter::Any, 0, 1440, 0.0)],
                    season: SeasonFilter::All,
                },
            ],
            energy_rates: vec![
                EnergyRate {
                    period_name: "peak".into(),
                    season: SeasonFilter::All,
                    rate_per_kwh: 0.25,
                },
                EnergyRate {
                    period_name: "off-peak".into(),
                    season: SeasonFilter::All,
                    rate_per_kwh: 0.08,
                },
            ],
            demand_rates: vec![
                DemandRate {
                    period_name: None,
                    season: SeasonFilter::All,
                    rate_per_kw: 5.0,
                    ratchet: Some(ratchet.clone()),
                },
                DemandRate {
                    period_name: Some("peak".into()),
                    season: SeasonFilter::All,
                    rate_per_kw: 12.0,
                    ratchet: Some(ratchet),
                },
            ],
            fixed_charges: FixedCharges {
                monthly_usd: 10.0,
                daily_usd: 0.0,
            },
            demand_window_minutes: 30,
            ..Default::default()
        }
    }

    /// The synthetic dwelling whose TOML the 900 s pins step: 5800 steps
    /// at 900 s cover January and February 2024, so the January close and
    /// the February close both fall inside the run. A stochastic event
    /// load (3 kW spikes at a quarter of steps) makes the demand window's
    /// averages non-stationary, so the window state is load-bearing.
    fn dwelling_at_900s() -> Dwelling {
        const STEPS: usize = 5800;
        let toml = format!(
            r#"building_id = 2005

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 900
duration = {duration}
output_chunk_size = 1000
master_seed = 42
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0

[event_load]
active_power_w = 3000.0
active_duration_s = 900.0
cooldown_duration_s = 900.0
event_probability = 0.25
sensible_gain_fraction = 0.72
latent_gain_fraction = 0.08
"#,
            duration = STEPS * 900,
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let toml_path = tmp.path().join("dwelling_900s.toml");
        fs::write(&toml_path, toml).expect("write the 900 s TOML");
        let dwelling = Dwelling::from_toml_config_with_reports(&toml_path, Some(Vec::new()))
            .expect("build the 900 s dwelling");
        drop(tmp);
        dwelling
    }

    /// Every field of two billing summaries compared on bits.
    fn assert_billing_bitwise_equal(a: &BillingPeriodSummary, b: &BillingPeriodSummary) {
        assert_eq!(a.period_start, b.period_start, "period_start");
        assert_eq!(a.period_end, b.period_end, "period_end");
        assert_eq!(
            a.energy_charge_usd.to_bits(),
            b.energy_charge_usd.to_bits(),
            "energy_charge_usd"
        );
        assert_eq!(
            a.demand_charge_usd.to_bits(),
            b.demand_charge_usd.to_bits(),
            "demand_charge_usd"
        );
        assert_eq!(
            a.fixed_charge_usd.to_bits(),
            b.fixed_charge_usd.to_bits(),
            "fixed_charge_usd"
        );
        assert_eq!(
            a.export_credit_usd.to_bits(),
            b.export_credit_usd.to_bits(),
            "export_credit_usd"
        );
        assert_eq!(
            a.net_bill_usd.to_bits(),
            b.net_bill_usd.to_bits(),
            "net_bill_usd"
        );
        assert_eq!(
            a.peak_demand_kw.to_bits(),
            b.peak_demand_kw.to_bits(),
            "peak_demand_kw"
        );
        assert_eq!(
            a.total_import_kwh.to_bits(),
            b.total_import_kwh.to_bits(),
            "total_import_kwh"
        );
        assert_eq!(
            a.total_export_kwh.to_bits(),
            b.total_export_kwh.to_bits(),
            "total_export_kwh"
        );
    }

    /// The summary whose period starts at `start`, or `None`.
    fn summary_starting_at(
        summaries: &[BillingPeriodSummary],
        start: chrono::DateTime<chrono_tz::Tz>,
    ) -> Option<&BillingPeriodSummary> {
        summaries.iter().find(|s| s.period_start == start)
    }

    /// A tariff attached after step 0 bills from the period containing the
    /// attach step: no bill exists before the attach, the containing
    /// period's fixed charge is prorated to the span from the attach step
    /// to the period end, and every later full period is bitwise the
    /// from-start run's.
    #[test]
    fn a_tariff_attached_mid_run_bills_from_the_attach_period() {
        let tz = chrono_tz::America::Denver;
        let mut from_start = bestest_dwelling();
        from_start
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff from the start");
        let mut attached_mid_run = bestest_dwelling();

        // Step 300 is Jan 13 12:00, inside the January period.
        const ATTACH_STEP: usize = 300;
        net_power_w(&mut attached_mid_run, ATTACH_STEP);
        assert!(
            attached_mid_run.billing_summaries().is_empty(),
            "no bill exists before the attach"
        );

        attached_mid_run
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff mid-run");

        // Run both dwellings past the February and March closes (the
        // first step whose end reaches a period end closes it).
        const TOTAL_STEPS: usize = 2300;
        net_power_w(&mut attached_mid_run, TOTAL_STEPS - ATTACH_STEP);
        net_power_w(&mut from_start, TOTAL_STEPS);

        let from_start_bills = from_start.billing_summaries();
        let mid_run_bills = attached_mid_run.billing_summaries();
        assert_eq!(
            mid_run_bills.len(),
            from_start_bills.len(),
            "both runs close the same periods"
        );

        let january_start = attached_mid_run.clock.start_time.with_timezone(&tz);
        let containing = summary_starting_at(mid_run_bills, january_start)
            .expect("the first bill is the period containing the attach step");
        let from_start_january = summary_starting_at(from_start_bills, january_start)
            .expect("the from-start run closed January");
        assert_eq!(containing.period_start, from_start_january.period_start);
        assert_eq!(containing.period_end, from_start_january.period_end);
        assert!(
            containing.fixed_charge_usd < from_start_january.fixed_charge_usd,
            "the first period's fixed charge is prorated: {} < {}",
            containing.fixed_charge_usd,
            from_start_january.fixed_charge_usd
        );
        // The proration: 18.5 of January's 31 days active.
        let attach_time = january_start + chrono::Duration::hours(ATTACH_STEP as i64);
        let fraction = (containing.period_end - attach_time).num_seconds() as f64
            / (containing.period_end - containing.period_start).num_seconds() as f64;
        assert_eq!(
            containing.fixed_charge_usd.to_bits(),
            (10.0_f64 * fraction).to_bits(),
            "the fixed charge is the full charge by the active fraction"
        );
        assert!(
            containing.total_import_kwh < from_start_january.total_import_kwh,
            "only the steps from the attach on accrue to the containing period"
        );

        // Every later period is bitwise the from-start run's.
        for bill in &mid_run_bills[1..] {
            let matching = summary_starting_at(from_start_bills, bill.period_start)
                .expect("each later period closed in the from-start run too");
            assert_billing_bitwise_equal(bill, matching);
        }
    }

    /// A tariff attached exactly at a period boundary opens the new
    /// period, and the boundary step's energy books to it. The from-start
    /// run books the boundary step to the new period too: its close fires
    /// on the fold whose end reaches the boundary, before the boundary
    /// step's own fold. Both routes agree; every kWh is billed exactly
    /// once.
    #[test]
    fn a_tariff_attached_at_a_period_boundary_books_the_boundary_step_to_the_new_period() {
        let tz = chrono_tz::America::Denver;
        let mut from_start = bestest_dwelling();
        from_start
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff from the start");

        // Hourly steps: the boundary is Feb 1 00:00, the start of step
        // 744, so the 745th fold is the boundary step. The first 744
        // powers are January's own steps.
        const BOUNDARY_STEP: usize = 744;
        let powers = net_power_w(&mut from_start, BOUNDARY_STEP + 1);

        let mut at_boundary = bestest_dwelling();
        net_power_w(&mut at_boundary, BOUNDARY_STEP);
        at_boundary
            .set_tariff(flat_tariff(), tz)
            .expect("attach exactly at the boundary");

        // Past the February close (step 1415) on both runs.
        net_power_w(&mut from_start, 1500 - BOUNDARY_STEP - 1);
        net_power_w(&mut at_boundary, 1500 - BOUNDARY_STEP);

        let from_start_bills = from_start.billing_summaries();
        let at_boundary_bills = at_boundary.billing_summaries();

        // The attached run has no January bill: the attach opened
        // February.
        let january_start = at_boundary.clock.start_time.with_timezone(&tz);
        assert!(
            summary_starting_at(at_boundary_bills, january_start).is_none(),
            "an attach at the boundary opens the new period: no January bill exists"
        );
        let february_start = outgoing_end(january_start);
        let attached_february = summary_starting_at(at_boundary_bills, february_start)
            .expect("the attached run closes February");
        let from_start_february = summary_starting_at(from_start_bills, february_start)
            .expect("the from-start run closes February");

        // The from-start run's January holds its own steps only: the
        // boundary step is not among them. The sum is computed as the
        // evaluator's update computes it (the positive part of each
        // step's net electric power in kW times one hour), in step order.
        let from_start_january = summary_starting_at(from_start_bills, january_start)
            .expect("the from-start run closed January");
        let mut january_import_j = 0.0f64;
        for power in &powers[..BOUNDARY_STEP] {
            january_import_j += power.max(0.0) * 3600.0;
        }
        let january_sum = uom::si::f64::Energy::new::<uom::si::energy::joule>(january_import_j)
            .get::<uom::si::energy::kilowatt_hour>();
        assert_eq!(
            from_start_january.total_import_kwh.to_bits(),
            january_sum.to_bits(),
            "January's total is its own steps' import, on bits: the boundary step books elsewhere"
        );

        // The boundary step's energy books to the new period on both
        // runs: the attached run's February can hold nothing before the
        // attach, so bitwise-equal totals place the boundary step in the
        // from-start run's February too.
        assert_eq!(
            attached_february.total_import_kwh.to_bits(),
            from_start_february.total_import_kwh.to_bits(),
            "the boundary step's energy books to the new period on both runs: {} vs {}",
            attached_february.total_import_kwh,
            from_start_february.total_import_kwh
        );

        // February is a period opened at its own boundary on both runs: no
        // proration at a boundary attach, the fixed charges bitwise equal.
        assert_eq!(
            attached_february.fixed_charge_usd.to_bits(),
            from_start_february.fixed_charge_usd.to_bits(),
            "a boundary attach bills the new period in full"
        );
    }

    /// Replacing a tariff closes the outgoing open period with its
    /// accruals: the bill exists, covering the span the outgoing tariff
    /// served, and the replacement opens the period containing the switch
    /// step with its charges prorated from it.
    #[test]
    fn replacing_a_tariff_closes_the_outgoing_period() {
        let tz = chrono_tz::America::Denver;
        let mut replaced = bestest_dwelling();
        replaced
            .set_tariff(flat_tariff(), tz)
            .expect("attach the outgoing tariff");

        // The accruals the outgoing period holds at the switch, read from
        // a twin that is stepped the same and never replaced.
        let mut twin = bestest_dwelling();
        twin.set_tariff(flat_tariff(), tz)
            .expect("attach the outgoing tariff");
        const SWITCH_STEP: usize = 300;
        net_power_w(&mut replaced, SWITCH_STEP);
        net_power_w(&mut twin, SWITCH_STEP);
        let accruals = twin
            .tariff_evaluator()
            .expect("the twin carries the tariff")
            .current_metrics()
            .expect("the twin's open period resolves");

        let mut expensive = flat_tariff();
        expensive.energy_rates[0].rate_per_kwh = 0.20;
        expensive.fixed_charges.monthly_usd = 20.0;
        replaced
            .set_tariff(expensive, tz)
            .expect("replace the tariff");

        let bills = replaced.billing_summaries();
        assert_eq!(bills.len(), 1, "exactly the outgoing period's bill exists");
        let outgoing = &bills[0];
        let january_start = replaced.clock.start_time.with_timezone(&tz);
        let switch_time = january_start + chrono::Duration::hours(SWITCH_STEP as i64);
        assert_eq!(outgoing.period_start, accruals.period_start);
        assert_eq!(outgoing.period_end, switch_time);
        assert_eq!(
            outgoing.total_import_kwh.to_bits(),
            accruals.total_import_kwh.to_bits(),
            "the outgoing bill carries the accruals"
        );
        // The served span: 300 of January's 744 hours.
        let full_month_seconds = (outgoing_end(january_start) - january_start).num_seconds() as f64;
        let fraction = (switch_time - january_start).num_seconds() as f64 / full_month_seconds;
        assert_eq!(
            outgoing.fixed_charge_usd.to_bits(),
            (10.0_f64 * fraction).to_bits(),
            "the outgoing fixed charge is prorated to the served span"
        );

        // The replacement opens the period containing the switch step: its
        // first bill, at the February boundary, is prorated from the
        // switch, and it carries the replacement's accruals.
        net_power_w(&mut replaced, 500);
        let bills = replaced.billing_summaries();
        assert_eq!(bills.len(), 2, "the replacement closed the February period");
        let replacement_bill = &bills[1];
        let switch_to_boundary =
            (replacement_bill.period_end - switch_time).num_seconds() as f64 / full_month_seconds;
        assert_eq!(
            replacement_bill.fixed_charge_usd.to_bits(),
            (20.0_f64 * switch_to_boundary).to_bits(),
            "the replacement's fixed charge is prorated from the switch step"
        );
        assert!(
            replacement_bill.total_import_kwh > 0.0,
            "the replacement's accruals carried into its first bill"
        );
    }

    /// The price pipeline's precedence rule (docs/PHYSICS_DECISIONS.md):
    /// an explicitly applied price signal is the operator's hand and wins
    /// for the one step it was applied on; the attached tariff evaluator
    /// is the background feed and governs every step no explicit price
    /// was applied on. The red state at the parent was the evaluator's
    /// unconditional per-step overwrite: with a tariff attached, a price
    /// applied through `set_price_signal` (the fleet's
    /// `set_price_signal_all` and the HELICS `grid/price` topic included)
    /// never reached the environment view every consumer reads.
    #[test]
    fn an_applied_price_wins_over_the_attached_tariff_on_its_step() {
        let tz = chrono_tz::America::Denver;
        let mut dwelling = bestest_dwelling();
        dwelling
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");

        // The tariff-only step: the background feed's price flows. The
        // flat fixture's import rate is 0.15 currency/kWh.
        dwelling.step().expect("the tariff-only step");
        assert_eq!(
            dwelling.latest_env.price_signal.electricity_price,
            Some(0.15),
            "a step with no applied price carries the tariff's signal"
        );

        // The operator's hand: the applied signal flows whole, import and
        // export both, on the step it was applied.
        dwelling.set_price_signal(PriceSignal {
            electricity_price: Some(0.42),
            export_price: Some(0.05),
            ghg_intensity: None,
        });
        dwelling.step().expect("the applied step");
        let applied = &dwelling.latest_env.price_signal;
        assert_eq!(
            applied.electricity_price,
            Some(0.42),
            "the explicitly applied price wins over the attached tariff for its step"
        );
        assert_eq!(
            applied.export_price,
            Some(0.05),
            "the applied signal's export price flows whole: the tariff's export feed does not replace it"
        );

        // The next step applies nothing: the tariff's feed resumes.
        dwelling.step().expect("the step after the application");
        assert_eq!(
            dwelling.latest_env.price_signal.electricity_price,
            Some(0.15),
            "the applied price governs exactly its own step; the tariff resumes after"
        );
    }

    /// The no-tariff arm of the same pipeline: the applied price is the
    /// only source and flows every step. Pins the marker's introduction
    /// against the arm that was already correct.
    #[test]
    fn an_applied_price_flows_every_step_without_a_tariff() {
        let mut dwelling = bestest_dwelling();
        dwelling.set_price_signal(PriceSignal {
            electricity_price: Some(0.30),
            export_price: None,
            ghg_intensity: None,
        });
        for _ in 0..3 {
            dwelling.step().expect("step");
        }
        assert_eq!(
            dwelling.latest_env.price_signal.electricity_price,
            Some(0.30),
            "with no tariff attached the stored signal is the run's price"
        );
    }

    /// The tariff has no GHG feed: the carbon intensity an applied price
    /// carried is the run's only source, so it survives the tariff's
    /// resumption instead of resetting with the step's environment
    /// recompute. The red state at the parent read the intensity back
    /// from the environment view `update_in_place` had just reset, so the
    /// stored field was published as `None` from the first tariff step
    /// on: the wipe the price channel's per-field update exists to stop,
    /// one step past the application.
    #[test]
    fn a_tariff_step_carries_the_applied_ghg_intensity() {
        let tz = chrono_tz::America::Denver;
        let mut dwelling = bestest_dwelling();
        dwelling
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");
        dwelling.set_price_signal(PriceSignal {
            electricity_price: Some(0.42),
            export_price: Some(0.05),
            ghg_intensity: Some(0.33),
        });
        dwelling.step().expect("the applied step");
        assert_eq!(
            dwelling.latest_env.price_signal.ghg_intensity,
            Some(0.33),
            "the applied signal's intensity flows on its step"
        );
        dwelling.step().expect("the tariff step");
        assert_eq!(
            dwelling.latest_env.price_signal.ghg_intensity,
            Some(0.33),
            "the tariff feeds no intensity: the stored one carries"
        );
        assert_eq!(
            dwelling.latest_env.price_signal.electricity_price,
            Some(0.15),
            "the tariff's import price governs the same step"
        );
    }

    /// An update naming no field applies nothing: it neither marks the
    /// step (so the tariff keeps governing) nor records the external
    /// input. The red state at the parent set the marker
    /// unconditionally, so an all-`None` update won its step with a
    /// stored signal of `None`s and the tariff's price vanished.
    #[test]
    fn an_update_naming_no_field_leaves_the_tariff_in_charge() {
        let tz = chrono_tz::America::Denver;
        let mut dwelling = bestest_dwelling();
        dwelling
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");
        dwelling.update_price_signal(PriceSignal::default());
        dwelling.step().expect("the step");
        assert_eq!(
            dwelling.latest_env.price_signal.electricity_price,
            Some(0.15),
            "an all-None update applies nothing: the tariff governs"
        );
        let result = dwelling.finish().expect("the run finishes");
        assert!(
            !result
                .provenance
                .replay_blockers
                .contains(&hares_types::ReplayBlocker::ExternalInput),
            "a no-op update records no external input"
        );
    }

    /// The end of the billing period that starts at `start` under the
    /// fixture's monthly cycle: the anniversary day of the next month.
    fn outgoing_end(start: chrono::DateTime<chrono_tz::Tz>) -> chrono::DateTime<chrono_tz::Tz> {
        use chrono::{Datelike, TimeZone};
        let (year, month) = if start.month() == 12 {
            (start.year() + 1, 1)
        } else {
            (start.year(), start.month() + 1)
        };
        start
            .timezone()
            .with_ymd_and_hms(year, month, start.day(), 0, 0, 0)
            .earliest()
            .expect("the next anniversary is a valid instant")
    }

    /// A dwelling checkpointed mid-run with a tariff attached resumes so
    /// that every later step result and every later billing summary is
    /// bitwise the continuous run's.
    #[test]
    fn a_resumed_dwelling_with_a_tariff_equals_the_continuous_run() {
        let tz = chrono_tz::America::Denver;
        let mut continuous = bestest_dwelling();
        continuous
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");

        // Past the January close (the first step whose start reaches
        // February 1), in the middle of the February period.
        const CHECKPOINT_AT: usize = 800;
        net_power_w(&mut continuous, CHECKPOINT_AT);
        let checkpoint = continuous.save_checkpoint().expect("checkpoint");
        assert!(
            checkpoint.tariff_state.is_some(),
            "the checkpoint carries the tariff evaluator's state"
        );

        let mut resumed = bestest_dwelling();
        resumed.load_checkpoint(checkpoint).expect("restore");
        assert!(
            resumed.tariff_evaluator().is_some(),
            "the restored dwelling carries the tariff"
        );

        // Continue both runs past the February close (step 1416).
        const TAIL: usize = 700;
        let continuous_tail: Vec<StepResult> = (0..TAIL)
            .map(|_| continuous.step().expect("step"))
            .collect();
        let resumed_tail: Vec<StepResult> =
            (0..TAIL).map(|_| resumed.step().expect("step")).collect();

        for (i, (a, b)) in continuous_tail.iter().zip(resumed_tail.iter()).enumerate() {
            assert_eq!(a.timestamp, b.timestamp, "step {i} timestamp");
            assert_eq!(
                a.net_electric_power_w.to_bits(),
                b.net_electric_power_w.to_bits(),
                "step {i} net power"
            );
            assert_eq!(
                a.hvac_heating_w.to_bits(),
                b.hvac_heating_w.to_bits(),
                "step {i} hvac heating"
            );
            assert_eq!(
                a.hvac_cooling_w.to_bits(),
                b.hvac_cooling_w.to_bits(),
                "step {i} hvac cooling"
            );
            assert_eq!(
                a.gas_power_w.to_bits(),
                b.gas_power_w.to_bits(),
                "step {i} gas"
            );
        }

        // The billing summaries are bitwise the continuous run's, the
        // January bill the checkpoint carried included: the summaries
        // travel in their own section.
        let continuous_bills = continuous.billing_summaries();
        let resumed_bills = resumed.billing_summaries();
        assert_eq!(
            resumed_bills.len(),
            continuous_bills.len(),
            "the resumed run holds the closed bills and closes the same periods"
        );
        for (i, bill) in resumed_bills.iter().enumerate() {
            assert_billing_bitwise_equal(bill, &continuous_bills[i]);
        }
    }

    /// A dwelling checkpointed mid-run over a demand/ratchet tariff
    /// resumes so its post-resume billing summaries are bitwise the
    /// continuous run's: a 30 minute demand window at 900 s steps (two
    /// samples, the ring head rotating), a TOU tariff with a coincident
    /// and a peak-period demand rate, a two-month ratchet whose prior
    /// peaks the January close populated, and the window's running sum,
    /// count and push cadence (a re-sum falls inside the resumed tail)
    /// all restore exactly. The checkpoint sits so the February period's
    /// unique window-average maximum falls inside the resumed span: a
    /// dropped running sum or a lost ratchet history moves the February
    /// summary off the continuous run's bits.
    #[test]
    fn a_resumed_dwelling_restores_the_demand_window_ratchet_and_tou_peaks() {
        let tz = chrono_tz::UTC;
        let mut continuous = dwelling_at_900s();
        continuous
            .set_tariff(tou_demand_tariff(), tz)
            .expect("attach the tariff");

        // The checkpoint sits after the January close (the step whose
        // start is Feb 1 00:00 UTC), with the open February period holding
        // accruals, the window's push count off a re-sum boundary, and the
        // ring head on the window's second slot (the push count is odd).
        const CHECKPOINT_AT: usize = 3051;
        net_power_w(&mut continuous, CHECKPOINT_AT);
        assert_eq!(
            continuous.billing_summaries().len(),
            1,
            "January closed before the checkpoint"
        );
        let checkpoint = continuous.save_checkpoint().expect("checkpoint");
        assert!(
            checkpoint.tariff_state.is_some(),
            "the checkpoint carries the tariff evaluator's state"
        );

        let mut resumed = dwelling_at_900s();
        resumed.load_checkpoint(checkpoint).expect("restore");
        assert!(
            resumed.tariff_evaluator().is_some(),
            "the restored dwelling carries the tariff"
        );

        // The tail crosses the February close (the step whose start is
        // Mar 1 00:00 UTC) and the window's re-sum cadence (the push count
        // passes a multiple of 1000 well inside the tail). The run
        // simulates 2024's Feb 29 as a typical year without Feb 29
        // records, so its end sits 96 steps (the skipped day) before the
        // calendar arithmetic's 5800.
        const TAIL: usize = 2653;
        for i in 0..TAIL {
            let continuous_step = continuous.step().expect("step");
            let resumed_step = resumed.step().expect("step");
            assert_eq!(
                continuous_step.net_electric_power_w.to_bits(),
                resumed_step.net_electric_power_w.to_bits(),
                "step {i} net power"
            );
        }

        // The February bill is bitwise the continuous run's: its demand
        // charges ratchet against January's restored peaks, built from the
        // restored window's averages. The January bill itself rides the
        // checkpoint's summaries section.
        let continuous_bills = continuous.billing_summaries();
        let resumed_bills = resumed.billing_summaries();
        assert_eq!(
            resumed_bills.len(),
            continuous_bills.len(),
            "the resumed run holds January and closes February, the continuous run's summaries"
        );
        for (continuous_bill, resumed_bill) in continuous_bills.iter().zip(resumed_bills) {
            assert_billing_bitwise_equal(resumed_bill, continuous_bill);
        }
        assert!(
            resumed_bills
                .last()
                .expect("February closed")
                .demand_charge_usd
                > 0.0,
            "the February demand charge is nonzero: the restored window and ratchet state are load-bearing"
        );
    }

    /// The switch step the replacement-across-a-resume pins share: Jan 13
    /// 12:00, inside the January period.
    const REPLACEMENT_SWITCH_STEP: usize = 300;

    /// The two runs the post-resume replacement pins compare: a continuous
    /// run that replaces its tariff at the switch step, and a run that
    /// checkpoints at the switch step, restores onto a fresh dwelling and
    /// replaces there. Returned after the replacement's outgoing bill has
    /// closed on both.
    fn replacement_across_a_resume() -> (Dwelling, Dwelling) {
        let tz = chrono_tz::America::Denver;
        let mut expensive = flat_tariff();
        expensive.energy_rates[0].rate_per_kwh = 0.20;
        expensive.fixed_charges.monthly_usd = 20.0;

        let mut continuous = bestest_dwelling();
        continuous
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");
        net_power_w(&mut continuous, REPLACEMENT_SWITCH_STEP);
        continuous
            .set_tariff(expensive.clone(), tz)
            .expect("replace the tariff");

        let mut checkpointed = bestest_dwelling();
        checkpointed
            .set_tariff(flat_tariff(), tz)
            .expect("attach the tariff");
        net_power_w(&mut checkpointed, REPLACEMENT_SWITCH_STEP);
        let checkpoint = checkpointed.save_checkpoint().expect("checkpoint");
        let mut resumed = bestest_dwelling();
        resumed.load_checkpoint(checkpoint).expect("restore");
        resumed
            .set_tariff(expensive, tz)
            .expect("replace the tariff after the resume");

        (continuous, resumed)
    }

    /// A fresh tariff attached to a restored dwelling bills exactly as the
    /// continuous analogue's replacement does: the fresh attach runs
    /// activate_at over the restored billing state, the outgoing period
    /// closes on the restored accruals, and every later bill is bitwise
    /// the continuous run's.
    #[test]
    fn a_tariff_attached_after_a_resume_bills_like_the_continuous_run() {
        let (mut continuous, mut resumed) = replacement_across_a_resume();

        // Past the February close (step 1416).
        net_power_w(&mut continuous, 1200);
        net_power_w(&mut resumed, 1200);

        let continuous_bills = continuous.billing_summaries();
        let resumed_bills = resumed.billing_summaries();
        assert_eq!(
            resumed_bills.len(),
            continuous_bills.len(),
            "both runs close the outgoing period and February"
        );
        for (a, b) in resumed_bills.iter().zip(continuous_bills.iter()) {
            assert_billing_bitwise_equal(a, b);
        }
    }

    /// A replacement across a resume closes the outgoing period with the
    /// accruals the restored evaluator held, and opens the replacement's
    /// period at the switch step: its first bill, at the February
    /// boundary, is prorated from the switch instant.
    #[test]
    fn a_replacement_across_a_resume_closes_the_outgoing_period_with_its_accruals() {
        let tz = chrono_tz::America::Denver;
        let (mut continuous, mut resumed) = replacement_across_a_resume();

        // The outgoing bill the replacement closed, on both runs.
        assert_eq!(
            continuous.billing_summaries().len(),
            1,
            "exactly the outgoing period's bill exists on the continuous run"
        );
        assert_eq!(
            resumed.billing_summaries().len(),
            1,
            "exactly the outgoing period's bill exists on the resumed run"
        );
        let continuous_outgoing = &continuous.billing_summaries()[0];
        let resumed_outgoing = &resumed.billing_summaries()[0];
        assert_billing_bitwise_equal(resumed_outgoing, continuous_outgoing);

        // The outgoing period closed at the switch step, carrying the
        // accruals.
        let january_start = resumed.clock.start_time.with_timezone(&tz);
        let switch_time = january_start + chrono::Duration::hours(REPLACEMENT_SWITCH_STEP as i64);
        assert_eq!(resumed_outgoing.period_end, switch_time);
        assert!(
            resumed_outgoing.total_import_kwh > 0.0,
            "the outgoing bill carries the accruals"
        );

        // The replacement's period opens at the switch step: its first
        // bill, at the February boundary (step 744), is prorated from the
        // switch, and the tail stops before the March close.
        net_power_w(&mut continuous, 500);
        net_power_w(&mut resumed, 500);
        let continuous_bills = continuous.billing_summaries();
        let resumed_bills = resumed.billing_summaries();
        assert_eq!(
            resumed_bills.len(),
            2,
            "the replacement closed the February period"
        );
        let replacement_bill = &resumed_bills[1];
        assert_eq!(
            replacement_bill.period_start, january_start,
            "the replacement opens the period containing the switch step"
        );
        let full_month_seconds = (outgoing_end(january_start) - january_start).num_seconds() as f64;
        let switch_to_boundary =
            (replacement_bill.period_end - switch_time).num_seconds() as f64 / full_month_seconds;
        assert_eq!(
            replacement_bill.fixed_charge_usd.to_bits(),
            (20.0_f64 * switch_to_boundary).to_bits(),
            "the replacement's fixed charge is prorated from the switch step"
        );
        assert_billing_bitwise_equal(replacement_bill, &continuous_bills[1]);
    }

    /// A checkpoint whose stream cursor is not past every restored built-in
    /// driver's stream is rejected: restoring it would let the next driver
    /// share a live driver's stream.
    #[test]
    fn a_checkpoint_cursor_behind_a_restored_driver_is_rejected() {
        let mut continuous = bestest_dwelling();
        add_driven_ev(&mut continuous, "EV1");
        let ev1 = continuous.remove_equipment("EV1").expect("remove EV1");
        continuous.add_equipment(ev1).expect("add EV1 back");
        net_power_w(&mut continuous, 4);
        let mut checkpoint = continuous.save_checkpoint().expect("checkpoint");
        checkpoint.next_ev_driver_stream = 1;

        let mut resumed = bestest_dwelling();
        add_driven_ev(&mut resumed, "EV1");
        let err = resumed
            .load_checkpoint(checkpoint)
            .expect_err("a cursor behind EV1's restored stream is rejected");
        assert!(err.to_string().contains("stream"), "got: {err}");
    }

    /// An EV replaced in kind by an EV with other driving parameters gets
    /// a driver built for the replacement, as if it had been removed and
    /// the replacement added.
    #[test]
    fn replacing_an_ev_in_kind_rebuilds_its_driver_for_the_new_ev() {
        let ev_of = |capacity_kwh: f64, env: &EnvironmentState| -> Box<dyn Equipment> {
            let config: hares_equipment::EvConfig = serde_json::from_value(serde_json::json!({
                "capacity_j": capacity_kwh * 3.6e6,
                "charging_level": "L2",
                "max_charging_power_w": 7200.0,
            }))
            .expect("EvConfig");
            let config = EquipmentConfig::from_typed("EV1".to_string(), "EV".to_string(), config)
                .expect("typed EV config");
            let mut ev = EquipmentRegistry::new()
                .create("EV", config.clone())
                .expect("create EV");
            ev.init(&config, env).expect("init EV");
            ev
        };
        let mut replaced = bestest_dwelling();
        let mut re_added = bestest_dwelling();
        for dwelling in [&mut replaced, &mut re_added] {
            let small = ev_of(30.0, &dwelling.latest_env);
            dwelling.add_equipment(small).expect("add the 30 kWh EV");
        }
        let large = ev_of(100.0, &replaced.latest_env);
        if let Err(err) = replaced.replace_equipment("EV1", large) {
            panic!("replace in kind: {err}");
        }
        re_added
            .remove_equipment("EV1")
            .expect("remove the 30 kWh EV");
        let large = ev_of(100.0, &re_added.latest_env);
        re_added.add_equipment(large).expect("add the 100 kWh EV");

        assert_eq!(
            driver_stream(&replaced, "EV1"),
            driver_stream(&re_added, "EV1")
        );
        assert_eq!(
            net_power_w(&mut replaced, 48),
            net_power_w(&mut re_added, 48)
        );
        assert_eq!(
            actor_telemetry(&replaced, "EvDriver:EV1"),
            actor_telemetry(&re_added, "EvDriver:EV1")
        );
    }

    /// An EV replaced mid-run by an identically configured EV keeps its
    /// driver and the driver's state: the actor seed compared on a
    /// replacement holds build parameters, not the pack's aged state.
    #[test]
    fn an_identical_ev_replaced_mid_run_keeps_its_driver() {
        let mut dwelling = bestest_dwelling();
        add_driven_ev(&mut dwelling, "EV1");
        net_power_w(&mut dwelling, 30);
        let stream = driver_stream(&dwelling, "EV1");
        let telemetry = actor_telemetry(&dwelling, "EvDriver:EV1");

        let identical = driven_ev("EV1", &dwelling.latest_env);
        if let Err(err) = dwelling.replace_equipment("EV1", identical) {
            panic!("replace in kind: {err}");
        }

        assert_eq!(driver_stream(&dwelling, "EV1"), stream);
        assert_eq!(actor_telemetry(&dwelling, "EvDriver:EV1"), telemetry);
    }

    /// An actor bound to `Target` that sends a power setpoint while
    /// declaring no capabilities, from `decide` or from `adjust_for_pv`,
    /// to `Target` or, when `to_other` is set, to another equipment.
    struct Undeclared {
        from_pv: bool,
        to_other: bool,
        target: [crate::ActorTarget; 1],
    }

    impl Undeclared {
        fn send(&self, out: &mut Vec<hares_control::DispatchRequest>) {
            let signal = ControlSignal::PowerSetpoint {
                active_power_w: 0.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            };
            let target = if self.to_other { "Other" } else { "Target" };
            out.push(hares_control::DispatchRequest {
                target: DispatchTarget::ByName(Arc::from(target)),
                priority: PriorityTier::from(&signal),
                signal,
            });
        }
    }

    impl crate::Actor for Undeclared {
        fn name(&self) -> &str {
            "Undeclared"
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn dispatch_targets(&self) -> &[crate::ActorTarget] {
            &self.target
        }
        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            out: &mut Vec<hares_control::DispatchRequest>,
        ) {
            if !self.from_pv {
                self.send(out);
            }
        }
        fn adjust_for_pv(
            &mut self,
            _pv_kw: f64,
            _env: &hares_types::EnvironmentState,
            out: &mut Vec<hares_control::DispatchRequest>,
        ) {
            if self.from_pv {
                self.send(out);
            }
        }
    }

    fn step_with_undeclared(actor: Undeclared) -> Result<StepResult> {
        let mut dwelling = bestest_dwelling();
        for name in ["Target", "Other"] {
            dwelling
                .add_equipment(Box::new(TestEquipment::new(
                    name,
                    ControlCapabilities::POWER_SETPOINT,
                )))
                .expect("add the equipment");
        }
        dwelling.add_actor(Box::new(actor)).expect("add the actor");
        dwelling.step()
    }

    /// The re-evaluation after PV output holds a bound actor to its
    /// declaration as its decision does.
    #[test]
    fn an_undeclared_signal_from_the_pv_re_evaluation_fails_the_step() {
        let err = step_with_undeclared(Undeclared {
            from_pv: true,
            to_other: false,
            target: bound_to("Target"),
        })
        .expect_err("an undeclared signal fails the step");
        assert!(err.to_string().contains("Undeclared"), "got: {err}");
    }

    /// The declaration covers what an actor sends its bound target; a
    /// signal it sends another equipment is that equipment's to accept.
    #[test]
    fn a_bound_actors_declaration_covers_only_its_target() {
        step_with_undeclared(Undeclared {
            from_pv: false,
            to_other: true,
            target: bound_to("Target"),
        })
        .expect("a signal to another equipment is not held to the declaration");
    }

    /// An actor bound to one equipment that sends a signal its declared
    /// capabilities omit fails the step, naming the actor: the declaration
    /// replacements are checked against is the set of signals the actor
    /// sends.
    #[test]
    fn a_bound_actor_sending_an_undeclared_signal_fails_the_step() {
        struct Undeclared([crate::ActorTarget; 1]);
        impl crate::Actor for Undeclared {
            fn name(&self) -> &str {
                "Undeclared"
            }
            fn output_variables(&self) -> &[TelemetryField] {
                &[]
            }

            fn dispatch_targets(&self) -> &[crate::ActorTarget] {
                &self.0
            }
            fn decide(
                &mut self,
                _env: &hares_types::EnvironmentState,
                out: &mut Vec<hares_control::DispatchRequest>,
            ) {
                let signal = ControlSignal::PowerSetpoint {
                    active_power_w: 0.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                };
                out.push(hares_control::DispatchRequest {
                    target: DispatchTarget::ByName(Arc::from("Target")),
                    priority: PriorityTier::from(&signal),
                    signal,
                });
            }
        }
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_equipment(Box::new(TestEquipment::new(
                "Target",
                ControlCapabilities::POWER_SETPOINT,
            )))
            .expect("add the target");
        dwelling
            .add_actor(Box::new(Undeclared(bound_to("Target"))))
            .expect("add the actor");

        let err = dwelling
            .step()
            .expect_err("an undeclared signal fails the step");
        assert!(err.to_string().contains("Undeclared"), "got: {err}");
    }

    /// Replacing equipment in kind with equipment that rejects an actor's
    /// signals evicts that actor rather than leaving it dispatching to a
    /// target that refuses every command.
    #[test]
    fn replace_in_kind_evicts_actors_whose_signals_the_replacement_rejects() {
        let mut dwelling = bestest_dwelling();
        add_driven_ev(&mut dwelling, "EV1");
        let stream = driver_stream(&dwelling, "EV1");

        let another_ev = driven_ev("EV1", &dwelling.latest_env);
        if let Err(err) = dwelling.replace_equipment("EV1", another_ev) {
            panic!("replace the EV with another EV: {err}");
        }
        assert_eq!(
            driver_stream(&dwelling, "EV1"),
            stream,
            "an EV accepts its driver's signals, so the driver stays"
        );

        if let Err(err) = dwelling.replace_equipment(
            "EV1",
            Box::new(TestEquipment::new(
                "EV1",
                ControlCapabilities::POWER_SETPOINT,
            )),
        ) {
            panic!("replace in kind: {err}");
        }

        assert!(
            !actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()),
            "the driver must leave with the EV: {:?}",
            actor_names(&dwelling)
        );
    }

    /// Replacing an `Auto` EV with a `Manual` one evicts the built-in
    /// driver: the replacement's actor seed is `None`, so no driver is
    /// built for it and the evicted driver's name leaves the
    /// auto-registered set.
    #[test]
    fn replacing_an_auto_ev_with_a_manual_ev_evicts_the_built_in_driver() {
        let mut dwelling = bestest_dwelling();
        add_driven_ev(&mut dwelling, "EV1");
        assert!(actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()));

        let manual = driven_ev_with_driver_mode("EV1", &dwelling.latest_env, Some("Manual"));
        if let Err(err) = dwelling.replace_equipment("EV1", manual) {
            panic!("replace the Auto EV with a Manual EV: {err}");
        }
        assert!(
            !actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()),
            "an Auto -> Manual replacement must evict the built-in driver: {:?}",
            actor_names(&dwelling)
        );
        assert!(
            !dwelling
                .auto_registered_actor_names
                .contains("EvDriver:EV1"),
            "the evicted driver's name must leave the auto-registered set"
        );
    }

    /// Replacing a `Manual` EV with an `Auto` one attaches the built-in
    /// driver: the replacement's actor seed is `Some`, so the driver the
    /// evicted actorless EV never had is built.
    #[test]
    fn replacing_a_manual_ev_with_an_auto_ev_attaches_the_built_in_driver() {
        let mut dwelling = bestest_dwelling();
        let manual = driven_ev_with_driver_mode("EV1", &dwelling.latest_env, Some("Manual"));
        dwelling.add_equipment(manual).expect("add the Manual EV");
        assert!(!actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()));

        let auto = driven_ev("EV1", &dwelling.latest_env);
        if let Err(err) = dwelling.replace_equipment("EV1", auto) {
            panic!("replace the Manual EV with an Auto EV: {err}");
        }
        assert!(
            actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()),
            "a Manual -> Auto replacement must attach the built-in driver: {:?}",
            actor_names(&dwelling)
        );
    }

    /// A `Manual -> Auto` replacement builds no driver when a user actor
    /// already holds the canonical `EvDriver:<name>`: the user actor stays
    /// and the built-in seed is suppressed by the taken name.
    #[test]
    fn replacing_a_manual_ev_whose_name_a_user_driver_holds_attaches_no_built_in() {
        let mut dwelling = bestest_dwelling();
        let manual = driven_ev_with_driver_mode("EV1", &dwelling.latest_env, Some("Manual"));
        dwelling
            .add_equipment_with_actors(
                manual,
                vec![Box::new(StubActor {
                    name: "EvDriver:EV1".to_string(),
                })],
            )
            .expect("add the Manual EV with a user driver");

        let auto = driven_ev("EV1", &dwelling.latest_env);
        if let Err(err) = dwelling.replace_equipment("EV1", auto) {
            panic!("replace the Manual EV with an Auto EV: {err}");
        }
        assert!(
            actor_names(&dwelling).contains(&"EvDriver:EV1".to_string()),
            "the user driver must stay: {:?}",
            actor_names(&dwelling)
        );
        assert!(
            !dwelling
                .auto_registered_actor_names
                .contains("EvDriver:EV1"),
            "the name-holding actor is the caller's, not auto-registered"
        );
    }

    /// An omitted-`Auto` EV replaced by an explicit-`Auto` EV keeps its
    /// driver and stream: the two configurations produce the same
    /// `ActorSeed`, so the replacement takes over in place.
    #[test]
    fn replacing_an_omitted_auto_ev_with_an_explicit_auto_ev_keeps_the_driver() {
        let mut dwelling = bestest_dwelling();
        add_driven_ev(&mut dwelling, "EV1");
        let stream = driver_stream(&dwelling, "EV1");

        let explicit_auto = driven_ev_with_driver_mode("EV1", &dwelling.latest_env, Some("Auto"));
        if let Err(err) = dwelling.replace_equipment("EV1", explicit_auto) {
            panic!("replace the omitted-Auto EV with an explicit-Auto EV: {err}");
        }
        assert_eq!(
            driver_stream(&dwelling, "EV1"),
            stream,
            "an explicit-Auto replacement must keep the driver and its stream"
        );
    }

    /// A `Manual` EV consumes no EV-driver stream and does not disturb a
    /// sibling `Auto` EV's driver: with a `Manual` EV added between two
    /// `Auto` EVs, each `Auto` driver holds exactly the stream it holds in
    /// a control dwelling with no `Manual` EV. A `Manual` EV that consumed
    /// a stream would shift the second `Auto` EV's stream and fail here.
    #[test]
    fn a_manual_ev_does_not_shift_a_sibling_auto_evs_driver_stream() {
        let mut mixed = bestest_dwelling();
        add_driven_ev(&mut mixed, "EV_AUTO");
        let manual = driven_ev_with_driver_mode("EV_MANUAL", &mixed.latest_env, Some("Manual"));
        mixed.add_equipment(manual).expect("add the Manual EV");
        add_driven_ev(&mut mixed, "EV_AUTO2");

        let mut control = bestest_dwelling();
        add_driven_ev(&mut control, "EV_AUTO");
        add_driven_ev(&mut control, "EV_AUTO2");

        assert_eq!(
            driver_stream(&mixed, "EV_AUTO"),
            driver_stream(&control, "EV_AUTO"),
            "the first Auto EV's stream must be unchanged by the Manual EV"
        );
        assert_eq!(
            driver_stream(&mixed, "EV_AUTO2"),
            driver_stream(&control, "EV_AUTO2"),
            "the Manual EV must not consume the second Auto EV's stream"
        );
        assert_ne!(
            driver_stream(&mixed, "EV_AUTO"),
            driver_stream(&mixed, "EV_AUTO2"),
            "the two Auto EVs still drive on distinct streams"
        );

        // The cursor must also remain aligned for the next driver, not merely
        // leave the two existing drivers on the expected streams.
        add_driven_ev(&mut mixed, "EV_AUTO3");
        add_driven_ev(&mut control, "EV_AUTO3");
        assert_eq!(
            driver_stream(&mixed, "EV_AUTO3"),
            driver_stream(&control, "EV_AUTO3"),
            "the next Auto EV must take the same fresh stream in both rosters"
        );
        assert_ne!(
            driver_stream(&mixed, "EV_AUTO3"),
            driver_stream(&mixed, "EV_AUTO2"),
            "the next driver must not alias the preceding Auto EV's stream"
        );
    }

    /// Every rejected add or replace returns `RejectedEquipment`, whether
    /// or not the candidate raised warnings, with the reason inside.
    #[test]
    fn rejected_add_and_replace_return_rejected_equipment_without_warnings() {
        let mut dwelling = bestest_dwelling();
        let existing = dwelling
            .equipment()
            .first()
            .expect("bestest assembles equipment")
            .descriptor()
            .name
            .clone();

        let add = dwelling.add_equipment(Box::new(TestEquipment::new(
            &existing,
            ControlCapabilities::empty(),
        )));
        let replace = dwelling.replace_equipment(
            "No Such Equipment",
            Box::new(TestEquipment::new("X", ControlCapabilities::empty())),
        );

        assert!(
            matches!(
                add,
                Err(HaresError::RejectedEquipment { ref reason, ref warnings })
                    if matches!(**reason, HaresError::Equipment(_)) && warnings.is_empty()
            ),
            "got: {add:?}"
        );
        assert!(
            matches!(
                replace,
                Err(HaresError::RejectedEquipment { ref reason, ref warnings })
                    if matches!(**reason, HaresError::Dwelling(_)) && warnings.is_empty()
            ),
            "got: {:?}",
            replace.map(|_| ())
        );
    }

    /// `add_equipment_with_actors` is one change: a supplied actor whose
    /// name is taken rejects the equipment too, and an equipment whose name
    /// is taken is rejected for that, ahead of its actors.
    #[test]
    fn add_equipment_with_actors_rejects_both_or_neither() {
        let mut dwelling = bestest_dwelling();
        dwelling
            .add_actor(Box::new(StubActor {
                name: "Taken".to_string(),
            }))
            .expect("add an actor");
        let before = roster_fingerprint(&dwelling);

        let taken_actor = dwelling.add_equipment_with_actors(
            Box::new(TestEquipment::new("Fresh", ControlCapabilities::empty())),
            vec![Box::new(StubActor {
                name: "Taken".to_string(),
            })],
        );
        assert!(
            matches!(
                &taken_actor,
                Err(HaresError::RejectedEquipment { reason, .. })
                    if matches!(**reason, HaresError::Control(_))
            ),
            "got: {taken_actor:?}"
        );
        assert_eq!(roster_fingerprint(&dwelling), before);

        let existing = dwelling.equipment()[0].descriptor().name.clone();
        let both_taken = dwelling.add_equipment_with_actors(
            Box::new(TestEquipment::new(&existing, ControlCapabilities::empty())),
            vec![Box::new(StubActor {
                name: "Taken".to_string(),
            })],
        );
        assert!(
            matches!(
                &both_taken,
                Err(HaresError::RejectedEquipment { reason, .. })
                    if matches!(**reason, HaresError::Equipment(_))
            ),
            "the duplicate equipment name is reported first: {both_taken:?}"
        );
        assert_eq!(roster_fingerprint(&dwelling), before);
    }

    /// A supplied actor holding the built-in actor's name takes its place:
    /// no built-in driver is built and no driver stream is consumed.
    #[test]
    fn a_supplied_driver_replaces_the_built_in_one() {
        let mut dwelling = bestest_dwelling();
        let cursor = dwelling.next_ev_driver_stream;
        let ev = driven_ev("EV1", &dwelling.latest_env);

        dwelling
            .add_equipment_with_actors(
                ev,
                vec![Box::new(StubActor {
                    name: "EvDriver:EV1".to_string(),
                })],
            )
            .expect("add the EV with its own driver");

        assert_eq!(dwelling.next_ev_driver_stream, cursor);
        assert!(
            !dwelling
                .auto_registered_actor_names
                .contains("EvDriver:EV1")
        );
        assert_eq!(
            actor_names(&dwelling)
                .iter()
                .filter(|n| n.as_str() == "EvDriver:EV1")
                .count(),
            1
        );
    }

    /// Equipment whose `core_output` panics: a roster change that reads it
    /// must panic before it changes anything.
    struct PanickingCoreOutput {
        inner: TestEquipment,
    }

    impl Equipment for PanickingCoreOutput {
        fn descriptor(&self) -> &EquipmentDescriptor {
            self.inner.descriptor()
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }
        fn rename(&mut self, name: String) {
            self.inner.rename(name);
        }
        fn set_equipment_id(&mut self, id: EquipmentId) -> std::result::Result<(), HaresError> {
            self.inner.set_equipment_id(id)
        }
        fn ports(&self) -> &[PortDeclaration] {
            self.inner.ports()
        }
        fn init(
            &mut self,
            config: &EquipmentConfig,
            env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), HaresError> {
            self.inner.init(config, env)
        }
        fn update_control(&mut self, env: &hares_types::EnvironmentState) -> OperatingMode {
            self.inner.update_control(env)
        }
        fn step(
            &mut self,
            env: &hares_types::EnvironmentState,
            dt: Duration,
            ports: &mut PortSlots,
        ) -> std::result::Result<(), HaresError> {
            self.inner.step(env, dt, ports)
        }
        fn telemetry(&self) -> &Telemetry {
            self.inner.telemetry()
        }
        fn core_output(&self) -> &CoreOutput {
            panic!("core_output panics");
        }
        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            self.inner.save_state()
        }
        fn load_state(&mut self, state: &[u8]) -> std::result::Result<(), HaresError> {
            self.inner.load_state(state)
        }
        fn apply_signal(&mut self, signal: &ControlSignal) -> std::result::Result<(), HaresError> {
            self.inner.apply_signal(signal)
        }
    }

    /// A panic raised by equipment code during a roster change leaves the
    /// dwelling as it was: every call into equipment and actor code happens
    /// before the change is committed.
    #[test]
    fn a_panicking_candidate_leaves_the_dwelling_unchanged() {
        let mut dwelling = bestest_dwelling();
        let before = roster_fingerprint(&dwelling);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dwelling.add_equipment(Box::new(PanickingCoreOutput {
                inner: TestEquipment::new("Panicky", ControlCapabilities::empty()),
            }))
        }));

        assert!(panicked.is_err());
        assert_eq!(roster_fingerprint(&dwelling), before);
    }

    /// With no report the step result still reports every zone's
    /// temperature after a roster change, read from the environment.
    #[test]
    fn zone_temperatures_are_reported_without_output_after_a_roster_change() {
        let mut dwelling = bestest_dwelling();
        assert!(dwelling.reports().is_empty());
        dwelling
            .add_equipment(Box::new(TestEquipment::new(
                "Added",
                ControlCapabilities::empty(),
            )))
            .expect("add");

        let result = dwelling.step().expect("step");

        let mut expected: Vec<(ZoneId, f64)> = dwelling
            .latest_env()
            .zones
            .iter()
            .map(|z| (z.id, z.temperature_c))
            .collect();
        expected.sort_by_key(|&(id, _)| id);
        assert!(!expected.is_empty());
        assert_eq!(result.zone_temperatures_c, expected);
    }

    /// The failing-equipment rollback path feeds the run-total health
    /// counter in every build profile (plain release included): two failed
    /// equipment steps in one timestep must land as exactly two rollbacks.
    #[test]
    fn health_counters_nonzero_in_default_build() {
        let mut dwelling = bestest_dwelling();
        let failing_a = FailingPortEquipment::new("FailingEq1", ExecutionStage::Independent);
        let failing_b = FailingPortEquipment::new("FailingEq2", ExecutionStage::Independent);
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(failing_a), Box::new(failing_b)],
        );

        dwelling
            .run_timestep(false)
            .expect("dwelling step tolerates equipment failure");

        assert_eq!(dwelling.health().port_rollbacks, 2);
    }

    /// A rejected control signal (out-of-bounds SOCTarget) is counted on
    /// the dwelling that received it (and only on that dwelling) when
    /// two dwellings are stepped alternately on one thread.
    #[test]
    fn rejected_signal_counted_per_run() {
        let mut dwelling_a = bestest_dwelling();
        let mut dwelling_b = bestest_dwelling();
        let mut eq_a = TestEquipment::new(
            "LoadA",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );
        eq_a.init(&EquipmentConfig::default(), &dwelling_a.latest_env)
            .expect("init LoadA");
        replace_equipment_for_test(&mut dwelling_a, vec![Box::new(eq_a)]);
        let mut eq_b = TestEquipment::new(
            "LoadB",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );
        eq_b.init(&EquipmentConfig::default(), &dwelling_b.latest_env)
            .expect("init LoadB");
        replace_equipment_for_test(&mut dwelling_b, vec![Box::new(eq_b)]);

        // Out of bounds: target_soc must be within [0, 1].
        dwelling_a.apply_control(
            "LoadA",
            ControlSignal::SOCTarget {
                target_soc: 1.5,
                min_soc: None,
                max_soc: None,
            },
        );

        for _ in 0..2 {
            dwelling_a.run_timestep(false).expect("dwelling A step");
            dwelling_b.run_timestep(false).expect("dwelling B step");
        }

        assert_eq!(
            dwelling_a.health().rejected_control_signals,
            1,
            "the out-of-bounds signal is counted once on the receiving dwelling"
        );
        assert_eq!(
            dwelling_b.health().rejected_control_signals,
            0,
            "the other dwelling must not inherit the rejection"
        );
        assert!(
            dwelling_a
                .warnings
                .iter()
                .any(|w| w.message.contains("control apply failed for 'LoadA'")),
            "every rejection stays a warning; warnings: {:?}",
            dwelling_a.warnings
        );
    }

    /// Equipment that fires a bounded burst of biquadratic curve-index clamps
    /// on its first step and reports them through the health drain. A shared
    /// cap+EIR pair broadcasts across every stage without clamping, so no
    /// valid HVAC configuration reaches the hot-path clamp through the cooling
    /// unit; the dwelling-level counter's aggregation and policy escalation
    /// are the subject here, and this drives the counter directly.
    struct CurveIndexClampEquipment {
        descriptor: EquipmentDescriptor,
        hvac: hares_equipment::HvacEquipment,
        clamps_remaining: u8,
        telemetry: Telemetry,
        core_output: CoreOutput,
    }

    impl CurveIndexClampEquipment {
        fn new(name: &str) -> Self {
            let mut hvac = hares_equipment::HvacEquipment::new(
                hares_equipment::HvacEquipmentType::Other,
                ZoneId(1),
            );
            hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]];
            Self {
                descriptor: EquipmentDescriptor {
                    id: EquipmentId(0),
                    name: name.to_string(),
                    end_use: EndUse::OTHER,
                    equipment_type: Cow::Borrowed("CurveIndexClampEquipment"),
                    zone: Some(ZoneId(1)),
                    fuel: FuelType::Electric,
                    stage: ExecutionStage::Independent,
                    control_capabilities: ControlCapabilities::empty(),
                    core_capabilities: CoreCapabilities::empty(),
                    telemetry_fields: vec![],
                    zone_type: None,
                },
                hvac,
                // Two firings on the first step (the capacity and EIR lookups
                // the shared-pair broadcast used to clamp), none after: the
                // per-step drain witness needs a bounded burst, not a
                // per-step emitter.
                clamps_remaining: 2,
                telemetry: Telemetry::default(),
                core_output: CoreOutput::default(),
            }
        }
    }

    impl Equipment for CurveIndexClampEquipment {
        fn descriptor(&self) -> &EquipmentDescriptor {
            &self.descriptor
        }

        fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
            Vec::new()
        }

        fn rename(&mut self, name: String) {
            self.descriptor.name = name;
        }

        fn set_equipment_id(
            &mut self,
            id: EquipmentId,
        ) -> std::result::Result<(), hares_types::HaresError> {
            hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
        }

        fn ports(&self) -> &[PortDeclaration] {
            &[]
        }

        fn init(
            &mut self,
            _config: &EquipmentConfig,
            _env: &hares_types::EnvironmentState,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn update_control(&mut self, _env: &hares_types::EnvironmentState) -> OperatingMode {
            OperatingMode::Off
        }

        fn step(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _dt: Duration,
            _ports: &mut PortSlots,
        ) -> std::result::Result<(), hares_types::HaresError> {
            // One curve configured, one index past it evaluated: the hot-path
            // lookup clamps to the last same-type curve and counts the firing.
            while self.clamps_remaining > 0 {
                let _ = self.hvac.evaluate_biquadratic(4, 20.0, 30.0);
                self.clamps_remaining -= 1;
            }
            Ok(())
        }

        fn telemetry(&self) -> &Telemetry {
            &self.telemetry
        }

        fn core_output(&self) -> &CoreOutput {
            &self.core_output
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, hares_types::HaresError> {
            Ok(vec![])
        }

        fn load_state(
            &mut self,
            _state: &[u8],
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn apply_signal(
            &mut self,
            _signal: &ControlSignal,
        ) -> std::result::Result<(), hares_types::HaresError> {
            Ok(())
        }

        fn take_health_counts(&mut self) -> EquipmentHealthCounts {
            EquipmentHealthCounts {
                curve_index_clamps: self.hvac.take_biquadratic_clamp_count(),
                ..Default::default()
            }
        }
    }

    /// A curve-index clamp reported by an equipment lands in the dwelling's
    /// run total; the clamp census drains the same events into its own
    /// diagnostics-scoped totals. A valid HVAC configuration never clamps, so
    /// the counter is driven through the clamp-reporting double.
    #[test]
    fn curve_index_clamp_counted() {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(CurveIndexClampEquipment::new("AC1"))],
        );

        let _ = dwelling.run_timestep(false);

        assert!(
            dwelling.health().curve_index_clamps >= 1,
            "the out-of-bounds curve evaluation must land in the dwelling's run total; got {:?}",
            dwelling.health()
        );

        // The clamp census drains the same events per step into its own
        // diagnostics-scoped totals: the site's count equals the health
        // counter's (both drain the same clamp events), and the census
        // surfaces through the dwelling's accessor alone, never the
        // health totals the output frames serialize.
        #[cfg(feature = "observe")]
        assert_eq!(
            dwelling
                .clamp_census()
                .count(hares_types::clamp_census::ClampSite::CurveIndex),
            dwelling.health().curve_index_clamps,
            "the census site counts the same clamp events the health total drains"
        );
    }

    /// Three dwelling steps with two curve-index clamps on the first step and
    /// none afterward produce per-step census growth `[2, 0, 0]` and run total
    /// two. Each drain must take the thread tally itself, not only the temporary
    /// copy handed out by `Cell::get()`, or later steps would re-merge history.
    #[cfg(feature = "observe")]
    #[test]
    fn the_census_drains_each_steps_own_clamps() {
        let mut dwelling = bestest_dwelling();
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(CurveIndexClampEquipment::new("AC1"))],
        );

        // The double fires twice on its first step and nothing after; the
        // census drain is the subject.
        let mut per_step: Vec<u64> = Vec::new();
        let mut prev = 0;
        for _ in 0..3 {
            let _ = dwelling.run_timestep(false);
            let total = dwelling
                .clamp_census()
                .count(hares_types::clamp_census::ClampSite::CurveIndex);
            per_step.push(total - prev);
            prev = total;
        }
        assert_eq!(
            per_step,
            vec![2, 0, 0],
            "each step's drain carries its own firings only; a later drain \
             re-merged the tally's history"
        );
        assert_eq!(
            prev, 2,
            "the run total is the two firings' count, not the re-merged history"
        );
    }

    /// Warm-up capped at two days on a non-converging run records
    /// `Ran { converged: false, days_run: 2 }` on the run health and pushes
    /// exactly one warm-up warning naming the exceeding zones.
    #[test]
    fn warmup_nonconvergence_recorded_and_warned() {
        let mut dwelling = bestest_dwelling();

        // A 0.0 °C temperature tolerance demands two bitwise-identical
        // warm-up days' daily extremes: the stochastic dwelling never
        // repeats a day bit for bit, so the run is non-converging by
        // construction.
        let days = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                temperature_tolerance_c: 0.0,
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect("warm-up runs to its day cap");

        assert_eq!(days, 2);
        match &dwelling.health().warmup {
            WarmupOutcome::Ran {
                days_run,
                converged,
                residuals,
            } => {
                assert_eq!(*days_run, 2);
                assert!(!converged);
                assert!(
                    residuals.is_some(),
                    "two warm-up days ran, so a predecessor existed and residuals were computed"
                );
            }
            other => panic!("expected WarmupOutcome::Ran, got {other:?}"),
        }
        let warmup_warnings = dwelling
            .warnings
            .iter()
            .filter(|w| w.message.contains("warm-up failed to converge"))
            .count();
        assert_eq!(
            warmup_warnings, 1,
            "exactly one warm-up non-convergence warning; warnings: {:?}",
            dwelling.warnings
        );
    }

    /// The recorded warm-up outcome mirrors what `run_warmup_converged`
    /// returned (days_run unchanged by the health recording), and the final
    /// day's residuals are present with finite entries whenever a
    /// predecessor day existed.
    #[test]
    fn warmup_residuals_recorded_without_changing_days_run() {
        let mut dwelling = bestest_dwelling();

        let days = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                temperature_tolerance_c: 0.5,
                max_days: 3,
                ..hares_input::WarmupConfig::default()
            })
            .expect("warm-up runs");

        match &dwelling.health().warmup {
            WarmupOutcome::Ran {
                days_run,
                converged,
                residuals,
            } => {
                assert_eq!(
                    *days_run, days,
                    "recorded days_run must equal the returned count"
                );
                assert_eq!(*converged, days < 3);
                if days >= 2 {
                    let r = residuals.as_ref().expect("a predecessor day existed");
                    assert!(r.max_temperature_c.is_finite());
                    assert!(r.min_temperature_c.is_finite());
                    assert!(r.heating_load.is_finite());
                    assert!(r.cooling_load.is_finite());
                } else {
                    assert!(residuals.is_none(), "one warm-up day has no predecessor");
                }
            }
            other => panic!("expected WarmupOutcome::Ran, got {other:?}"),
        }
    }

    /// The shipped resolutions divide the day into whole steps: 60 s gives
    /// 1440 steps per day, 900 s gives 96, 3600 s gives 24, and a
    /// day-long step gives 1.
    #[test]
    fn steps_per_day_at_the_shipped_resolutions() {
        assert_eq!(
            steps_per_day_exact(60_000).expect("60 s divides the day"),
            1440
        );
        assert_eq!(
            steps_per_day_exact(900_000).expect("900 s divides the day"),
            96
        );
        assert_eq!(
            steps_per_day_exact(3_600_000).expect("3600 s divides the day"),
            24
        );
        assert_eq!(
            steps_per_day_exact(86_400_000).expect("86400 s divides the day"),
            1
        );
    }

    /// A resolution that is zero, negative, a fraction of a second, or not
    /// a whole number of seconds holds no whole step count for the day:
    /// the construction error names the resolution in milliseconds. A
    /// whole-second resolution longer than the day is named in seconds.
    #[test]
    fn steps_per_day_rejects_a_resolution_that_cannot_divide_the_day() {
        for res_ms in [0, -1_000, 500, 1_500, 86_400_001] {
            let err = steps_per_day_exact(res_ms)
                .expect_err("the resolution cannot divide the day into whole steps");
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("{res_ms} ms")),
                "the error must name the resolution {res_ms} ms: {msg}"
            );
        }
        let err = steps_per_day_exact(90_000_000).expect_err("90000 s holds no whole day of steps");
        assert!(
            err.to_string().contains("90000 s"),
            "the error must name the resolution in seconds: {err}"
        );
    }

    /// A sub-second resolution reaching the warm-up entry fails the run
    /// naming the resolution instead of silently running zero warm-up
    /// days: a day holds a whole number of such steps only at
    /// whole-second resolutions that divide it exactly, and the
    /// day-over-day comparison the convergence check makes needs whole
    /// days of steps.
    #[test]
    fn warmup_rejects_a_sub_second_resolution_naming_it() {
        let mut dwelling = bestest_dwelling();
        dwelling.clock.time_res = chrono::Duration::milliseconds(500);

        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect_err("a 500 ms resolution cannot divide the day");
        assert!(
            err.to_string().contains("500 ms"),
            "the error must name the resolution: {err}"
        );
    }

    /// The forcing horizon's warm-up floor: a duration shorter than a day
    /// still reads a day's steps, a longer duration reads its own, and a
    /// resolution that cannot divide the day into whole steps is the
    /// construction error the day count raises.
    #[test]
    fn forcing_horizon_floors_at_a_day_of_steps_and_validates_the_resolution() {
        let day = chrono::Duration::seconds(86_400);
        let res = StdDuration::from_secs(900);
        assert_eq!(
            forcing_horizon_steps(day, res, true).expect("900 s divides the day"),
            96
        );
        assert_eq!(
            forcing_horizon_steps(day, res, false).expect("900 s divides the day"),
            96
        );
        assert_eq!(
            forcing_horizon_steps(chrono::Duration::seconds(43_200), res, true)
                .expect("900 s divides the day"),
            96,
            "half a day floors at the full day of steps under warm-up"
        );
        assert_eq!(
            forcing_horizon_steps(chrono::Duration::seconds(43_200), res, false)
                .expect("900 s divides the day"),
            48
        );
        assert_eq!(
            forcing_horizon_steps(chrono::Duration::seconds(7 * 86_400), res, true)
                .expect("900 s divides the day"),
            672
        );

        for res_ms in [500u64, 1_500] {
            let err = forcing_horizon_steps(day, StdDuration::from_millis(res_ms), true)
                .expect_err("the resolution cannot divide the day into whole steps");
            assert!(
                err.to_string().contains(&format!("{res_ms} ms")),
                "the error must name the resolution {res_ms} ms: {err}"
            );
        }
    }

    /// A parity-fixture warm-up candidate: the fixture's inputs on its own
    /// first day, the warm-up setting given (the build's own warm-up
    /// disabled when the test runs the loop itself, so the loop under test
    /// is the one the test calls, from the cold construction state).
    fn parity_candidate(
        fixture: &str,
        start: &str,
        step_s: i64,
        warmup: hares_input::Warmup,
    ) -> DwellingConfig {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/parity")
            .join(fixture);
        DwellingConfig {
            hpxml: InputSource::Path(fixture.join("building.xml")),
            schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
            weather: WeatherInput::Path(fixture.join("weather.epw")),
            defaults: DefaultsSource::directory(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults"),
            ),
            settings: DwellingSettings::new(
                SimulationConfig {
                    metrics_min_hvac_runtime_fraction:
                        hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                    metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                    daylight_saving: hares_input::DaylightSavingMode::default(),
                    grid: Default::default(),
                    max_memory_rows: None,
                    scenario_seed: None,
                    schedule_diversity: Default::default(),
                    start_time: DateTime::parse_from_rfc3339(start).expect("start time"),
                    duration: chrono::Duration::days(2),
                    time_res: chrono::Duration::seconds(step_s),
                    reports: Vec::new(),
                    diagnostics: false,
                    metrics: false,
                    output_chunk_size: 1024,
                    setpoint_deadband_c: None,
                    master_seed: 0,
                    civil_timezone: None,
                    site_location: hares_input::SiteLocationOverride::default(),
                    max_consecutive_step_failures:
                        hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                    health_policy: hares_input::HealthPolicy::default(),
                    first_hour_interpolation: Default::default(),
                    weather_year: hares_input::WeatherYear::default(),
                    warmup,
                    strict_envelope_lut: false,
                },
                None,
                1,
                None,
            ),
        }
    }
    fn bestest_fixture_path(fixture_name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/bestest")
            .join(fixture_name)
    }

    /// The tolerance test's candidate is the heavyweight free-float pair's
    /// 900FF: a day's temperature residual lies in (0.4, 0.5] (the day-8
    /// daily-min residual 0.426), so the looser tolerance stops one day
    /// earlier. The measured day counts are pinned exactly.
    #[test]
    fn warmup_tolerance_changes_days_run() {
        let bestest_days = |temperature_tolerance_c: f64| {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
            let original = std::fs::read_to_string(bestest_fixture_path("900ff.toml"))
                .expect("the fixture reads");
            let fixed = original
                .replace(
                    "../../../data/examples/USA_CO_Denver.epw",
                    &root
                        .join("data/examples/USA_CO_Denver.epw")
                        .display()
                        .to_string(),
                )
                .replace(
                    "master_seed = 0",
                    &format!(
                        "master_seed = 0\nwarmup = {{ temperature_tolerance_c = {temperature_tolerance_c} }}"
                    ),
                );
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("900ff.toml");
            std::fs::write(&path, fixed).expect("write the TOML");
            let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
                .expect("the candidate builds");
            match &dwelling.health().warmup {
                WarmupOutcome::Ran { days_run, .. } => *days_run,
                other => panic!("expected Ran, got {other:?}"),
            }
        };
        let days_at_05 = bestest_days(0.5);
        let days_at_04 = bestest_days(0.4);
        assert_eq!(
            days_at_05, 8,
            "the temperature tolerance 0.5 accepts the day-8 residuals (dmax 0.359, dmin 0.426)"
        );
        assert_eq!(
            days_at_04, 9,
            "the default 0.4 rejects the day-8 daily-min residual 0.426 and runs one more day"
        );
        assert!(
            days_at_05 < days_at_04,
            "the looser tolerance stops earlier"
        );
    }

    /// The load test's candidate is the heavyweight conditioned 900. The
    /// temperature tolerance is loosened to 0.5 so the day-3 temperature
    /// residuals (0.408/0.000) pass and the load rule alone is measured: the
    /// day-3 peak heating still changes 13.9 percent, so the default loads
    /// tolerance runs one more day than the loose 0.5. At the default 0.4 the
    /// day-3 temperature residual alone already demands that extra day.
    #[test]
    fn warmup_load_criterion_extends_warmup() {
        let bestest_days = |loads_tolerance: f64| {
            let original = std::fs::read_to_string(bestest_fixture_path("900.toml"))
                .expect("the fixture reads");
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
            let fixed = original
                .replace(
                    "../../../data/examples/USA_CO_Denver.epw",
                    &root
                        .join("data/examples/USA_CO_Denver.epw")
                        .display()
                        .to_string(),
                )
                .replace(
                    "master_seed = 0",
                    &format!(
                        "master_seed = 0\nwarmup = {{ temperature_tolerance_c = 0.5, loads_tolerance = {loads_tolerance} }}"
                    ),
                );
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("900.toml");
            std::fs::write(&path, fixed).expect("write the TOML");
            let dwelling = Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
                .expect("the candidate builds");
            match &dwelling.health().warmup {
                WarmupOutcome::Ran { days_run, .. } => *days_run,
                other => panic!("expected Ran, got {other:?}"),
            }
        };
        let days_default_loads = bestest_days(0.04);
        let days_loose_loads = bestest_days(0.5);
        assert_eq!(
            days_default_loads, 4,
            "the default loads tolerance rejects the day-3 peak-heating change 0.139"
        );
        assert_eq!(
            days_loose_loads, 3,
            "the loose 0.5 accepts the day-3 loads and stops at the temperatures"
        );
        assert!(
            days_default_loads > days_loose_loads,
            "the load criterion demands more iterations than the temperature rule alone"
        );
    }

    /// The minimum-day-count test's candidate is the leap fixture: it
    /// converged on day 4 under the defrost consolidation's defaults (the
    /// corrected duty's zero-capacity events lengthened the ASHP's warm-up
    /// transient) and converges on day 2 since the coarse-dt guard (the
    /// defrost entry in docs/PHYSICS_DECISIONS.md: at 900 s steps the
    /// continuous model owns the multipliers, so the quantized duty's
    /// zero-capacity frost hours no longer stall the transient); min_days
    /// = 5 still runs exactly five days.
    #[test]
    fn warmup_min_days_is_honoured() {
        let default_days = {
            let config = parity_candidate(
                "cz4a_ashp_hpwh",
                "2024-02-27T00:00:00-07:00",
                900,
                hares_input::Warmup::default(),
            );
            let dwelling = Dwelling::from_config(config).expect("the candidate builds");
            match &dwelling.health().warmup {
                WarmupOutcome::Ran {
                    days_run,
                    converged,
                    ..
                } => {
                    assert!(converged);
                    assert_eq!(*days_run, 3, "the leap candidate converges on day 3");
                    *days_run
                }
                other => panic!("expected Ran, got {other:?}"),
            }
        };
        assert_eq!(default_days, 3);

        let config = parity_candidate(
            "cz4a_ashp_hpwh",
            "2024-02-27T00:00:00-07:00",
            900,
            hares_input::Warmup::Converge(hares_input::WarmupConfig {
                min_days: 5,
                ..hares_input::WarmupConfig::default()
            }),
        );
        let dwelling = Dwelling::from_config(config).expect("the candidate builds");
        match &dwelling.health().warmup {
            WarmupOutcome::Ran {
                days_run,
                converged,
                ..
            } => {
                assert_eq!(*days_run, 5, "min_days = 5 runs exactly five days");
                assert!(converged, "day 5's checks pass");
            }
            other => panic!("expected Ran, got {other:?}"),
        }
    }

    /// The non-convergence test's candidate is the cz2a fixture (its
    /// default days_run is 3): max_days = 2 stops without convergence and
    /// records the outcome and a warning naming the zones whose checks
    /// failed.
    #[test]
    fn warmup_nonconvergence_is_recorded() {
        let config = parity_candidate(
            "cz2a_gas_furnace_ac_res_wh",
            "2023-01-01T00:00:00-07:00",
            3600,
            hares_input::Warmup::Converge(hares_input::WarmupConfig {
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            }),
        );
        let dwelling = Dwelling::from_config(config).expect("the candidate builds");
        match &dwelling.health().warmup {
            WarmupOutcome::Ran {
                days_run,
                converged,
                residuals,
            } => {
                assert_eq!(*days_run, 2);
                assert!(!converged);
                assert!(
                    residuals.is_some(),
                    "two warm-up days ran, so a predecessor existed and residuals were computed"
                );
            }
            other => panic!("expected WarmupOutcome::Ran, got {other:?}"),
        }
        let warmup_warnings = dwelling
            .warnings
            .iter()
            .filter(|w| w.message.contains("warm-up failed to converge"))
            .count();
        assert_eq!(
            warmup_warnings, 1,
            "exactly one warm-up non-convergence warning; warnings: {:?}",
            dwelling.warnings
        );
        assert!(
            dwelling
                .warnings
                .iter()
                .any(|w| w.message.contains("ZoneId(2)")),
            "the warning names the zone whose daily-min residual failed: {:?}",
            dwelling.warnings
        );
    }

    /// The post-build warm-up entry refuses loudly when the dwelling's own
    /// clock cannot hold one replay day: running it anyway would fail a
    /// replay step once `current_step >= total_steps` with
    /// `Simulation("simulation already reached configured end")`, after the
    /// replay had already mutated warm-up state, so the production run would
    /// no longer be exportable for exact replay. The build's own warm-up is
    /// unaffected: its assembly clock is widened to the replay's mapped end,
    /// so a 1-hour February build still replays a full day.
    #[test]
    fn run_warmup_converged_refusal_leaves_the_production_run_replayable() {
        let mut config = parity_candidate(
            "cz4a_ashp_hpwh",
            "2024-02-27T00:00:00-07:00",
            900,
            hares_input::Warmup::default(),
        );
        config.settings.sim_config.duration = chrono::Duration::hours(1);
        let mut dwelling = Dwelling::from_config(config)
            .expect("the build's own warm-up runs on the widened assembly clock");
        assert!(
            matches!(dwelling.health().warmup, WarmupOutcome::Ran { .. }),
            "the build's default warm-up must have run, got {:?}",
            dwelling.health().warmup
        );

        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect_err("a 1-hour clock cannot hold warm-up's one-day replay");
        assert!(
            err.to_string().contains("full day's 96"),
            "the refusal must name the replay's step need against the clock's \
             horizon: {err}"
        );

        // The refusal happens before warm-up changes any state, so the
        // untouched production run remains exportable for exact replay.
        let result = dwelling
            .simulate()
            .expect("the refused warm-up leaves the production run runnable");
        let export = tempfile::tempdir().expect("temp dir");
        result
            .export_replay(export.path())
            .expect("a refused warm-up must not record a state-restoration replay blocker");
    }

    /// A successful caller-driven warm-up replays the first day, then rewinds
    /// the production clock so the dwelling still runs its full configured
    /// horizon rather than mistaking the replay's steps for production steps.
    #[test]
    fn caller_driven_warmup_rewinds_clock_for_the_production_run() {
        let mut config = parity_candidate(
            "cz4a_ashp_hpwh",
            "2023-07-01T00:00:00-07:00",
            3600,
            hares_input::Warmup::Disabled,
        );
        config.settings.sim_config.duration = chrono::Duration::hours(24);
        let mut dwelling = Dwelling::from_config(config).expect("the dwelling builds");
        dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect("the caller-driven warm-up runs");

        for step in 0..24 {
            dwelling.step().unwrap_or_else(|err| {
                panic!("production step {step} of the configured 24 must run: {err}")
            });
        }
    }

    /// A non-finite residual is never a comparison result: a recorded
    /// day-1 daily maximum overwritten with NaN (the zone's own state
    /// stays finite, so the per-step NaN check is not what fires) fails
    /// the day-2 comparison with `NanDetected` naming the zone and day 2.
    #[test]
    fn warmup_nan_residual_fails_the_run() {
        let config = parity_candidate(
            "cz2a_gas_furnace_ac_res_wh",
            "2023-01-01T00:00:00-07:00",
            3600,
            hares_input::Warmup::Disabled,
        );
        let mut dwelling = Dwelling::from_config(config).expect("the candidate builds");
        warmup_test_hooks::arm_nan_daily_max(1, 1);
        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig::default())
            .expect_err("the day-2 comparison meets the NaN residual");
        assert!(
            matches!(
                &err,
                HaresError::NanDetected {
                    step_index: 2,
                    zone_id: Some(zone),
                    value_name
                } if zone.0 == 1 && value_name.contains("day 2")
            ),
            "the failure names the zone and day 2: {err:?}"
        );
        // The outcome is recorded before the failure propagates.
        match &dwelling.health().warmup {
            WarmupOutcome::Ran {
                days_run,
                converged,
                ..
            } => {
                assert_eq!(*days_run, 2);
                assert!(!converged);
            }
            other => panic!("expected WarmupOutcome::Ran, got {other:?}"),
        }
    }

    /// Actor whose decision counter advances on every step (warm-up included)
    /// and publishes that counter through telemetry so tests can observe
    /// whether warm-up restoration returned the actor to its pre-warm-up state.
    struct WarmupCountingActor {
        name: String,
        decisions: u32,
        telemetry: Telemetry,
        interests: Vec<ActorInterest>,
    }

    impl WarmupCountingActor {
        const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::step_count(
            "decisions",
            "Number of decide() invocations since construction or restore",
        )];

        fn new(name: &str) -> Self {
            let mut telemetry = Telemetry::from_fields(Self::OUTPUT_VARIABLES);
            telemetry.set("decisions", 0.0);
            Self {
                name: name.to_string(),
                decisions: 0,
                telemetry,
                interests: Vec::new(),
            }
        }

        fn with_interest(mut self, interest: ActorInterest) -> Self {
            self.interests.push(interest);
            self
        }
    }

    impl crate::Actor for WarmupCountingActor {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_variables(&self) -> &[TelemetryField] {
            Self::OUTPUT_VARIABLES
        }

        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }

        fn interests(&self) -> &[ActorInterest] {
            &self.interests
        }

        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
            self.decisions += 1;
            self.telemetry.set("decisions", f64::from(self.decisions));
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            postcard::to_allocvec(&self.decisions)
                .map_err(|e| HaresError::Io(format!("WarmupCountingActor save_state: {e}")))
        }

        fn load_state(&mut self, data: &[u8]) -> std::result::Result<(), HaresError> {
            self.decisions = postcard::from_bytes(data)
                .map_err(|e| HaresError::Io(format!("WarmupCountingActor load_state: {e}")))?;
            self.telemetry.set("decisions", f64::from(self.decisions));
            Ok(())
        }
    }

    /// Actor whose `save_state` succeeds while `load_state` fails, exercising
    /// partial-restoration handling in `WarmupRunner::restore_production_state`.
    struct FailingRestoreActor {
        name: String,
    }

    impl FailingRestoreActor {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
            }
        }
    }

    impl crate::Actor for FailingRestoreActor {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(
            &mut self,
            _env: &hares_types::EnvironmentState,
            _out: &mut Vec<hares_control::DispatchRequest>,
        ) {
        }

        fn save_state(&self) -> std::result::Result<Vec<u8>, HaresError> {
            Ok(vec![1])
        }

        fn load_state(&mut self, _data: &[u8]) -> std::result::Result<(), HaresError> {
            Err(HaresError::Io(
                "simulated actor restore failure".to_string(),
            ))
        }
    }

    /// Minimal 24-hour hourly stochastic dwelling with warm-up disabled and
    /// zero thermal feedback from the event load, so production power and
    /// actor telemetry depend solely on restored stochastic and actor state.
    fn warmup_restore_test_dwelling() -> Dwelling {
        let (_dir, toml_path) = temp_toml("warmup_error_restore");
        let content = r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 3600
duration = 86400
output_chunk_size = 1000
master_seed = 42
warmup = "disabled"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
clear_sky_solar = false

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0

[event_load]
active_power_w = 1500.0
active_duration_s = 3600.0
event_probability = 0.5
sensible_gain_fraction = 0.0
latent_gain_fraction = 0.0
"#;
        fs::write(&toml_path, content).expect("write warmup restore TOML");
        Dwelling::from_toml_config(&toml_path).expect("build warmup restore dwelling")
    }

    /// Collect the full 24-hour production trace: each step's timestamp,
    /// event-load electric power bits, and the counting actor's decision count.
    fn collect_warmup_restore_trace(
        dwelling: &mut Dwelling,
        actor_name: &str,
    ) -> Vec<(NaiveDateTime, u64, u64)> {
        let mut trace = Vec::with_capacity(24);
        for step_idx in 0..24 {
            let step = dwelling.step().unwrap_or_else(|err| {
                panic!("production step {step_idx} of the configured 24 must run: {err}")
            });
            let telemetry = dwelling.telemetry().expect("telemetry");
            let decisions = telemetry
                .actor_telemetry
                .get(actor_name)
                .and_then(|channels| channels.get("decisions"))
                .copied()
                .expect("counting actor publishes decisions telemetry");
            trace.push((
                step.timestamp,
                step.net_electric_power_w.to_bits(),
                decisions.to_bits(),
            ));
        }
        trace
    }

    /// Build the pre-warm-up baseline RNG word position and 24-hour production
    /// trace, asserting that both the stochastic event load and the counting
    /// actor produce non-vacuous activity across the horizon.
    fn expected_warmup_restore_baseline(
        with_failing_actor: bool,
        actor_name: &str,
    ) -> (u128, Vec<(NaiveDateTime, u64, u64)>) {
        let mut baseline = warmup_restore_test_dwelling();
        if with_failing_actor {
            baseline
                .add_actor(Box::new(FailingRestoreActor::new("BrokenActor")))
                .expect("register baseline failing actor");
        }
        baseline
            .add_actor(Box::new(WarmupCountingActor::new(actor_name)))
            .expect("register baseline counting actor");
        let expected_rng_pos = baseline.rng.get_word_pos();
        let expected_trace = collect_warmup_restore_trace(&mut baseline, actor_name);
        assert!(
            expected_trace
                .iter()
                .any(|(_, power_bits, _)| f64::from_bits(*power_bits) > 0.0),
            "baseline must fire at least one stochastic event so power parity is non-vacuous"
        );
        assert_eq!(
            expected_trace.last().map(|(_, _, d)| f64::from_bits(*d)),
            Some(24.0),
            "baseline actor must decide on every step of the 24-hour horizon"
        );
        (expected_rng_pos, expected_trace)
    }

    /// A non-latching failure during caller-driven warm-up must still restore
    /// production's RNG, actor, and equipment stochastic state and rewind the
    /// production clock to step 0 so the full configured horizon stays runnable.
    #[test]
    fn caller_driven_warmup_failure_restores_stochastic_state_and_rewinds_clock() {
        let (expected_rng_pos, expected_trace) = expected_warmup_restore_baseline(false, "Counter");

        let mut dwelling = warmup_restore_test_dwelling();
        dwelling
            .add_actor(Box::new(WarmupCountingActor::new("Counter")))
            .expect("register actor");
        assert_eq!(dwelling.rng.get_word_pos(), expected_rng_pos);

        warmup_test_hooks::arm_nan_daily_max(1, 1);
        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                min_days: 2,
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("the day-2 comparison must fail with NanDetected");
        assert!(
            matches!(
                &err,
                HaresError::NanDetected {
                    step_index: 2,
                    zone_id: Some(zone),
                    ..
                } if zone.0 == 1
            ),
            "expected day-2 NanDetected for zone 1, got {err:?}"
        );

        assert_eq!(
            dwelling.rng.get_word_pos(),
            expected_rng_pos,
            "dwelling RNG position must be restored after warm-up failure"
        );
        let actual_trace = collect_warmup_restore_trace(&mut dwelling, "Counter");
        assert_eq!(
            actual_trace, expected_trace,
            "full production horizon, actor state, and equipment stochastic outputs \
             must match the pre-warm-up baseline after a non-latching warm-up error"
        );
    }

    /// If one actor's `load_state` fails during post-warm-up restoration,
    /// `run_warmup_converged` must still restore subsequent actors, equipment
    /// stochastic state, and RNG, and rewind the clock to step 0 before
    /// returning the restore error.
    #[test]
    fn caller_driven_warmup_actor_restore_failure_still_restores_remaining_state_and_rewinds_clock()
    {
        let (expected_rng_pos, expected_trace) =
            expected_warmup_restore_baseline(true, "LaterCounter");

        let mut dwelling = warmup_restore_test_dwelling();
        dwelling
            .add_actor(Box::new(FailingRestoreActor::new("BrokenActor")))
            .expect("register failing actor");
        dwelling
            .add_actor(Box::new(WarmupCountingActor::new("LaterCounter")))
            .expect("register later actor");

        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                min_days: 2,
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("actor restore failure must be reported");
        assert!(
            err.to_string().contains("BrokenActor"),
            "restore error must name the failing actor: {err}"
        );
        assert_eq!(
            dwelling.rng.get_word_pos(),
            expected_rng_pos,
            "RNG must still be restored after an earlier actor load_state failure"
        );
        let actual_trace = collect_warmup_restore_trace(&mut dwelling, "LaterCounter");
        assert_eq!(
            actual_trace, expected_trace,
            "subsequent actors, equipment stochastic state, and clock rewind must still \
             complete after an earlier actor load_state failure"
        );
    }

    /// When warm-up fails with a non-latching error and an actor also fails
    /// `load_state`, `run_warmup_converged` must preserve the primary warm-up
    /// error while still restoring remaining actors, equipment stochastic
    /// state, RNG, and rewinding the clock.
    #[test]
    fn caller_driven_warmup_preserves_primary_error_when_restore_also_fails() {
        let (expected_rng_pos, expected_trace) =
            expected_warmup_restore_baseline(true, "LaterCounter");

        let mut dwelling = warmup_restore_test_dwelling();
        dwelling
            .add_actor(Box::new(FailingRestoreActor::new("BrokenActor")))
            .expect("register failing actor");
        dwelling
            .add_actor(Box::new(WarmupCountingActor::new("LaterCounter")))
            .expect("register later actor");

        warmup_test_hooks::arm_nan_daily_max(1, 1);
        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                min_days: 2,
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("the primary warm-up failure must be returned");
        assert!(
            matches!(
                &err,
                HaresError::NanDetected {
                    step_index: 2,
                    zone_id: Some(zone),
                    ..
                } if zone.0 == 1
            ),
            "primary warm-up error must be preserved over secondary restore failure, got {err:?}"
        );
        assert_eq!(
            dwelling.rng.get_word_pos(),
            expected_rng_pos,
            "RNG must still be restored on combined warm-up + actor-restore failure"
        );
        let actual_trace = collect_warmup_restore_trace(&mut dwelling, "LaterCounter");
        assert_eq!(
            actual_trace, expected_trace,
            "subsequent actors, equipment stochastic state, and clock rewind must still \
             complete on combined warm-up + actor-restore failure"
        );
        let warnings = dwelling.take_warnings();
        assert!(
            warnings.iter().any(|warning| {
                warning.source.as_ref() == "warmup"
                    && warning
                        .message
                        .contains("the post-warm-up restore failed after warm-up also failed")
                    && warning.message.contains("BrokenActor")
                    && warning.message.contains(&err.to_string())
            }),
            "the secondary restore failure must be surfaced as a warmup warning, got {warnings:?}"
        );
    }

    /// Warm-up starts a fresh production horizon, so its actor-interest
    /// history must not suppress the first production decision. This holds
    /// after both a successful replay and a non-latching replay failure.
    #[test]
    fn caller_driven_warmup_resets_actor_interest_history_for_production() {
        for fail_warmup in [false, true] {
            let mut dwelling = warmup_restore_test_dwelling();
            dwelling
                .add_actor(Box::new(
                    WarmupCountingActor::new("SparseCounter").with_interest(
                        ActorInterest::ZoneTemperatureDelta {
                            zone: ZoneId(1),
                            threshold_c: 1000.0,
                        },
                    ),
                ))
                .expect("register sparse actor");

            if fail_warmup {
                warmup_test_hooks::arm_nan_daily_max(1, 1);
            }
            let result = dwelling.run_warmup_converged(&hares_input::WarmupConfig {
                min_days: 2,
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            });
            if fail_warmup {
                assert!(
                    matches!(result, Err(HaresError::NanDetected { .. })),
                    "the failure arm must reach the non-latching residual error"
                );
            } else {
                result.expect("the success arm must complete warm-up");
            }

            dwelling.step().expect("the first production step runs");
            let telemetry = dwelling.telemetry().expect("telemetry");
            let decisions = telemetry
                .actor_telemetry
                .get("SparseCounter")
                .and_then(|channels| channels.get("decisions"))
                .copied()
                .expect("the sparse actor publishes its decision count");
            assert_eq!(
                decisions, 1.0,
                "the first production step must call the sparse actor after warm-up, \
                 fail_warmup={fail_warmup}"
            );
        }
    }

    /// The thermal-balance seam forces `InvariantViolation` through the
    /// always-on check in every build profile, plain release included.
    #[test]
    fn thermal_balance_violation_fails_in_release() {
        let mut dwelling = bestest_dwelling();
        dwelling.set_thermal_invariant_failure_for_test();

        let err = dwelling
            .run_timestep(false)
            .expect_err("the armed seam must fail the step");

        assert!(
            matches!(
                &err,
                HaresError::InvariantViolation { check_name, .. } if check_name == "thermal_balance"
            ),
            "got: {err:?}"
        );
    }

    /// The empty policy (the default) keeps every health event counted and
    /// nothing escalated: the tolerated-rollback run completes as before.
    #[test]
    fn empty_policy_never_escalates() {
        let mut dwelling = bestest_dwelling();
        assert_eq!(
            dwelling.sim_config.health_policy,
            hares_input::HealthPolicy::default(),
            "a dwelling built without a policy carries the empty one"
        );
        let failing = FlakyPortEquipment::new("FlakyEq", 500.0, &[true]);
        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing)]);

        dwelling
            .run_timestep(false)
            .expect("the equipment succeeds");
        dwelling
            .run_timestep(false)
            .expect("the rollback stays tolerated under the empty policy");
        dwelling.run_timestep(false).expect_err(
            "the second consecutive failure ends the run under the budget, not a policy",
        );

        assert_eq!(dwelling.health.port_rollbacks, 2);
        assert!(
            dwelling
                .terminal_error
                .as_ref()
                .is_some_and(|ended| ended.to_string().contains("consecutive")),
            "the terminal error is the failure budget's, not a policy violation: {:?}",
            dwelling.terminal_error
        );
    }

    /// The strict policy escalates the first counted port rollback: the
    /// step fails with the violation naming the event, the step, the
    /// equipment as source, the count and the limit.
    #[test]
    fn strict_policy_escalates_port_rollback_naming_step_and_source() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy::strict();
        let failing = FlakyPortEquipment::new("FlakyEq", 500.0, &[true]);
        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing)]);

        dwelling
            .run_timestep(false)
            .expect("the first step succeeds");
        let err = dwelling
            .run_timestep(false)
            .expect_err("the strict policy escalates the rollback");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::PortRollback,
                    step_index: Some(_),
                    origin,
                    count: 1,
                    limit: 0,
                } if origin == "FlakyEq"
            ),
            "got: {err:?}"
        );
        // The run stays ended, the way the failure budget ends one.
        let again = dwelling.run_timestep(false).expect_err("the run is ended");
        assert!(
            again.to_string().contains("ended"),
            "the terminal error persists: {again}"
        );
    }

    /// A limit allows counts up to itself and fails the first count past
    /// it: two rollbacks pass under a limit of two, a third ends the run.
    #[test]
    fn limit_allows_count_up_to_limit() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy {
            max_port_rollbacks: Some(2),
            ..hares_input::HealthPolicy::default()
        };
        // The failure budget is raised out of the way: the policy is the subject.
        dwelling.sim_config.max_consecutive_step_failures = 10;
        // Succeed, roll back, succeed, roll back, roll back again.
        let failing = FlakyPortEquipment::new("FlakyEq", 500.0, &[true, false, true, false, false]);
        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing)]);

        dwelling
            .run_timestep(false)
            .expect("the first step succeeds");
        dwelling
            .run_timestep(false)
            .expect("the first rollback is within the limit");
        dwelling
            .run_timestep(false)
            .expect("the recovery step succeeds");
        dwelling
            .run_timestep(false)
            .expect("the second rollback reaches the limit exactly");
        let err = dwelling
            .run_timestep(false)
            .expect_err("the third rollback crosses the limit");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::PortRollback,
                    step_index: Some(4),
                    count: 3,
                    limit: 2,
                    ..
                }
            ),
            "got: {err:?}"
        );
        assert_eq!(dwelling.health.port_rollbacks, 3);
    }

    /// A policy limit and the failure budget that would both fire on the
    /// same step: the policy's violation is the error the step returns
    /// and the terminal error latched, not the budget's. The policy is
    /// evaluated where the rollback counter changed, ahead of the
    /// budget's own check.
    #[test]
    fn the_policy_escalation_wins_over_the_failure_budget_on_the_same_step() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy {
            max_port_rollbacks: Some(0),
            ..hares_input::HealthPolicy::default()
        };
        // A zero budget tolerates no failure, so the first failing step
        // crosses the policy and the budget at once: only the violation
        // may come out.
        dwelling.sim_config.max_consecutive_step_failures = 0;
        let failing = FlakyPortEquipment::new("FlakyEq", 500.0, &[false]);
        replace_equipment_for_test(&mut dwelling, vec![Box::new(failing)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("the first failing step fails");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::PortRollback,
                    step_index: Some(0),
                    origin,
                    count: 1,
                    limit: 0,
                } if origin == "FlakyEq"
            ),
            "the policy violation must win over the budget: got {err:?}"
        );
        assert!(
            matches!(
                dwelling.terminal_error,
                Some(HaresError::HealthPolicyViolation { .. })
            ),
            "the terminal error latched is the violation, not the budget's: {:?}",
            dwelling.terminal_error
        );
    }

    /// The strict policy escalates a non-converging warm-up: the run fails
    /// with the violation whose step index is None (warm-up is not a step
    /// of the run).
    #[test]
    fn strict_policy_escalates_warmup_nonconvergence() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy::strict();

        // A one-iteration budget cannot converge: the criterion compares
        // two consecutive warm-up days' end states, so warm-up exits
        // without meeting it and the strict policy escalates.
        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                temperature_tolerance_c: 1e-9,
                max_days: 1,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("the strict policy escalates the non-convergence");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::WarmupNotConverged,
                    step_index: None,
                    ..
                }
            ),
            "got: {err:?}"
        );
        // The outcome is still recorded on the run health: counted, then escalated.
        match &dwelling.health().warmup {
            WarmupOutcome::Ran { converged, .. } => assert!(!converged),
            other => panic!("expected WarmupOutcome::Ran, got {other:?}"),
        }
        // The run stays ended.
        let again = dwelling.run_timestep(false).expect_err("the run is ended");
        assert!(
            again.to_string().contains("ended"),
            "the terminal error persists: {again}"
        );
    }

    /// The strict policy with the warm-up disabled: warm-up never runs, so
    /// its convergence requirement has nothing to reject and the run passes
    /// with the outcome recorded as Disabled. The policy rides the TOML so
    /// it is live at construction, where the warm-up decision happens.
    #[test]
    fn strict_policy_with_no_warmup_configured_runs_disabled_and_passes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("no-warmup-strict.toml");
        // The same shape the reproducibility fixture uses, with the
        // warm-up spelled disabled.
        let toml_content = r#"building_id = 2003

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 3600
duration = 86400
output_chunk_size = 1000
master_seed = 42
warmup = "disabled"

[simulation.health_policy]
max_port_rollbacks = 0
max_rejected_control_signals = 0
max_clamped_actions = 0
max_curve_index_clamps = 0
require_warmup_convergence = true

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#;
        fs::write(&toml_path, toml_content).expect("write TOML");
        let mut dwelling = Dwelling::from_toml_config_with_reports(&toml_path, Some(Vec::new()))
            .expect("build a dwelling without a warm-up");
        assert_eq!(
            dwelling.sim_config.health_policy,
            hares_input::HealthPolicy::strict(),
            "the TOML table spells the strict policy"
        );
        assert_eq!(
            dwelling.health().warmup,
            WarmupOutcome::Disabled,
            "no initialization duration, so warm-up never ran"
        );

        dwelling
            .simulate()
            .expect("the strict policy does not fail a run whose warm-up was disabled");

        assert_eq!(
            dwelling.health().warmup,
            WarmupOutcome::Disabled,
            "the disabled warm-up stays recorded as Disabled"
        );
    }

    /// The strict policy escalates a rejected control signal: the step
    /// fails naming the equipment the signal was refused by.
    #[test]
    fn strict_policy_escalates_rejected_control_signals_naming_the_target() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy::strict();
        let mut eq = TestEquipment::new(
            "LoadA",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init LoadA");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        // Out of bounds: target_soc must be within [0, 1].
        dwelling.apply_control(
            "LoadA",
            ControlSignal::SOCTarget {
                target_soc: 1.5,
                min_soc: None,
                max_soc: None,
            },
        );
        let err = dwelling
            .run_timestep(false)
            .expect_err("the strict policy escalates the rejected signal");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::RejectedControlSignal,
                    step_index: Some(0),
                    origin,
                    count: 1,
                    limit: 0,
                } if origin == "LoadA"
            ),
            "got: {err:?}"
        );
        // The counted rejection still landed on the run health.
        assert_eq!(dwelling.health.rejected_control_signals, 1);
    }

    /// A rejected-signal limit above one runs the gate's
    /// baseline-plus-count arithmetic: each pass's count lands on the run
    /// total the next pass's gate starts from, so two rejections pass a
    /// limit of two and the third fails naming the run total (three), not
    /// the pass's own count (one).
    #[test]
    fn rejected_signal_limit_counts_across_passes_naming_the_run_total() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy {
            max_rejected_control_signals: Some(2),
            ..hares_input::HealthPolicy::default()
        };
        let mut eq = TestEquipment::new(
            "LoadA",
            ControlCapabilities::POWER_SETPOINT | ControlCapabilities::SOC_TARGET,
        );
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init LoadA");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);
        // Out of bounds: target_soc must be within [0, 1].
        let out_of_bounds = || ControlSignal::SOCTarget {
            target_soc: 1.5,
            min_soc: None,
            max_soc: None,
        };

        dwelling.apply_control("LoadA", out_of_bounds());
        dwelling
            .run_timestep(false)
            .expect("the first rejection is within the limit");
        dwelling.apply_control("LoadA", out_of_bounds());
        dwelling
            .run_timestep(false)
            .expect("the second rejection reaches the limit exactly");
        dwelling.apply_control("LoadA", out_of_bounds());
        let err = dwelling
            .run_timestep(false)
            .expect_err("the third rejection crosses the limit");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::RejectedControlSignal,
                    step_index: Some(2),
                    origin,
                    count: 3,
                    limit: 2,
                } if origin == "LoadA"
            ),
            "the violation must name the run total the crossing happened at: got {err:?}"
        );
        assert_eq!(dwelling.health.rejected_control_signals, 3);
    }

    /// The strict policy escalates clamped actions through
    /// `record_clamped_actions`: the Result the method's contract reserves
    /// fills with the violation, and the run ends.
    #[test]
    fn strict_policy_escalates_clamped_actions() {
        let mut dwelling = bestest_dwelling();

        dwelling
            .record_clamped_actions(0)
            .expect("a zero count crosses no limit");
        dwelling
            .record_clamped_actions(2)
            .expect("counted clamps stay counted under the empty policy");
        dwelling.sim_config.health_policy = hares_input::HealthPolicy::strict();
        let err = dwelling
            .record_clamped_actions(1)
            .expect_err("the strict policy escalates the clamp");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::ClampedAction,
                    step_index: Some(_),
                    count: 3,
                    limit: 0,
                    ..
                }
            ),
            "got: {err:?}"
        );
        // The counted clamps still landed on the run health.
        assert_eq!(dwelling.health.clamped_actions, 3);
    }

    /// The strict policy escalates a drained curve-index clamp: the step
    /// fails naming the equipment whose curve lookup was clamped.
    #[test]
    fn strict_policy_escalates_curve_index_clamps_naming_the_equipment() {
        let mut dwelling = bestest_dwelling();
        dwelling.sim_config.health_policy = hares_input::HealthPolicy::strict();
        replace_equipment_for_test(
            &mut dwelling,
            vec![Box::new(CurveIndexClampEquipment::new("AC1"))],
        );

        let err = dwelling
            .run_timestep(false)
            .expect_err("the strict policy escalates the drained clamp");

        assert!(
            matches!(
                &err,
                HaresError::HealthPolicyViolation {
                    event: HealthEvent::CurveIndexClamp,
                    origin,
                    count,
                    limit: 0,
                    ..
                } if origin == "AC1" && *count >= 1
            ),
            "got: {err:?}"
        );
        // The counted clamps still landed on the run health.
        assert_eq!(dwelling.health.curve_index_clamps, err_count(&err));
    }

    /// The violation's count is the run total the crossing happened at.
    fn err_count(err: &HaresError) -> u64 {
        match err {
            HaresError::HealthPolicyViolation { count, .. } => *count,
            other => panic!("expected a policy violation, got {other:?}"),
        }
    }

    /// A latched non-finite telemetry write fails the step with
    /// `NanDetected`, naming the equipment and the key, in every build
    /// profile. NaN is never asserted equal to NaN: the error carries the
    /// key, the assertion matches by parts.
    #[test]
    fn non_finite_telemetry_fails_in_release() {
        let mut dwelling = bestest_dwelling();
        let mut eq = NonFiniteTelemetryEquipment::new("CorruptedTelemetry");
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("a latched non-finite telemetry write must fail the step");

        assert!(
            matches!(&err, HaresError::NanDetected { value_name, .. }
                if value_name.contains("corrupted_w")
                    && value_name.contains("CorruptedTelemetry")),
            "the failure must name the equipment and the key, got: {err:?}"
        );
    }

    /// A `set` on an unregistered telemetry key fails the step naming the
    /// equipment and the key, in every build profile: the unknown-key
    /// latch is enforced beside the non-finite latch at step end, turning
    /// the wiring fault the telemetry map latched into a run failure.
    #[test]
    fn unknown_key_telemetry_fails_in_release() {
        let mut dwelling = bestest_dwelling();
        let mut eq = UnknownKeyTelemetryEquipment::new("MiswiredTelemetry");
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_timestep(false)
            .expect_err("a latched unknown telemetry key must fail the step");

        assert!(
            matches!(&err, HaresError::Equipment(message)
                if message.contains("unregistered_w")
                    && message.contains("MiswiredTelemetry")),
            "the failure must name the equipment and the key, got: {err:?}"
        );
    }

    /// A NaN sensible gain into an unconditioned zone during warm-up fails
    /// the run: the zone NaN check covers every zone, warm-up included.
    #[test]
    fn nan_zone_temperature_during_warmup_fails() {
        let mut dwelling = bestest_dwelling();
        // Treat the single zone as unconditioned: the check grants no
        // exemption to unconditioned zones or warm-up.
        dwelling.zone_is_conditioned = vec![false];
        let mut eq = NanThermalGainEquipment::new("NanGain", ZoneId(1));
        eq.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(eq)]);

        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("a NaN zone temperature during warm-up must fail the run");

        assert!(
            matches!(
                &err,
                HaresError::InvariantViolation { check_name, .. } if check_name == "zone_temperature_nan"
            ),
            "got: {err:?}"
        );
    }

    /// The delivered-energy seam armed before warm-up forces
    /// `NegativeDeliveredEnergy` during the warm-up loop itself: warm-up no
    /// longer relaxes the HVAC delivered-energy invariant.
    #[test]
    fn negative_delivered_energy_during_warmup_fails() {
        let mut dwelling = bestest_dwelling();
        dwelling.set_hvac_negative_energy_failure_for_test();

        let err = dwelling
            .run_warmup_converged(&hares_input::WarmupConfig {
                max_days: 2,
                ..hares_input::WarmupConfig::default()
            })
            .expect_err("the armed seam must fail the warm-up run");

        assert!(
            matches!(&err, HaresError::NegativeDeliveredEnergy { .. }),
            "got: {err:?}"
        );
    }

    /// Two dwellings built from the same config (with warmup) and simulated
    /// produce identical step results — verifying deterministic reproducibility.
    #[test]
    fn same_seed_produces_identical_simulation_with_warmup() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path_a = dir.path().join("repro-a.toml");
        let toml_path_b = dir.path().join("repro-b.toml");

        let toml_content = r#"building_id = 2002

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 3600
duration = 172800
output_chunk_size = 1000
master_seed = 42
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#;

        fs::write(&toml_path_a, toml_content).expect("write TOML A");
        fs::write(&toml_path_b, toml_content).expect("write TOML B");

        let mut dwelling_a =
            Dwelling::from_toml_config_with_reports(&toml_path_a, Some(Vec::new()))
                .expect("build dwelling A");
        let mut dwelling_b =
            Dwelling::from_toml_config_with_reports(&toml_path_b, Some(Vec::new()))
                .expect("build dwelling B");

        let results_a = simulate_collecting_steps(&mut dwelling_a);
        let results_b = simulate_collecting_steps(&mut dwelling_b);

        assert_eq!(results_a.len(), results_b.len(), "step counts must match");

        for (i, (step_a, step_b)) in results_a.iter().zip(results_b.iter()).enumerate() {
            assert_eq!(
                step_a.zone_temperatures_c, step_b.zone_temperatures_c,
                "zone temperatures must match at step {i}"
            );
        }
    }

    /// Two dwellings without warmup also produce identical results — the RNG
    /// restoration code must not break the no-warmup path.
    #[test]
    fn same_seed_produces_identical_simulation_without_warmup() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path_a = dir.path().join("nowu-repro-a.toml");
        let toml_path_b = dir.path().join("nowu-repro-b.toml");

        let toml_content = r#"building_id = 2003

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = 7
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#;

        fs::write(&toml_path_a, toml_content).expect("write TOML A");
        fs::write(&toml_path_b, toml_content).expect("write TOML B");

        let mut dwelling_a =
            Dwelling::from_toml_config_with_reports(&toml_path_a, Some(Vec::new()))
                .expect("build dwelling A");
        let mut dwelling_b =
            Dwelling::from_toml_config_with_reports(&toml_path_b, Some(Vec::new()))
                .expect("build dwelling B");

        let results_a = simulate_collecting_steps(&mut dwelling_a);
        let results_b = simulate_collecting_steps(&mut dwelling_b);

        assert_eq!(results_a.len(), results_b.len(), "step counts must match");

        for (i, (step_a, step_b)) in results_a.iter().zip(results_b.iter()).enumerate() {
            assert_eq!(
                step_a.zone_temperatures_c, step_b.zone_temperatures_c,
                "zone temperatures must match at step {i}"
            );
        }
    }

    #[cfg(feature = "observe")]
    #[test]
    fn custom_solvers_captured_in_observer_snapshot() {
        use hares_types::{DomainId, DomainSolver, DomainUpdate, EnvironmentState, PortSlots};
        use std::time::Duration;

        struct StubSolver {
            id: DomainId,
            state: Vec<f64>,
        }

        impl DomainSolver for StubSolver {
            fn domain_id(&self) -> DomainId {
                self.id
            }
            fn resolve(
                &mut self,
                _ports: &PortSlots,
                _env: &EnvironmentState,
                _dt: Duration,
                _out: &mut DomainUpdate,
            ) -> std::result::Result<(), HaresError> {
                Ok(())
            }
            fn observation_state(&self) -> Vec<f64> {
                self.state.clone()
            }
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("custom-solver-capture.toml");

        std::fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        dwelling
            .install_domain_solver(Box::new(StubSolver {
                id: DomainId(42),
                state: vec![1.0, 2.0, 3.0],
            }))
            .expect("install stub solver");

        dwelling.enable_observer(10);

        dwelling.run_timestep(false).expect("step");

        let snapshots = dwelling.drain_observations();
        assert_eq!(snapshots.len(), 1, "expected one snapshot after one step");

        let snapshot = &snapshots[0];
        let custom_capture = snapshot
            .phases
            .post_custom_solvers
            .as_ref()
            .expect("post_custom_solvers must be populated");

        assert_eq!(custom_capture.solvers.len(), 1);
        assert_eq!(custom_capture.solvers[0].domain_id, DomainId(42));
        assert_eq!(custom_capture.solvers[0].state, vec![1.0, 2.0, 3.0]);
    }

    #[cfg(feature = "observe")]
    #[test]
    fn builtin_and_custom_solver_captures_coexist() {
        use hares_types::{DomainId, DomainSolver, DomainUpdate, EnvironmentState, PortSlots};
        use std::time::Duration;

        struct StubSolver {
            id: DomainId,
        }

        impl DomainSolver for StubSolver {
            fn domain_id(&self) -> DomainId {
                self.id
            }
            fn resolve(
                &mut self,
                _ports: &PortSlots,
                _env: &EnvironmentState,
                _dt: Duration,
                _out: &mut DomainUpdate,
            ) -> std::result::Result<(), HaresError> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("coexist-capture.toml");

        std::fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 1.0
"#,
        )
        .expect("write synthetic TOML");

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        dwelling
            .install_domain_solver(Box::new(StubSolver { id: DomainId(77) }))
            .expect("install stub solver");

        dwelling.enable_observer(10);

        dwelling.run_timestep(false).expect("step");

        let snapshots = dwelling.drain_observations();
        assert_eq!(snapshots.len(), 1);

        let snapshot = &snapshots[0];

        let solver_capture = snapshot
            .phases
            .post_solvers
            .as_ref()
            .expect("post_solvers must be populated for built-in solvers");

        assert!(
            !solver_capture.thermal_update.zone_temperatures_c.is_empty(),
            "thermal update must contain zone temperatures"
        );

        let custom_capture = snapshot
            .phases
            .post_custom_solvers
            .as_ref()
            .expect("post_custom_solvers must be populated for custom solvers");

        assert_eq!(custom_capture.solvers.len(), 1);
        assert_eq!(custom_capture.solvers[0].domain_id, DomainId(77));
    }

    // ── Dwelling RNG advancement tests ──

    /// Construct a `Dwelling`, advance one timestep, and assert that the
    /// dwelling RNG's word position has changed (i.e. it was sampled during
    /// the timestep).  This verifies the core fix for T-0213.
    #[test]
    fn dwelling_rng_is_advanced_during_timestep() {
        let (_dir, toml_path) = temp_toml("rng_advance");
        write_minimal_toml(&toml_path);

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");
        let pos_before = dwelling.rng.get_word_pos();
        dwelling.step().expect("step succeeds");
        let pos_after = dwelling.rng.get_word_pos();
        assert!(
            pos_after > pos_before,
            "dwelling RNG word position {pos_before} must increase after step, got {pos_after}"
        );
    }

    /// Construct two identical dwellings with the same `master_seed` and
    /// `bldg_id`, run `simulate()` to completion on both, and assert that
    /// all `StepResult` fields match within `f64::EPSILON`.  This is the
    /// end-to-end reproducibility regression test from Recommendation #3
    /// of the underlying review finding.
    #[test]
    fn identical_dwellings_produce_reproducible_results() {
        let (_dir_a, toml_path_a) = temp_toml("rng_repro_a");
        write_minimal_toml(&toml_path_a);
        let (_dir_b, toml_path_b) = temp_toml("rng_repro_b");
        fs::copy(&toml_path_a, &toml_path_b).expect("copy TOML");

        let mut a = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling A");
        let mut b = Dwelling::from_toml_config(&toml_path_b).expect("build dwelling B");

        let results_a = simulate_collecting_steps(&mut a);
        let results_b = simulate_collecting_steps(&mut b);

        assert_eq!(
            results_a.len(),
            results_b.len(),
            "both dwellings must produce the same number of steps"
        );

        for (i, (step_a, step_b)) in results_a.iter().zip(results_b.iter()).enumerate() {
            assert_eq!(
                step_a.timestamp, step_b.timestamp,
                "step {i}: timestamps must match"
            );
            assert!(
                (step_a.net_electric_power_w - step_b.net_electric_power_w).abs() < f64::EPSILON,
                "step {i}: net_electric_power_w mismatch: {} vs {}",
                step_a.net_electric_power_w,
                step_b.net_electric_power_w,
            );
            assert_eq!(
                step_a.zone_temperatures_c.len(),
                step_b.zone_temperatures_c.len(),
                "step {i}: zone count mismatch"
            );
            for (z, (zt_a, zt_b)) in step_a
                .zone_temperatures_c
                .iter()
                .zip(step_b.zone_temperatures_c.iter())
                .enumerate()
            {
                assert!(
                    (zt_a.1 - zt_b.1).abs() < f64::EPSILON,
                    "step {i} zone {z}: temperature mismatch: {} vs {}",
                    zt_a.1,
                    zt_b.1,
                );
            }
            assert!(
                (step_a.hvac_heating_w - step_b.hvac_heating_w).abs() < f64::EPSILON,
                "step {i}: hvac_heating_w mismatch"
            );
            assert!(
                (step_a.hvac_cooling_w - step_b.hvac_cooling_w).abs() < f64::EPSILON,
                "step {i}: hvac_cooling_w mismatch"
            );
            assert!(
                (step_a.gas_power_w - step_b.gas_power_w).abs() < f64::EPSILON,
                "step {i}: gas_power_w mismatch"
            );
        }
    }

    /// Helper: write a synthetic TOML with a stochastic CookingRange event
    /// load so the reproducibility test exercises RNG-dependent behaviour.
    fn write_event_load_toml(path: &PathBuf, master_seed: u64, duration_s: u64) {
        let content = format!(
            r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = {duration_s}
output_chunk_size = 1000
master_seed = {master_seed}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0

[event_load]
active_power_w = 500.0
active_duration_s = 60.0
cooldown_duration_s = 60.0
event_probability = 0.5
sensible_gain_fraction = 0.72
latent_gain_fraction = 0.08
"#
        );
        fs::write(path, &content).expect("write event-load TOML");
    }

    /// Construct two identical dwellings with a stochastic event-based load
    /// (CookingRange at p=0.5), run `simulate()` to completion, and assert
    /// all `StepResult` fields match within `f64::EPSILON`.  The event load
    /// consumes the dwelling's hierarchical RNG, so this test catches
    /// non-determinism from RNG state leakage, hash-map iteration order, and
    /// floating-point order-of-operations in stochastic code paths.
    #[test]
    fn identical_dwellings_with_stochastic_load_produce_reproducible_results() {
        let (_dir_a, toml_path_a) = temp_toml("rng_stoch_repro_a");
        write_event_load_toml(&toml_path_a, 42, 600);
        let (_dir_b, toml_path_b) = temp_toml("rng_stoch_repro_b");
        fs::copy(&toml_path_a, &toml_path_b).expect("copy TOML");

        let mut a = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling A");
        let mut b = Dwelling::from_toml_config(&toml_path_b).expect("build dwelling B");

        let results_a = simulate_collecting_steps(&mut a);
        let results_b = simulate_collecting_steps(&mut b);

        assert_eq!(
            results_a.len(),
            results_b.len(),
            "both dwellings must produce the same number of steps"
        );

        for (i, (step_a, step_b)) in results_a.iter().zip(results_b.iter()).enumerate() {
            assert_eq!(
                step_a.timestamp, step_b.timestamp,
                "step {i}: timestamps must match"
            );
            assert!(
                (step_a.net_electric_power_w - step_b.net_electric_power_w).abs() < f64::EPSILON,
                "step {i}: net_electric_power_w mismatch: {} vs {}",
                step_a.net_electric_power_w,
                step_b.net_electric_power_w,
            );
            assert_eq!(
                step_a.zone_temperatures_c.len(),
                step_b.zone_temperatures_c.len(),
                "step {i}: zone count mismatch"
            );
            for (z, (zt_a, zt_b)) in step_a
                .zone_temperatures_c
                .iter()
                .zip(step_b.zone_temperatures_c.iter())
                .enumerate()
            {
                assert!(
                    (zt_a.1 - zt_b.1).abs() < f64::EPSILON,
                    "step {i} zone {z}: temperature mismatch: {} vs {}",
                    zt_a.1,
                    zt_b.1,
                );
            }
            assert!(
                (step_a.hvac_heating_w - step_b.hvac_heating_w).abs() < f64::EPSILON,
                "step {i}: hvac_heating_w mismatch"
            );
            assert!(
                (step_a.hvac_cooling_w - step_b.hvac_cooling_w).abs() < f64::EPSILON,
                "step {i}: hvac_cooling_w mismatch"
            );
            assert!(
                (step_a.gas_power_w - step_b.gas_power_w).abs() < f64::EPSILON,
                "step {i}: gas_power_w mismatch"
            );
        }
    }

    /// Smoke test: two dwellings with the same stochastic event-load config
    /// but different `master_seed` values MUST produce meaningfully different
    /// output trajectories. The event load draws from the dwelling's
    /// hierarchical RNG at each idle step to decide whether to start an
    /// event; the start probability is the per-hour basis, so a day of
    /// one-minute steps at `event_probability = 0.5` starts the load about
    /// seven times, and different seeds produce different event sequences,
    /// proving the RNG is actually consumed (not just a fixed sequence)
    /// and that the stochastic pipeline is live.
    #[test]
    fn different_master_seeds_produce_different_event_load_outputs() {
        let (_dir_a, toml_path_a) = temp_toml("rng_smoke_seed_a");
        write_event_load_toml(&toml_path_a, 42, 86_400);
        let (_dir_b, toml_path_b) = temp_toml("rng_smoke_seed_b");
        write_event_load_toml(&toml_path_b, 99, 86_400);

        let mut a = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling A (seed 42)");
        let mut b = Dwelling::from_toml_config(&toml_path_b).expect("build dwelling B (seed 99)");

        let results_a = simulate_collecting_steps(&mut a);
        let results_b = simulate_collecting_steps(&mut b);

        assert_eq!(
            results_a.len(),
            results_b.len(),
            "both dwellings must produce the same number of steps"
        );

        // At least one timestep must have a different net electric power:
        // two different ChaCha8 seeds' draw sequences agreeing start for
        // step across a day is astronomically unlikely.
        let any_differ = results_a.iter().zip(results_b.iter()).any(|(sa, sb)| {
            (sa.net_electric_power_w - sb.net_electric_power_w).abs() > f64::EPSILON
        });
        assert!(
            any_differ,
            "different master seeds (42 vs 99) must produce different \
             net_electric_power_w on at least one timestep; \
             if this fails consistently, the stochastic event-load RNG \
             pipeline is likely dead or producing a fixed sequence"
        );
    }

    /// Helper: write a synthetic TOML with a schedule-based event window and
    /// probability (24-hour vectors) so the reproducibility test exercises
    /// the `ColumnRef`-based schedule path through `build_synthetic_schedule`
    /// and `parse_event_schedule_sources`.
    fn write_event_load_schedule_toml(path: &PathBuf, master_seed: u64) {
        let content = format!(
            r#"building_id = 9002

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600
output_chunk_size = 1000
master_seed = {master_seed}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0

[event_load]
active_power_w = 500.0
active_duration_s = 60.0
cooldown_duration_s = 60.0
event_probability = 0.5
sensible_gain_fraction = 0.72
latent_gain_fraction = 0.08
event_window_schedule = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0]
event_probability_schedule = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0]
"#
        );
        fs::write(path, &content).expect("write event-load schedule TOML");
    }

    /// Construct two identical dwellings with a schedule-based stochastic
    /// event load, run `simulate()` to completion, and assert all
    /// `StepResult` fields match within `f64::EPSILON`.  This exercises the
    /// `ColumnRef` path through `build_synthetic_schedule` →
    /// `parse_event_schedule_sources`, confirming that schedule-column-based
    /// event window and probability sources produce deterministic output when
    /// given the same master seed.
    #[test]
    fn identical_dwellings_with_schedule_based_stochastic_load_produce_reproducible_results() {
        let (_dir_a, toml_path_a) = temp_toml("rng_sched_repro_a");
        write_event_load_schedule_toml(&toml_path_a, 42);
        let (_dir_b, toml_path_b) = temp_toml("rng_sched_repro_b");
        fs::copy(&toml_path_a, &toml_path_b).expect("copy TOML");

        let mut a = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling A");
        let mut b = Dwelling::from_toml_config(&toml_path_b).expect("build dwelling B");

        let results_a = simulate_collecting_steps(&mut a);
        let results_b = simulate_collecting_steps(&mut b);

        assert_eq!(
            results_a.len(),
            results_b.len(),
            "both dwellings must produce the same number of steps"
        );

        for (i, (step_a, step_b)) in results_a.iter().zip(results_b.iter()).enumerate() {
            assert_eq!(
                step_a.timestamp, step_b.timestamp,
                "step {i}: timestamps must match"
            );
            assert!(
                (step_a.net_electric_power_w - step_b.net_electric_power_w).abs() < f64::EPSILON,
                "step {i}: net_electric_power_w mismatch: {} vs {}",
                step_a.net_electric_power_w,
                step_b.net_electric_power_w,
            );
            for (z, (zt_a, zt_b)) in step_a
                .zone_temperatures_c
                .iter()
                .zip(step_b.zone_temperatures_c.iter())
                .enumerate()
            {
                assert!(
                    (zt_a.1 - zt_b.1).abs() < f64::EPSILON,
                    "step {i} zone {z}: temperature mismatch: {} vs {}",
                    zt_a.1,
                    zt_b.1,
                );
            }
            assert!(
                (step_a.hvac_heating_w - step_b.hvac_heating_w).abs() < f64::EPSILON,
                "step {i}: hvac_heating_w mismatch"
            );
            assert!(
                (step_a.hvac_cooling_w - step_b.hvac_cooling_w).abs() < f64::EPSILON,
                "step {i}: hvac_cooling_w mismatch"
            );
            assert!(
                (step_a.gas_power_w - step_b.gas_power_w).abs() < f64::EPSILON,
                "step {i}: gas_power_w mismatch"
            );
        }
    }

    /// Checkpoint a dwelling mid-simulation, restore it into a fresh
    /// dwelling, continue simulation, and assert that the restored
    /// dwelling produces identical results to the uninterrupted dwelling
    /// for all remaining timesteps.
    #[test]
    fn checkpoint_restart_produces_identical_continuation() {
        let (_dir_a, toml_path_a) = temp_toml("rng_ckpt_a");
        {
            let toml = format!(
                r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = {}
# extra steps to allow restart+duration
output_chunk_size = 1000
master_seed = 42
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#,
                // 5 min = 5 steps at 60s resolution.
                300
            );
            fs::write(&toml_path_a, toml).expect("write TOML A");
        }

        const CHECKPOINT_AT_STEP: u64 = 3;

        // --- Uninterrupted reference run ---
        let mut ref_dwelling =
            Dwelling::from_toml_config(&toml_path_a).expect("build ref dwelling");
        let ref_results = simulate_collecting_steps(&mut ref_dwelling);

        // --- Interrupted run: step to checkpoint, save, restore, continue ---
        let mut dwelling_a = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling A");
        for _ in 0..CHECKPOINT_AT_STEP {
            dwelling_a.step().expect("step before checkpoint");
        }
        let checkpoint = dwelling_a.save_checkpoint().expect("save checkpoint");

        let (_cp_dir, cp_path) = temp_toml("rng_ckpt");
        checkpoint.save(&cp_path).expect("write checkpoint file");
        let loaded_cp = DwellingCheckpoint::load(&cp_path).expect("load checkpoint");

        let mut dwelling_b = Dwelling::from_toml_config(&toml_path_a).expect("build dwelling B");
        dwelling_b
            .load_checkpoint(loaded_cp)
            .expect("restore checkpoint");

        let mut restarted_steps = Vec::new();
        while let Ok(step) = dwelling_b.step() {
            restarted_steps.push(step);
        }

        let ref_tail = &ref_results[CHECKPOINT_AT_STEP as usize..];
        let compare_len = ref_tail.len().min(restarted_steps.len());

        assert!(
            compare_len > 0,
            "no steps to compare after checkpoint restart"
        );

        for i in 0..compare_len {
            let ref_step = &ref_tail[i];
            let res_step = &restarted_steps[i];
            assert_eq!(
                ref_step.timestamp, res_step.timestamp,
                "step {i}: timestamps must match"
            );
            assert!(
                (ref_step.net_electric_power_w - res_step.net_electric_power_w).abs()
                    < f64::EPSILON,
                "step {i}: net_electric_power_w mismatch"
            );
            assert!(
                (ref_step.hvac_heating_w - res_step.hvac_heating_w).abs() < f64::EPSILON,
                "step {i}: hvac_heating_w mismatch"
            );
            assert!(
                (ref_step.hvac_cooling_w - res_step.hvac_cooling_w).abs() < f64::EPSILON,
                "step {i}: hvac_cooling_w mismatch"
            );
            assert!(
                (ref_step.gas_power_w - res_step.gas_power_w).abs() < f64::EPSILON,
                "step {i}: gas_power_w mismatch"
            );
        }
    }

    // ── Telemetry-to-Column Mapping Tests ──

    /// In one run whose row plan holds a `Named` single-column selection
    /// and a `Verbosity(8)` selection, the named projection is the
    /// verbosity projection's slot for the same variable, and the values
    /// the projection reads over the run equal the recorded frame's column
    /// on bits: one union row is written, and both projections read it.
    #[test]
    fn single_column_projection_bitwise_equals_full_verbosity_column() {
        use arrow::array::Float64Array;

        let mut dwelling = bestest_dwelling();
        let equipment = equipment_refs(&dwelling.equipment);
        let actors: Vec<&dyn Actor> = dwelling.actors.iter().map(AsRef::as_ref).collect();
        // The schema at full verbosity for this dwelling, built exactly as
        // the freeze builds it: from the dwelling's catalogue, whose actor
        // block already carries the actor columns.
        let catalogue = dwelling.catalogue();
        let schema = hares_output::build_schema(&catalogue, 8, false);
        let schema = enrich_schema_with_telemetry_units(schema, &equipment, &catalogue);
        let column_name = "Total Electric Power (kW)";
        let selections = [
            hares_input::Selection::Named(vec![column_name.to_string()]),
            hares_input::Selection::Verbosity(8),
        ];
        let row_plan =
            hares_output::RowPlan::build(&selections, &hares_output::SchemaSurface::new(&schema))
                .expect("plan builds");
        let expected: std::collections::HashSet<String> = schema
            .fields()
            .iter()
            .skip(1)
            .map(|f| f.name().clone())
            .collect();
        let bindings = build_output_row_bindings(
            &schema,
            &hares_output::recording::build_output_column_index(&schema),
            &equipment,
            &recording::actor_telemetry_views(&actors),
            &expected,
            dwelling.roster.bus_topology.buses(),
            dwelling.roster.bus_topology.components(),
        )
        .expect("bindings resolve");

        // One recorder per report, each with its own schema: the named
        // report's schema spans its one column; the verbosity report's is
        // the full tier-8 schema. Both are memory destinations, so both
        // frames retain every batch.
        let named_schema =
            hares_output::build_schema_for_columns(&catalogue, &[column_name.to_string()]);
        let named_schema = enrich_schema_with_telemetry_units(named_schema, &equipment, &catalogue);
        let named_recorder =
            StreamingRecorder::new(named_schema, 10, hares_input::Destination::Memory)
                .expect("named recorder");
        let full_recorder =
            StreamingRecorder::new(schema.clone(), 10, hares_input::Destination::Memory)
                .expect("full recorder");
        dwelling.recorders = vec![named_recorder, full_recorder];
        dwelling.roster.row_plan = row_plan;
        dwelling
            .roster
            .recording
            .install_projections(&dwelling.roster.row_plan);
        dwelling.roster.union_schema = schema;
        dwelling.roster.expected_columns = expected;
        dwelling.roster.recording.bindings = bindings;

        // The named projection is the single slot the verbosity projection
        // also carries.
        let named_slot = dwelling.roster.row_plan.projection(0)[0];
        assert!(dwelling.roster.row_plan.projection(1).contains(&named_slot));

        let mut projected: Vec<u64> = Vec::new();
        for _ in 0..24 {
            dwelling.run_timestep(true).expect("dwelling steps");
            projected.push(dwelling.roster.row_plan.row()[named_slot].to_bits());
        }

        let full_batches: Vec<_> = dwelling.recorders[1].flushed_batches().to_vec();
        assert!(!full_batches.is_empty(), "rows were flushed during the run");
        let mut recorded: Vec<u64> = Vec::new();
        for batch in &full_batches {
            // Schema column 0 is the timestamp; value columns follow.
            let column = batch.column(named_slot + 1);
            let values = column
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("float64 column");
            for i in 0..values.len() {
                recorded.push(values.value(i).to_bits());
            }
        }
        // The named report's own frame: its single value column, the
        // projection's read of the same union row.
        let named_batches: Vec<_> = dwelling.recorders[0].flushed_batches().to_vec();
        assert_eq!(
            named_batches.len(),
            full_batches.len(),
            "both reports record every step"
        );
        let mut named_recorded: Vec<u64> = Vec::new();
        for batch in &named_batches {
            let column = batch.column(1);
            let values = column
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("float64 column");
            for i in 0..values.len() {
                named_recorded.push(values.value(i).to_bits());
            }
        }
        assert_eq!(
            recorded,
            projected[..recorded.len()],
            "every flushed row's column equals the projection's read of the \
             same step, on bits"
        );
        assert_eq!(
            named_recorded, recorded,
            "the named report's frame equals the verbosity report's column, on bits"
        );
    }

    /// The production plan's placement, pinned at a fixed step of a real
    /// run: the Verbosity(2) plan's producer slots sit at the frozen
    /// schema's value-column indices (the columns the golden digests
    /// address, the timestamp column leading), and the row the plan placed
    /// is the row the recorder recorded, slot for slot, on bits.
    #[test]
    fn row_plan_places_values_at_golden_column_indices() {
        use arrow::array::Float64Array;

        let mut dwelling = bestest_dwelling();
        let equipment = equipment_refs(&dwelling.equipment);
        let actors: Vec<&dyn Actor> = dwelling.actors.iter().map(AsRef::as_ref).collect();
        // The schema at verbosity 2 for this dwelling, built exactly as the
        // freeze builds it: from the dwelling's catalogue, whose actor
        // block already carries the actor columns.
        let catalogue = dwelling.catalogue();
        let schema = hares_output::build_schema(&catalogue, 2, false);
        let schema = enrich_schema_with_telemetry_units(schema, &equipment, &catalogue);
        // The golden column indices: every value column's position by name,
        // the map the freeze resolved against.
        let golden_columns = build_output_column_index(&schema);
        let row_plan = hares_output::RowPlan::build(
            &[hares_input::Selection::Verbosity(2)],
            &hares_output::SchemaSurface::new(&schema),
        )
        .expect("plan builds");
        let bindings = build_output_row_bindings(
            &schema,
            &golden_columns,
            &equipment,
            &recording::actor_telemetry_views(&actors),
            &golden_columns.keys().cloned().collect(),
            dwelling.roster.bus_topology.buses(),
            dwelling.roster.bus_topology.components(),
        )
        .expect("bindings resolve");

        let recorder = StreamingRecorder::new(schema.clone(), 1, hares_input::Destination::Memory)
            .expect("recorder");
        dwelling.recorders = vec![recorder];
        // The step's record gate reads the configured reports.
        dwelling.reports = vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(2),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Memory,
        }];
        dwelling.roster.row_plan = row_plan;
        dwelling
            .roster
            .recording
            .install_projections(&dwelling.roster.row_plan);
        dwelling.roster.union_schema = schema;
        dwelling.roster.expected_columns = golden_columns.keys().cloned().collect();
        dwelling.roster.recording.bindings = bindings;

        // Three steps of the real run; the third is the fixed step the pin
        // reads. A chunk size of 1 flushes one batch per row, so batch
        // FIXED_STEP is that step's recorded row.
        const FIXED_STEP: usize = 2;
        let mut last_step = None;
        for _ in 0..=FIXED_STEP {
            last_step = Some(dwelling.step().expect("dwelling steps"));
        }
        let step = last_step.expect("the run stepped");

        let batches: Vec<_> = dwelling
            .recorders
            .first()
            .expect("recorder with retained batches")
            .flushed_batches()
            .to_vec();
        assert!(batches.len() > FIXED_STEP, "one batch flushed per row");
        let batch = &batches[FIXED_STEP];
        assert_eq!(batch.num_rows(), 1, "a chunk size of 1 flushes row by row");
        // The plan's slots span exactly the value columns, and the placed
        // row is the recorded row slot for slot: plan slot s is frame
        // column s+1, on bits.
        assert_eq!(
            dwelling.roster.row_plan.slots(),
            golden_columns.len(),
            "the plan spans exactly the schema's value columns"
        );
        for slot in 0..dwelling.roster.row_plan.slots() {
            let column = batch.column(slot + 1);
            let values = column
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("float64 column");
            assert_eq!(
                values.value(0).to_bits(),
                dwelling.roster.row_plan.row()[slot].to_bits(),
                "the plan's slot {slot} must sit at frame column {}",
                slot + 1
            );
        }
        // And the placement is by name: the slot the plan resolves a
        // variable to is the golden column index the freeze resolved it at.
        let name = "Total Electric Power (kW)";
        let golden_index = golden_columns[name];
        assert_eq!(
            batch.schema().field(golden_index + 1).name(),
            name,
            "the golden index must address the named frame column"
        );
        let column = batch.column(golden_index + 1);
        let values = column
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("float64 column");
        assert_eq!(
            values.value(0).to_bits(),
            uom::si::f64::Power::new::<uom::si::power::watt>(step.net_electric_power_w)
                .get::<uom::si::power::kilowatt>()
                .to_bits(),
            "the placed value at the named variable's golden index is the \
             step's own value, on bits"
        );
    }

    /// Swapping in a shorter roster rebuilds the whole producer bindings
    /// against the frozen schema: the axis-specific setpoint sources follow
    /// the new roster (unbound when it carries no thermostat), so the step
    /// after the swap neither indexes a stale position out of bounds nor
    /// reads the wrong equipment's setpoint state. The row the step places
    /// is checked at its rebuilt slots.
    #[test]
    fn replace_with_shorter_roster_rebuilds_the_bindings_and_steps() {
        let mut dwelling = bestest_dwelling();
        // One memory report at verbosity 0: the freeze the swaps' roster
        // plans rebuild the bindings through.
        dwelling.reports = vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(0),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Memory,
        }];
        dwelling.output_chunk_size = 1;

        // The real freeze: the entrance runs the roster plan, building the
        // level-0 memory recorder and the bindings the helper swaps below
        // rebuild against.
        let mut warmup = TestEquipment::new("Warmup Load", ControlCapabilities::empty());
        warmup
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init warmup stub");
        dwelling
            .add_equipment(Box::new(warmup))
            .expect("the warmup load registers");

        // First swap: two stubs, the second serving the heating axis so the
        // bindings freeze its equipment position (1) as the heating setpoint
        // source and leave cooling unbound.
        let mut load = TestEquipment::new("Interference Load", ControlCapabilities::empty());
        load.init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init load stub");
        let mut heater = TestEquipment::new("Storage Heater", ControlCapabilities::empty());
        heater
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init heater stub");
        // The setpoint source follows the TYPED thermostat axes, not the
        // descriptor's end use: the stub declares a heating thermostat, as
        // a real heating unit's `thermostat_axes` does.
        heater.descriptor.end_use = EndUse::HVAC_HEATING;
        heater.thermostat_axes = Some(hares_types::ThermostatAxes::One(
            hares_types::ThermostatAxis::Heating,
        ));
        replace_equipment_for_test(&mut dwelling, vec![Box::new(load), Box::new(heater)]);
        assert_eq!(
            dwelling
                .roster
                .recording
                .bindings
                .dwelling
                .heating_setpoint_source,
            Some(1),
            "the rebuilt bindings must freeze the new roster's heating source"
        );
        assert_eq!(
            dwelling
                .roster
                .recording
                .bindings
                .dwelling
                .cooling_setpoint_source,
            None,
            "no unit serves the cooling axis"
        );

        // Second swap: one stub, no thermostat, a roster shorter than the
        // frozen position. The rebuilt bindings unbind both axes; a stale
        // position 1 would index the swapped roster out of bounds.
        let mut load2 = TestEquipment::new("Sole Load", ControlCapabilities::empty());
        load2
            .init(&EquipmentConfig::default(), &dwelling.latest_env)
            .expect("init sole load stub");
        replace_equipment_for_test(&mut dwelling, vec![Box::new(load2)]);
        assert_eq!(
            dwelling
                .roster
                .recording
                .bindings
                .dwelling
                .heating_setpoint_source,
            None,
            "the shorter roster carries no heating thermostat, so the axis must unbind"
        );
        assert_eq!(
            dwelling
                .roster
                .recording
                .bindings
                .dwelling
                .cooling_setpoint_source,
            None,
            "the shorter roster carries no cooling thermostat, so the axis must unbind"
        );

        // The step lands, and the row is correct at the rebuilt bindings:
        // the placed row is the recorded row slot for slot, on bits.
        let step = dwelling.step().expect("step after the shorter swap");
        let placed: Vec<u64> = dwelling
            .roster
            .row_plan
            .row()
            .iter()
            .map(|v| v.to_bits())
            .collect();
        let total_electric = dwelling
            .roster
            .recording
            .bindings
            .dwelling
            .total_electric
            .expect("the level-0 schema binds the total electric column");
        assert_eq!(total_electric, 0, "the first value column at level 0");
        assert_eq!(
            placed[total_electric],
            step.net_electric_power_w.to_bits(),
            "the placed total electric power is the step's own value, on bits"
        );
        let batches: Vec<_> = dwelling
            .recorders
            .first()
            .expect("recorder with retained batches")
            .flushed_batches()
            .to_vec();
        assert!(!batches.is_empty(), "the step's row was flushed");
        use arrow::array::Float64Array;
        let batch = &batches[batches.len() - 1];
        assert_eq!(batch.num_rows(), 1, "a chunk size of 1 flushes row by row");
        assert_eq!(
            placed.len(),
            batch.num_columns() - 1,
            "the placed row addresses every value column"
        );
        for (slot, &bits) in placed.iter().enumerate() {
            let values = batch
                .column(slot + 1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("float64 column");
            assert_eq!(
                values.value(0).to_bits(),
                bits,
                "the placed row must be the recorded row at slot {slot}, on bits"
            );
        }
    }

    /// Interest-filtering state must stay per-equipment: `prev_equipment_modes`
    /// is `EquipmentId`-keyed and `equipment_mode_changed` attributes a mode
    /// change to the actor's target equipment by comparing against this map.
    /// Under the pre-I-06 identity collapse every equipment shared id 0, the
    /// map collapsed to a single entry, and every actor's target was compared
    /// against the *wrong* equipment's previous mode (spurious or missed
    /// wakeups). Built through the real assembly path (`from_toml_config` →
    /// `build_from_blueprint` → the id-injection pass), not hand-injected ids.
    #[test]
    fn prev_equipment_modes_has_one_entry_per_equipment_after_step() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("modes.toml");
        fs::write(
            &toml_path,
            r#"building_id = 998
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.8
[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
[infiltration]
ach = 0.0
[schedule]
occupancy = 1.0
[event_load]
active_power_w = 1500.0
event_probability = 1.0"#,
        )
        .expect("write synthetic TOML");
        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        assert!(
            dwelling.equipment.len() >= 2,
            "precondition: the synthetic dwelling must assemble multiple equipment \
             for the map-collapse check to bite, got {}",
            dwelling.equipment.len()
        );
        dwelling.step().expect("first step succeeds");
        assert_eq!(
            dwelling.prev_equipment_modes.len(),
            dwelling.latest_env.equipment_core.len(),
            "the mode-change map is rebuilt from equipment_core each step — it must \
             carry one entry per stepped equipment, not collapse onto shared ids"
        );
        assert_eq!(
            dwelling.prev_equipment_modes.len(),
            dwelling.equipment.len(),
            "every equipment in the vector must be individually keyed in \
             prev_equipment_modes so mode changes attribute to the right equipment"
        );
    }

    #[test]
    fn add_equipment_rejects_direct_lut_mutation_via_trait_reference() {
        let dir = tempfile::tempdir().expect("temp dir");
        let toml_path = dir.path().join("lut-guard.toml");
        fs::write(
            &toml_path,
            r#"building_id = 999
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 120
output_chunk_size = 1000
master_seed = 0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0
[materials]
wall_r_value_m2_k_w = 2.8
[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
[weather]
outdoor_temp_c = -10.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
[infiltration]
ach = 0.0
[schedule]
occupancy = 1.0"#,
        )
        .expect("write synthetic TOML");

        let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

        let eq = Box::new(TestEquipment::new(
            "GuardTest",
            ControlCapabilities::empty(),
        ));
        dwelling
            .add_equipment(eq)
            .expect("add_equipment should succeed");

        let eq_ref = dwelling
            .equipment
            .iter_mut()
            .find(|e| e.descriptor().name == "GuardTest")
            .expect("equipment should be in dwelling after add_equipment");

        let err = eq_ref
            .set_ocv_table(OcvTable::default_li_nmc())
            .unwrap_err();
        assert!(
            err.to_string().contains("already initialized"),
            "rejection must be an initialization guard error, got: {:?}",
            err
        );
    }

    /// A shared step result written by `run_timestep_into` must hold
    /// EXACTLY the values the by-value `run_timestep` returns at every
    /// step: no staleness from the previous step, no partial writes. Two
    /// identically built dwellings step in lockstep; one reuses one
    /// buffer, one takes a fresh result per step.
    #[test]
    fn step_into_matches_step_by_value_every_step() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");
        let build = || {
            Dwelling::from_hpxml_with_reports(
                HpxmlInputs {
                    hpxml_path: &hpxml,
                    schedule_path: &schedule,
                    weather_path: &weather,
                },
                start_time,
                chrono::Duration::minutes(15),
                chrono::Duration::hours(2),
                None,
                Vec::new(),
                root.join("python/hares/defaults"),
            )
            .expect("build the fixture dwelling")
        };
        let mut shared_dwelling = build();
        let mut fresh_dwelling = build();

        let mut shared = StepResult::default();
        let mut last_fresh_len = 0usize;
        for step in 0..6 {
            shared_dwelling
                .run_timestep_into(false, &mut shared)
                .expect("shared-buffer step");
            let fresh = fresh_dwelling.run_timestep(false).expect("fresh step");
            assert_eq!(
                shared, fresh,
                "step {step}: the reused buffer disagrees with the by-value result"
            );
            last_fresh_len = fresh.zone_temperatures_c.len();
        }
        // The shared buffer's zone-temperature vector holds the LAST
        // step's values only (no history accumulates inside it).
        assert_eq!(shared.zone_temperatures_c.len(), last_fresh_len);
    }

    /// A live equipment's snapshot entry corrupted between steps (a stale
    /// key plus a wrong value under a real key) is overwritten by the next
    /// step's in-place snapshot: the entry is content-identical to a fresh
    /// snapshot of the equipment, so a between-steps mutation cannot reach
    /// the next step's actors.
    #[test]
    fn snapshot_overwrites_corrupted_live_equipment_telemetry() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = root.join("data/examples/BEopt_example_schedule.csv");
        let weather = root.join("data/examples/USA_CO_Denver.epw");
        let start_time = chrono::DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
            .expect("valid start time");
        let mut dwelling = Dwelling::from_hpxml_with_reports(
            HpxmlInputs {
                hpxml_path: &hpxml,
                schedule_path: &schedule,
                weather_path: &weather,
            },
            start_time,
            chrono::Duration::minutes(15),
            chrono::Duration::hours(2),
            None,
            Vec::new(),
            root.join("python/hares/defaults"),
        )
        .expect("build the fixture dwelling");

        dwelling.run_timestep(false).expect("first step");
        let names: Vec<String> = dwelling.equipment_id_by_name.keys().cloned().collect();
        assert!(!names.is_empty(), "fixture has equipment");

        // Corrupt one live equipment's entry: a stale key plus a wrong value
        // under a real key. Choose an unsealed, populated entry and prove
        // both writes landed, so the rebuild assertion cannot pass because
        // the fixture rejected the corruption itself.
        let (victim, corrupted_key) = names
            .iter()
            .find_map(|name| {
                let entry = &dwelling.latest_env.equipment_telemetry[name];
                if entry.is_sealed() {
                    return None;
                }
                entry
                    .keys()
                    .next()
                    .map(|key| (name.clone(), key.to_string()))
            })
            .expect("the fixture has an unsealed equipment entry with a live key");
        {
            let entry = dwelling
                .latest_env
                .equipment_telemetry
                .get_mut(&victim)
                .expect("the selected live equipment entry exists");
            entry.insert("snapshot_corruption_marker".to_string(), 42.0);
            entry.insert(corrupted_key.clone(), 999.0);
            assert_eq!(entry.get("snapshot_corruption_marker"), Some(42.0));
            assert_eq!(entry.get(&corrupted_key), Some(999.0));
        }

        dwelling.run_timestep(false).expect("step after corruption");

        // The snapshot must equal a fresh per-equipment snapshot: every live
        // equipment's map content is exactly its equipment's live telemetry
        // (keys, values, and latches, via the NaN-aware `PartialEq`).
        for name in &names {
            let entry = dwelling
                .latest_env
                .equipment_telemetry
                .get(name)
                .unwrap_or_else(|| panic!("entry for {name} missing after the step"));
            let idx = dwelling
                .equipment
                .iter()
                .position(|eq| eq.as_ref().descriptor().name == *name)
                .expect("name resolves to equipment");
            let fresh = dwelling.equipment[idx].as_ref().telemetry();
            assert_eq!(
                entry, fresh,
                "the snapshot entry for {name} is not content-identical to a fresh snapshot"
            );
            assert!(
                !entry.contains_key("snapshot_corruption_marker"),
                "a stale key survived the step in {name}'s entry"
            );
        }
    }

    // ── Foundation warnings surface through the dwelling's warning log ──

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    /// The cz4a parity fixture's config with the given HPXML source, keeping
    /// its schedule, weather, defaults and simulation settings fixed.
    fn cz4a_config(hpxml: InputSource) -> DwellingConfig {
        let root = repo_root();
        let sim_toml = r#"
start_time = "2024-02-27T00:00:00-07:00"
duration = 86400
time_res = 900

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#;
        DwellingConfig {
            hpxml,
            schedule: Some(InputSource::Path(
                root.join("tests/fixtures/parity/cz4a_ashp_hpwh/schedule.csv"),
            )),
            weather: WeatherInput::Path(
                root.join("tests/fixtures/parity/cz4a_ashp_hpwh/weather.epw"),
            ),
            defaults: DefaultsSource::directory(shipped_defaults_dir()),
            settings: DwellingSettings::new(
                SimulationConfig::from_toml(sim_toml).expect("sim config parses"),
                None,
                1,
                None,
            ),
        }
    }

    /// The fixture's `<Slabs>` container emptied: the same document minus
    /// its explicit slab, so the slab-on-grade default is missing input.
    fn cz4a_without_slabs() -> InputSource {
        let path = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
        let xml = fs::read_to_string(&path).expect("fixture readable");
        let start = xml
            .find("        <Slabs>")
            .expect("the fixture's slab container");
        let end = start + xml[start..].find("</Slabs>").expect("closing tag") + "</Slabs>".len();
        InputSource::Text(format!("{}<Slabs />{}", &xml[..start], &xml[end..]).into())
    }

    #[test]
    fn missing_foundations_group_surfaces_through_take_warnings_and_run_result() {
        let mut dwelling =
            Dwelling::from_config(cz4a_config(cz4a_without_slabs())).expect("the dwelling builds");
        assert!(
            dwelling.take_warnings().iter().any(|w| {
                w.source.as_ref() == "hpxml" && w.message.contains("no <Foundations> group")
            }),
            "the slab-on-grade default must reach take_warnings()"
        );
        let result = dwelling.simulate().expect("the run completes");
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.source.as_ref() == "hpxml"
                    && w.message.contains("no <Foundations> group")),
            "the construction-time warning must reach RunResult.warnings"
        );
    }

    #[test]
    fn explicit_slab_without_foundations_group_builds_without_a_foundation_warning() {
        // The fixture as written declares its slab explicitly: the
        // slab-on-grade default is the document's own declaration, so the
        // dwelling's warning log carries no foundation warning.
        let path = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
        let mut dwelling = Dwelling::from_config(cz4a_config(InputSource::Path(path)))
            .expect("the dwelling builds");
        assert!(
            !dwelling
                .take_warnings()
                .iter()
                .any(|w| w.message.contains("no <Foundations> group")),
            "an explicit slab is not missing input"
        );
    }

    /// An HPXML whose HVACControl carries no setpoints builds on the
    /// tier-3 default setpoints: the resolution records the defaulting as
    /// the structured warning, and the assembly's wired setpoint invariant
    /// adds nothing on top of it, because the default is a setpoint source.
    #[test]
    fn hvac_without_hpxml_setpoints_defaults_without_an_invariant_warning() {
        let path = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
        let fixture = fs::read_to_string(path).expect("fixture readable");
        let start = fixture
            .find("          <HVACControl>")
            .expect("the fixture's HVACControl element");
        let end = start
            + fixture[start..]
                .find("</HVACControl>")
                .expect("closing tag")
            + "</HVACControl>".len();
        let xml = format!("{}{}", &fixture[..start], &fixture[end..]);
        let mut dwelling = Dwelling::from_config(cz4a_config(InputSource::Text(xml.into())))
            .expect("the dwelling builds");
        let warnings = dwelling.take_warnings();
        for side in ["heating", "cooling"] {
            assert!(
                warnings.iter().any(|w| {
                    w.source.as_ref() == "schedule"
                        && w.message.contains(&format!(
                            "no {side} setpoint in the HPXML or the schedule; defaulted"
                        ))
                }),
                "the tier-3 {side} default must reach take_warnings()"
            );
        }
        assert!(
            !warnings
                .iter()
                .any(|w| w.message.contains("_setpoint_source")),
            "the tier-3 default is a setpoint source, so the wired invariant must stay silent: \
             {warnings:?}"
        );
    }

    #[test]
    fn missing_foundation_zone_invariant_surfaces_through_take_warnings_and_run_result() {
        // A named foundation with no FloorArea and no adjacent surface is a
        // genuinely empty declared zone: the parse reports it once with the
        // canonical warning, and the wired invariant defers to it instead of
        // duplicating it. Exercise both producers through the real HPXML
        // state and the real assembly.
        let path = repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml");
        let fixture = fs::read_to_string(path).expect("fixture readable");
        // The fixture's `<Enclosure><Slabs>` container is the anchor: the
        // deeper `<Slabs>` design-load figures must not take the group.
        let xml = fixture.replacen(
            "        <Slabs>",
            "        <Foundations>\n          <Foundation>\n            <FoundationType><Crawlspace /></FoundationType>\n          </Foundation>\n        </Foundations>\n        <Slabs>",
            1,
        );
        assert_ne!(xml, fixture, "the slab container anchor must match");
        let mut dwelling = Dwelling::from_config(cz4a_config(InputSource::Text(xml.into())))
            .expect("the dwelling builds");
        assert_eq!(
            dwelling
                .take_warnings()
                .iter()
                .filter(|w| {
                    w.source.as_ref() == "hpxml"
                        && w.message.contains("Crawlspace")
                        && w.message.contains("no Foundation thermal zone")
                })
                .count(),
            1,
            "the parse's canonical warning and the invariant's dedup must leave exactly one \
             foundation warning in take_warnings()"
        );
        let result = dwelling.simulate().expect("the run completes");
        assert!(
            result.warnings.iter().any(|w| {
                w.source.as_ref() == "hpxml" && w.message.contains("no Foundation thermal zone")
            }),
            "the construction-time warning must reach RunResult.warnings"
        );
    }
}
