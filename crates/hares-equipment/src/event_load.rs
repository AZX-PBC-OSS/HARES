//! Event-driven (stochastic) load equipment model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::Datelike;

use hares_physics::constants::SECONDS_PER_HOUR;
use hares_types::rng::RngStream;
use hares_types::{
    BoundaryPolicy, BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities,
    CoreFlows, CoreOutput, CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelPower, FuelType, HaresError,
    OperatingMode, PortContribution, PortDeclaration, PortSlots, ScheduleSource, Telemetry,
    TelemetryField, TelemetrySlotCache, UsageGroup, Warning, WetApplianceScheduleInfo, ZoneId,
    telemetry_keys as tk, validate_usage_multiplier,
};
use rand::RngExt;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

use crate::config::{ConfigPayload, ConfigValue, constructor_equipment_id};
use crate::gain_fractions::{GainFractions, accumulate_zone_gain};
use crate::hvac::helpers::parse_fuel_type;
use crate::load_zone::resolve_load_zone;
use crate::raw_params::{IndexCount, ParamKind, RawParam};
use crate::schedule_helpers::{
    ScheduleSourceState, capture_schedule_source_state, parse_month_multipliers, parse_usize,
    parse_zone_id, restore_schedule_source_state,
};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};
use hares_physics::zip::{PowerFactorCache, ResolvedZip, ZipLoad};

mod continuity;

/// Format version of `EventBasedLoadState` and `WetApplianceState`.
const EVENT_LOAD_CHECKPOINT_VERSION: u32 = 5;
/// ChaCha8 words consumed by one `f64` start draw.
const WORDS_PER_DRAW: u128 = 2;

const KEY_N_UNITS: &str = "n_units";
const KEY_ACTIVE_POWER_W: &str = "active_power_w";
const KEY_ACTIVE_DURATION_S: &str = "active_duration_s";
const KEY_COOLDOWN_DURATION_S: &str = "cooldown_duration_s";
const KEY_PHASE_LEN: &str = "phase_len";
const KEY_EVENT_WINDOW_SOURCE: &str = "event_window_source";
const KEY_EVENT_WINDOW_SCHEDULE_COL: &str = "event_window_schedule_col";
const KEY_EVENT_PROBABILITY_SOURCE: &str = "event_probability_source";
const KEY_EVENT_PROBABILITY_SCHEDULE_COL: &str = "event_probability_schedule_col";
const KEY_EVENT_PROBABILITY_CONSTANT: &str = "event_probability_constant";

const KEY_EVENT_POWER_W_SERIES: &str = "event_power_w_series";
const KEY_EVENT_POWER_EVENTS: &str = "event_power_events";
const KEY_EVENT_SCHEDULE_LEN: &str = "event_schedule_len";
const KEY_FUEL_TYPE: &str = "fuel_type";
const KEY_DAILY_HOT_WATER_M3: &str = "daily_hot_water_m3";
const KEY_IS_SHARED_APPLIANCE: &str = "is_shared_appliance";
const KEY_ATTACHED_WATER_HEATING_SYSTEM_ID: &str = "attached_water_heating_system_id";
const KEY_ATTACHED_HOT_WATER_DISTRIBUTION: &str = "attached_hot_water_distribution";

#[derive(Clone, Debug, PartialEq)]
struct ExtractedEvent {
    start_step: usize,
    end_step: usize,
    power_w: f64,
}

/// Extract deterministic events from a watt time series.
/// Contiguous non-zero regions become events with averaged power.
/// Mirrors OCHRE's `EventBasedLoad.extract_events()`.
fn extract_events_from_w_series(w_series: &[f64]) -> Vec<ExtractedEvent> {
    let mut events = Vec::new();
    let mut i = 0;
    while i < w_series.len() {
        if w_series[i] > 0.0 {
            let start = i;
            let mut sum = 0.0;
            let mut count = 0usize;
            while i < w_series.len() && w_series[i] > 0.0 {
                sum += w_series[i];
                count += 1;
                i += 1;
            }
            events.push(ExtractedEvent {
                start_step: start,
                end_step: i,
                power_w: sum / count as f64,
            });
        } else {
            i += 1;
        }
    }
    events
}

/// The compact flat `[start_step, end_step, power_w, ...]` triples of the
/// contiguous runs where each row's `value * max_w > 0.0`, at `factor`
/// steps per source row.
///
/// Bitwise-identical to `extract_events_from_w_series` over the series
/// that repeats each row's `value * max_w` `factor` times in order,
/// without materializing that expanded series: each source row's scaled
/// value accumulates `factor` times in order, exactly as the expanded
/// series' scan would, so a non-power-of-two `factor` (3, 5, 15) keeps the
/// expanded scan's rounding rather than folding the repeat into one
/// multiplication.
///
/// Returns `None` when `fraction_series.len() * factor` overflows `usize`;
/// the schedule resolver checks the same product with `checked_mul` and
/// fails closed before emitting the triples.
#[must_use]
pub fn extract_event_power_triples<I>(
    fraction_series: I,
    max_w: f64,
    factor: usize,
) -> Option<Vec<f64>>
where
    I: ExactSizeIterator<Item = f64>,
{
    debug_assert!(factor >= 1, "the rows' expansion is at least 1");
    fraction_series.len().checked_mul(factor)?;
    let mut triples = Vec::new();
    let mut rows = fraction_series.peekable();
    let mut row = 0usize;
    while let Some(&value) = rows.peek() {
        let scaled = value * max_w;
        // The legacy scan's predicate is `> 0.0`, so a NaN row is a
        // separator there too; the explicit NaN arm keeps that, where
        // a bare `scaled <= 0.0` would wrongly continue the run on NaN.
        if scaled.is_nan() || scaled <= 0.0 {
            rows.next();
            row += 1;
            continue;
        }
        let start_row = row;
        let mut sum = 0.0;
        while let Some(&value) = rows.peek() {
            let scaled = value * max_w;
            if scaled.is_nan() || scaled <= 0.0 {
                break;
            }
            rows.next();
            for _ in 0..factor {
                sum += scaled;
            }
            row += 1;
        }
        let start_step = start_row * factor;
        let end_step = row * factor;
        triples.push(start_step as f64);
        triples.push(end_step as f64);
        triples.push(sum / (end_step - start_step) as f64);
    }
    Some(triples)
}

/// Deterministic replay of the events extracted from a schedule W series,
/// read at the schedule row the environment publishes for the step, so a
/// run replays the events of its own calendar dates.
///
/// `PartialEq` is logical equality (the events, the series length, and the
/// event under way): two replays of the same series compare equal however
/// far their traversal cursors have advanced, so equality never depends on
/// stepping history.
#[derive(Clone, Debug, Default)]
struct EventReplay {
    events: Vec<ExtractedEvent>,
    /// Rows of the W series, which is the environment's schedule.
    schedule_len: usize,
    /// The event under way this step, by index into `events`.
    current: Option<usize>,
    /// Forward-advance cursor: the partition point `last_row` located (the
    /// first event ending after it). `events` never changes after
    /// construction, so a monotonic row slides the cursor instead of
    /// re-searching the series.
    cursor: usize,
    /// The row the cursor is the partition point of, `None` before the
    /// first `locate` (the exact-search fallback then seeds both fields).
    last_row: Option<usize>,
}

impl PartialEq for EventReplay {
    /// Logical equality: the events, the series length, and the event
    /// under way. Traversal history (cursor, last row) is excluded so two
    /// replays of the same series compare equal however differently they
    /// have been stepped.
    fn eq(&self, other: &Self) -> bool {
        self.events == other.events
            && self.schedule_len == other.schedule_len
            && self.current == other.current
    }
}

impl EventReplay {
    /// Build the replay from `event_power_w_series` when present, else from
    /// the compact event triples when both compact keys are present.
    ///
    /// Checking `event_power_w_series` first preserves caller overrides: the
    /// schedule resolver injects the compact pair (`event_power_events`,
    /// `event_schedule_len`), and an explicit `event_power_w_series` override
    /// lands alongside those keys in the merged config and must win. A present
    /// `event_power_w_series` with the wrong type fails closed rather than
    /// falling back to the compact pair.
    ///
    /// When `event_power_w_series` is absent, the compact keys enter
    /// fail-closed: a half-present pair, a non-multiple-of-three length, a
    /// wrongly typed or non-finite value, a non-integral or out-of-range step
    /// index, an empty or reversed interval, unsorted or overlapping
    /// intervals, or an interval past `event_schedule_len` is an error naming
    /// the equipment and compact key. A config with neither the legacy series
    /// nor either compact key has no replay (`is_active` false), as before.
    fn from_config(config: &EquipmentConfig) -> crate::Result<Self> {
        if let Some(legacy) = config.raw_value(KEY_EVENT_POWER_W_SERIES, ParamKind::NumberList) {
            return match legacy {
                ConfigValue::FloatArray(w_series) => Ok(Self::from_w_series(w_series)),
                _ => Err(HaresError::Equipment(format!(
                    "equipment '{}' has invalid type for '{}': must be a number list",
                    config.name, KEY_EVENT_POWER_W_SERIES
                ))),
            };
        }
        let events = config.raw_value(KEY_EVENT_POWER_EVENTS, ParamKind::NumberList);
        let schedule_len = config.raw_value(KEY_EVENT_SCHEDULE_LEN, ParamKind::Number);
        match (events, schedule_len) {
            (Some(ConfigValue::FloatArray(triples)), Some(ConfigValue::Float(schedule_len))) => {
                Self::from_compact(config, triples, *schedule_len)
            }
            (None, None) => Ok(Self::default()),
            (Some(_), None) => Err(HaresError::Equipment(format!(
                "equipment '{}' carries '{}' without '{}': the compact event keys \
                 are both or neither",
                config.name, KEY_EVENT_POWER_EVENTS, KEY_EVENT_SCHEDULE_LEN
            ))),
            (None, Some(_)) => Err(HaresError::Equipment(format!(
                "equipment '{}' carries '{}' without '{}': the compact event keys \
                 are both or neither",
                config.name, KEY_EVENT_SCHEDULE_LEN, KEY_EVENT_POWER_EVENTS
            ))),
            (Some(_), Some(_)) => Err(HaresError::Equipment(format!(
                "equipment '{}' has invalid compact key types: '{}' must be a number list \
                 and '{}' must be a number",
                config.name, KEY_EVENT_POWER_EVENTS, KEY_EVENT_SCHEDULE_LEN
            ))),
        }
    }

    /// The legacy replay: the config's W series, which enters in W (SI) and
    /// the replay holds in W (SI), scanned into events.
    fn from_w_series(w_series: &[f64]) -> Self {
        Self {
            events: extract_events_from_w_series(w_series),
            schedule_len: w_series.len(),
            current: None,
            cursor: 0,
            last_row: None,
        }
    }

    fn from_compact(
        config: &EquipmentConfig,
        triples: &[f64],
        schedule_len_raw: f64,
    ) -> crate::Result<Self> {
        let equipment = config.name.as_str();
        let schedule_len = parse_step_index(schedule_len_raw, KEY_EVENT_SCHEDULE_LEN, equipment)?;
        if !triples.len().is_multiple_of(3) {
            return Err(HaresError::Equipment(format!(
                "equipment '{equipment}' has {} compact event values in '{}', not a \
                 multiple of three",
                triples.len(),
                KEY_EVENT_POWER_EVENTS
            )));
        }
        let mut events: Vec<ExtractedEvent> = Vec::with_capacity(triples.len() / 3);
        for triple in triples.as_chunks::<3>().0 {
            let start_step = parse_step_index(triple[0], KEY_EVENT_POWER_EVENTS, equipment)?;
            let end_step = parse_step_index(triple[1], KEY_EVENT_POWER_EVENTS, equipment)?;
            let power_w = triple[2];
            if !power_w.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment}' has a non-finite event power in '{}': \
                     {power_w}",
                    KEY_EVENT_POWER_EVENTS
                )));
            }
            if start_step >= end_step {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment}' has an empty or reversed event interval \
                     [{start_step}, {end_step}) in '{}'",
                    KEY_EVENT_POWER_EVENTS
                )));
            }
            if let Some(previous) = events.last()
                && previous.end_step > start_step
            {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment}' has unsorted or overlapping event intervals \
                     in '{}': [.., {}) then [{start_step}, ..)",
                    KEY_EVENT_POWER_EVENTS, previous.end_step
                )));
            }
            if end_step > schedule_len {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment}' has an event ending at {end_step}, past the \
                     {schedule_len}-step '{}' in '{}'",
                    KEY_EVENT_SCHEDULE_LEN, KEY_EVENT_POWER_EVENTS
                )));
            }
            events.push(ExtractedEvent {
                start_step,
                end_step,
                power_w,
            });
        }
        Ok(Self {
            events,
            schedule_len,
            current: None,
            cursor: 0,
            last_row: None,
        })
    }

    fn is_active(&self) -> bool {
        !self.events.is_empty()
    }

    fn reset(&mut self) {
        self.current = None;
        self.cursor = 0;
        self.last_row = None;
    }

    /// Finds the event under way at this step's schedule row; returns
    /// whether one is.
    fn locate(&mut self, env: &EnvironmentState) -> crate::Result<bool> {
        let row = env.schedule_row.ok_or_else(|| {
            HaresError::Equipment(
                "event replay needs the schedule row, but the environment has none".into(),
            )
        })?;
        if row >= self.schedule_len {
            return Err(HaresError::Equipment(format!(
                "schedule row {row} is past the {}-row event series",
                self.schedule_len
            )));
        }
        // Steady-state stepping advances the row monotonically, so the
        // partition point only moves forward: slide the cursor from its
        // last position (O(1) across a step) instead of binary-searching
        // the whole series. A backward seek or wrapped schedule row, or
        // fresh state before the first locate, falls back to the exact
        // search and re-seeds the cursor.
        let idx = match self.last_row {
            Some(last) if row >= last => {
                while self.cursor < self.events.len() && self.events[self.cursor].end_step <= row {
                    self.cursor += 1;
                }
                self.cursor
            }
            _ => {
                let idx = self.events.partition_point(|e| e.end_step <= row);
                self.cursor = idx;
                idx
            }
        };
        self.last_row = Some(row);
        self.current = self
            .events
            .get(idx)
            .is_some_and(|e| e.start_step <= row)
            .then_some(idx);
        Ok(self.current.is_some())
    }

    /// The power of the event under way, if one is.
    fn power_w(&self) -> Option<f64> {
        self.current.map(|idx| self.events[idx].power_w)
    }

    fn expected_mean_power_w(
        &self,
        month_multipliers: Option<[f64; 12]>,
    ) -> Option<crate::ExpectedMeanPower> {
        expected_event_mean_power_w(&self.events, self.schedule_len, month_multipliers)
    }
}

/// The step index `raw` names, or an error naming the equipment and the key
/// when `raw` is not a finite, non-negative, exactly-representable integer
/// (a fractional, negative, non-finite or out-of-range value).
fn parse_step_index(raw: f64, key: &str, equipment: &str) -> crate::Result<usize> {
    // On 64-bit, `usize::MAX as f64` rounds up to 2^64, so the round-trip
    // alone would accept that first out-of-range value and saturate the cast.
    let first_past_usize = usize::MAX as f64 + 1.0;
    if !raw.is_finite() || raw < 0.0 || raw >= first_past_usize || (raw as usize) as f64 != raw {
        return Err(HaresError::Equipment(format!(
            "equipment '{equipment}' has an invalid step index in '{key}': {raw} is \
             not a finite, non-negative, exactly-representable integer"
        )));
    }
    Ok(raw as usize)
}

/// Expected mean power [W] of a deterministic event-replay load: total
/// event energy divided by the schedule length. `None` when no W series
/// was extracted (stochastic event scheduling has no static expectation).
///
/// `month_multipliers` is the runtime channel `update_outputs` applies on
/// top of every replay draw. It changes what is computable without
/// timestamps: a uniform scale (all twelve equal, including the all-zero
/// and all-identity cases) scales the series mean exactly, but a *partial*
/// scale (multipliers differing by month) makes the honest expectation
/// depend on which month each replay step falls in — unknowable from the
/// series alone — so the expectation is `None` ("not computable without
/// simulation") rather than the unscaled mean the premise aggregation
/// would use as this equipment's weight.
fn expected_event_mean_power_w(
    events: &[ExtractedEvent],
    schedule_len: usize,
    month_multipliers: Option<[f64; 12]>,
) -> Option<crate::ExpectedMeanPower> {
    if schedule_len == 0 {
        return None;
    }
    let energy_over_schedule = events
        .iter()
        .map(|e| e.power_w * (e.end_step - e.start_step) as f64)
        .sum::<f64>();
    let unscaled = energy_over_schedule / schedule_len as f64;
    let scaled = match month_multipliers {
        None => unscaled,
        Some(m) => {
            let (min, max) = m
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    (lo.min(*v), hi.max(*v))
                });
            if (max - min).abs() < 1e-12 {
                // Uniform across months: the scale applies to every replay
                // step equally, so the mean scales exactly (all-zero → 0).
                unscaled * min
            } else {
                // Partial seasonal scaling: which month each replay step
                // falls in is not derivable from the series.
                return None;
            }
        }
    };
    if scaled.is_finite() {
        Some(crate::ExpectedMeanPower::W(scaled))
    } else {
        None
    }
}

const PHASE_PREFIX: &str = "phase_";
const PHASE_POWER_SUFFIX: &str = "_power_w";
const PHASE_DURATION_SUFFIX: &str = "_duration_s";

/// The parameters both event-driven kinds read beside the ones every
/// raw-parameter load reads: when events may start, the fuel and the
/// recorded power series events are replayed from.
pub(crate) const EVENT_PARAMS: &[RawParam] = &[
    RawParam::key(KEY_EVENT_WINDOW_SOURCE, ParamKind::Text),
    RawParam::key(KEY_EVENT_WINDOW_SCHEDULE_COL, ParamKind::Number),
    RawParam::key(KEY_EVENT_PROBABILITY_SOURCE, ParamKind::Text),
    RawParam::key(KEY_EVENT_PROBABILITY_SCHEDULE_COL, ParamKind::Number),
    RawParam::key(KEY_EVENT_PROBABILITY_CONSTANT, ParamKind::Number),
    RawParam::key(KEY_FUEL_TYPE, ParamKind::Text),
    RawParam::key(KEY_EVENT_POWER_W_SERIES, ParamKind::NumberList),
    RawParam::key(KEY_EVENT_POWER_EVENTS, ParamKind::NumberList),
    RawParam::key(KEY_EVENT_SCHEDULE_LEN, ParamKind::Number),
];

const fn phase_param(suffix: &'static str, kind: ParamKind) -> RawParam {
    RawParam::indexed(PHASE_PREFIX, suffix, IndexCount::Param(KEY_PHASE_LEN), kind)
}

/// What an [`EventBasedLoad`] alone reads.
pub(crate) const EVENT_LOAD_PARAMS: &[RawParam] = &[
    RawParam::key(KEY_ACTIVE_POWER_W, ParamKind::Number),
    RawParam::key(KEY_ACTIVE_DURATION_S, ParamKind::Number),
    RawParam::key(KEY_COOLDOWN_DURATION_S, ParamKind::Number),
];

/// What a [`WetAppliance`] alone reads. The single-phase `active_*` pair is
/// its cycle when `phase_len` is absent or 0.
pub(crate) const WET_APPLIANCE_PARAMS: &[RawParam] = &[
    RawParam::key(KEY_N_UNITS, ParamKind::Number),
    RawParam::key(KEY_ACTIVE_POWER_W, ParamKind::Number),
    RawParam::key(KEY_ACTIVE_DURATION_S, ParamKind::Number),
    RawParam::key(KEY_PHASE_LEN, ParamKind::Number),
    phase_param(PHASE_POWER_SUFFIX, ParamKind::Number),
    phase_param(PHASE_DURATION_SUFFIX, ParamKind::Number),
];

/// The classes registered as [`EventBasedLoad`]s.
pub(crate) const EVENT_LOAD_CLASSES: [&str; 3] = ["EventBasedLoad", "Cooking Range", "Microwave"];

/// The classes registered as [`WetAppliance`]s.
pub(crate) const WET_APPLIANCE_CLASSES: [&str; 3] =
    ["Clothes Washer", "Dishwasher", "Clothes Dryer"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum ForcedMode {
    Idle,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum EventPhase {
    Idle,
    Active,
    Cooldown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct EventBasedLoadState {
    phase: EventPhase,
    remaining_phase_s: f64,
    load_fraction: f64,
    runtime_usage_multiplier: f64,
    forced_mode: Option<ForcedMode>,
    rng_stream: RngStream,
    rng_draws: u64,
    event_window_source_state: ScheduleSourceState,
    event_probability_source_state: ScheduleSourceState,
    delay_remaining_s: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct WetApplianceState {
    active: bool,
    phase_index: usize,
    elapsed_in_phase_s: f64,
    load_fraction: f64,
    runtime_usage_multiplier: f64,
    forced_mode: Option<ForcedMode>,
    rng_stream: RngStream,
    rng_draws: u64,
    event_window_source_state: ScheduleSourceState,
    event_probability_source_state: ScheduleSourceState,
    delay_remaining_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CyclePhase {
    power_w: f64,
    duration_s: f64,
}

/// Event-based stochastic load with an Idle -> Active -> Cooldown cycle.
pub struct EventBasedLoad {
    descriptor: EquipmentDescriptor,
    /// The declared equipment class (`Cooking Range`, `Microwave`, ...),
    /// distinct from the shared `EventBasedLoad` descriptor type.
    equipment_class: String,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    fuel_type: FuelType,

    event_window_source: ScheduleSource,
    event_probability_source: ScheduleSource,

    active_power_w: f64,
    /// The config's active power as it entered, in W (SI): the read-back
    /// reports it directly.
    configured_active_power_w: f64,
    active_duration_s: f64,
    cooldown_duration_s: f64,
    gains: GainFractions,
    month_multipliers: Option<[f64; 12]>,

    phase: EventPhase,
    remaining_phase_s: f64,
    load_fraction: f64,
    /// Runtime multiplier latched by `ControlSignal::UsageMultiplier`.
    runtime_usage_multiplier: f64,
    forced_mode: Option<ForcedMode>,
    /// Per-step absolute power override set by `PowerSetpoint`. Cleared after each step.
    power_setpoint_override: Option<f64>,
    delay_remaining_s: f64,

    /// `None` until `init` (or a checkpoint restore) supplies the stream.
    start_draws: Option<StartDraws>,

    /// Events replayed from a schedule W series; empty for stochastic starts.
    replay: EventReplay,

    /// Full ZIP model (real + reactive) resolved via
    /// [`crate::config::resolve_zip`] (governing: the real-power polynomial
    /// scales the event draw at the bus voltage). `ZipLoad::constant_power()`
    /// (the pf = 0 sentinel) when the class has no ZIP configured.
    zip: ResolvedZip,

    /// Init-time warnings not yet drained through
    /// [`Equipment::drain_warnings`].
    warnings: Vec<Warning>,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: PowerFactorCache,
    telemetry_caches: EventLoadTelemetryCaches,
    /// The unavailable-period kinds that zero this load's row, precomputed
    /// from the name and refreshed in `init` and `rename` so a re-init or
    /// rename never steps on a stale mask; see `UnavailablePeriodMask`.
    unavailable_mask: crate::UnavailablePeriodMask,
}

/// Multi-phase wet appliance cycle with stochastic starts.
pub struct WetAppliance {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    fuel_type: FuelType,

    /// Hot-water draw metadata retained for live roster reconciliation.
    schedule_info: WetApplianceScheduleInfo,

    event_window_source: ScheduleSource,
    event_probability_source: ScheduleSource,

    phases: Vec<CyclePhase>,
    n_units: f64,
    gains: GainFractions,
    month_multipliers: Option<[f64; 12]>,

    active: bool,
    phase_index: usize,
    elapsed_in_phase_s: f64,
    load_fraction: f64,
    /// Runtime multiplier latched by `ControlSignal::UsageMultiplier`.
    runtime_usage_multiplier: f64,
    forced_mode: Option<ForcedMode>,
    delay_remaining_s: f64,

    /// `None` until `init` (or a checkpoint restore) supplies the stream.
    start_draws: Option<StartDraws>,

    /// Events replayed from a schedule W series; empty for stochastic starts.
    replay: EventReplay,

    /// Full ZIP model (real + reactive) resolved via
    /// [`crate::config::resolve_zip`] (governing: the real-power polynomial
    /// scales the event draw at the bus voltage). `ZipLoad::constant_power()`
    /// (the pf = 0 sentinel) when the class has no ZIP configured.
    zip: ResolvedZip,

    /// Init-time warnings not yet drained through
    /// [`Equipment::drain_warnings`].
    warnings: Vec<Warning>,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: PowerFactorCache,
    telemetry_caches: EventLoadTelemetryCaches,
}

/// Slot caches for the event load and wet appliance per-step telemetry
/// writes, so a steady-state step resolves each dense slot without hashing
/// its key. A schema change (re-init or restore) refreshes a cache in place.
/// Both equipment types share the struct; each instance owns its own caches.
#[derive(Debug, Default)]
struct EventLoadTelemetryCaches {
    active_power_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    sensible_gain_w: TelemetrySlotCache,
    latent_gain_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
    state: TelemetrySlotCache,
    cycle_phase: TelemetrySlotCache,
}

impl EventBasedLoad {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let equipment_name = config.name.clone();
        let equipment_class = config.ochre_class.clone();
        let unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&equipment_name);
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: equipment_name,
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed("EventBasedLoad"),
            zone: parse_zone_id(&config),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::EVENT_DELAY
                | ControlCapabilities::USAGE_MULTIPLIER,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: event_load_telemetry_fields(),
            zone_type: None,
        };
        let ports = ports_for_zone(descriptor.zone);
        Self {
            descriptor,
            equipment_class,
            ports,
            telemetry: default_event_load_telemetry(),
            core_output: CoreOutput::default(),
            fuel_type: FuelType::Electric,
            event_window_source: ScheduleSource::Constant(1.0),
            event_probability_source: ScheduleSource::Constant(1.0),
            active_power_w: 0.0,
            configured_active_power_w: 0.0,
            active_duration_s: 0.0,
            cooldown_duration_s: 0.0,
            gains: GainFractions::default(),
            month_multipliers: None,
            phase: EventPhase::Idle,
            remaining_phase_s: 0.0,
            load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            forced_mode: None,
            power_setpoint_override: None,
            delay_remaining_s: 0.0,
            start_draws: config.rng_stream.map(|stream| StartDraws::at(stream, 0)),
            replay: EventReplay::default(),
            zip: ResolvedZip::governing(ZipLoad::constant_power()),
            zip_pf_cache: PowerFactorCache::new(0.0),
            warnings: Vec::new(),
            telemetry_caches: EventLoadTelemetryCaches::default(),
            unavailable_mask,
        }
    }

    fn maybe_start_event(
        &mut self,
        window_open: bool,
        probability: f64,
        dt_s: f64,
    ) -> crate::Result<()> {
        if self.phase != EventPhase::Idle || self.delay_remaining_s > 0.0 {
            return Ok(());
        }
        let should_start = match self.forced_mode {
            Some(ForcedMode::Idle) => false,
            Some(ForcedMode::Active) => true,
            None => {
                window_open
                    && require_stream(self.start_draws.as_mut(), &self.descriptor.name)?
                        .starts(probability, dt_s)
            }
        };

        if should_start {
            self.phase = EventPhase::Active;
            self.remaining_phase_s = self.active_duration_s;
        }
        Ok(())
    }

    fn apply_overrides(&mut self) {
        match self.forced_mode {
            Some(ForcedMode::Idle) => {
                self.phase = EventPhase::Idle;
                self.remaining_phase_s = 0.0;
            }
            Some(ForcedMode::Active) => {
                self.phase = EventPhase::Active;
                if self.remaining_phase_s <= 0.0 {
                    self.remaining_phase_s = self.active_duration_s;
                }
            }
            None => {}
        }
    }

    fn advance_phase_timer(&mut self, dt_s: f64) {
        if dt_s <= 0.0 || matches!(self.forced_mode, Some(ForcedMode::Active)) {
            return;
        }

        let mut remaining_dt = dt_s;
        while remaining_dt > 0.0 {
            match self.phase {
                EventPhase::Idle => break,
                EventPhase::Active => {
                    if self.remaining_phase_s > remaining_dt {
                        self.remaining_phase_s -= remaining_dt;
                        break;
                    }
                    remaining_dt -= self.remaining_phase_s.max(0.0);
                    if self.cooldown_duration_s > 0.0 {
                        self.phase = EventPhase::Cooldown;
                        self.remaining_phase_s = self.cooldown_duration_s;
                    } else {
                        self.phase = EventPhase::Idle;
                        self.remaining_phase_s = 0.0;
                    }
                }
                EventPhase::Cooldown => {
                    if self.remaining_phase_s > remaining_dt {
                        self.remaining_phase_s -= remaining_dt;
                        break;
                    }
                    remaining_dt -= self.remaining_phase_s.max(0.0);
                    self.phase = EventPhase::Idle;
                    self.remaining_phase_s = 0.0;
                }
            }
        }
    }

    /// The fraction of the step the event's dwell powers, when the step
    /// begins Active: the dwell's remaining seconds within the step, over
    /// the step length. A dwell shorter than the step powers its fraction
    /// of the step (the sub-step duty), not the whole step; a dwell longer
    /// than the step spans steps and powers each of them whole. A forced
    /// Active mode owns the whole step: the command pins the mode and the
    /// phase timer does not run under it.
    fn step_powered_fraction(&self, dt_s: f64) -> f64 {
        if self.phase != EventPhase::Active || dt_s <= 0.0 {
            return 0.0;
        }
        if matches!(self.forced_mode, Some(ForcedMode::Active)) {
            return 1.0;
        }
        self.remaining_phase_s.min(dt_s) / dt_s
    }

    fn update_outputs(
        &mut self,
        ports: &mut PortSlots,
        month_scale: f64,
        voltage_pu: f64,
        bus_energized: bool,
        powered_fraction: f64,
        availability: BusAvailability,
    ) -> std::result::Result<(), HaresError> {
        let active_now = self.phase == EventPhase::Active && bus_energized;
        // PowerSetpoint overrides the configured active_power_w for this step,
        // but only when the equipment is actually in an active event phase.
        // OCHRE gates p_setpoint on self.mode == "On". Both the configured
        // draw and the setpoint carry the step's powered fraction: the step's
        // flows are the step's averages, and a dwell holding only part of the
        // step powers that part, not the whole step.
        let active_power_w = if active_now {
            if let Some(setpoint_w) = self.power_setpoint_override.take() {
                setpoint_w * powered_fraction
            } else {
                let base_w = self.replay.power_w().unwrap_or(self.active_power_w);
                let base = base_w * self.load_fraction.max(0.0) * month_scale * powered_fraction;
                let scaled = if self.runtime_usage_multiplier == 1.0 {
                    base
                } else {
                    base * self.runtime_usage_multiplier
                };
                if !scaled.is_finite() {
                    return Err(HaresError::Simulation(format!(
                        "event load `{}` produced a non-finite electric draw: \
                         base {base_w} W x load_fraction {} x month_scale {month_scale} x \
                         powered_fraction {powered_fraction} x runtime_usage_multiplier {}",
                        self.descriptor.name, self.load_fraction, self.runtime_usage_multiplier,
                    )));
                }
                scaled
            }
        } else {
            self.power_setpoint_override = None;
            0.0
        };

        let is_fuel = self.fuel_type != FuelType::Electric;
        let fuel_consumption_w = if is_fuel { active_power_w } else { 0.0 };
        let raw_electric_w = if is_fuel { 0.0 } else { active_power_w };

        let (electric_power_w, reactive_power_var) = if raw_electric_w > 0.0 {
            // The declared deep-sag response: the draw evaluates the row's
            // real polynomial at the ACTUAL bus voltage through the
            // recorded deep-sag form; the reactive side scales with the
            // evaluated real draw.
            let real_w = raw_electric_w * self.zip.deep_sag_real_multiplier(voltage_pu);
            let reactive_var = self
                .zip
                .reactive_var_cached(&self.zip_pf_cache, real_w, voltage_pu);
            (real_w, reactive_var)
        } else {
            (0.0, 0.0)
        };

        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: serve the energized fraction and book the
        // remainder as switchover energy.
        let switchover_unserved_w = availability.unserved(electric_power_w);
        let electric_power_w = availability.served(electric_power_w);
        let reactive_power_var = availability.served(reactive_power_var);
        let fuel_consumption_w = availability.served(fuel_consumption_w);

        // Thermal gains come from all input energy regardless of fuel type.
        // Use the same W value sent to the electrical port to avoid a redundant
        // kW→W conversion at the electrical↔thermal boundary.
        let active_power_w = electric_power_w;
        let gain_source_w = active_power_w + fuel_consumption_w;
        let Some((gain, total_sensible_w)) = self.gains.checked_of(gain_source_w) else {
            return Err(HaresError::Simulation(format!(
                "event load `{}` produced a non-finite thermal gain: input {gain_source_w} W",
                self.descriptor.name,
            )));
        };

        if electric_power_w != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w,
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        if fuel_consumption_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: self.fuel_type,
                consumption_w: fuel_consumption_w,
            })?;
        }

        accumulate_zone_gain(ports, self.descriptor.zone, gain)?;

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.active_power_kw,
            tk::ACTIVE_POWER_KW,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.sensible_gain_w,
            tk::SENSIBLE_GAIN_W,
            total_sensible_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_gain_w,
            tk::LATENT_GAIN_W,
            gain.latent_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_consumption_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.state,
            tk::STATE,
            phase_ordinal(self.phase),
        );
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_power_w.max(0.0))),
                reactive_power_var: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::REACTIVE)
                    .then_some(reactive_power_var),
                fuel_w: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::FUEL)
                    .then_some(FuelPower {
                        fuel_type: self.fuel_type,
                        consumption_w: fuel_consumption_w.max(0.0),
                    }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }
}

impl Equipment for EventBasedLoad {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            Some(&self.event_window_source),
            Some(&self.event_probability_source),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            Some(&mut self.event_window_source),
            Some(&mut self.event_probability_source),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn checkpoint_version() -> u32 {
        EVENT_LOAD_CHECKPOINT_VERSION
    }

    fn reset_stochastic_state(&mut self) {
        // The construction position: idle, no delay, the start stream at
        // its first draw, the schedule sources at their seeds.
        self.phase = EventPhase::Idle;
        self.remaining_phase_s = 0.0;
        self.delay_remaining_s = 0.0;
        self.replay.reset();
        self.event_window_source.reset();
        self.event_probability_source.reset();
        if let Some(draws) = self.start_draws.as_mut() {
            draws.draws = 0;
            draws.rng = draws.stream.rng_at(0);
        }
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "active_power_w",
                self.configured_active_power_w,
                hares_types::Unit::Watt,
            ),
            hares_types::ResolvedParameter::new(
                "active_duration_s",
                self.active_duration_s,
                hares_types::Unit::Second,
            ),
        ]
    }

    fn uses_rng_stream(&self) -> bool {
        true
    }

    fn reseed(&mut self, seed: [u8; 32]) -> crate::Result<()> {
        match self.start_draws.as_mut() {
            Some(draws) => {
                // The identity nonce construction assigned is kept; the
                // dwelling's generator key is replaced and the stream
                // starts over at word position zero.
                draws.stream = RngStream {
                    seed,
                    stream: draws.stream.stream,
                };
                draws.rng = draws.stream.rng_at(0);
                draws.draws = 0;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
        self.start_draws
            .as_ref()
            .map(|draws| hares_types::rng::RngStreamState {
                seed: draws.stream.seed,
                stream: draws.stream.stream,
                word_pos: draws.rng.get_word_pos(),
            })
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        continuity::capture_event_based_load(self)
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        continuity::apply_event_based_load(self, state)
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::Appliances)
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.warnings.clear();
        let (window_source, probability_source) = parse_event_schedule_sources(config)?;
        self.event_window_source = window_source;
        self.event_probability_source = probability_source;

        // The raw key enters in W (SI); the load holds W (SI).
        self.configured_active_power_w =
            parse_non_negative(config, KEY_ACTIVE_POWER_W)?.unwrap_or(1000.0);
        self.active_power_w = self.configured_active_power_w;
        self.active_duration_s = parse_positive(config, KEY_ACTIVE_DURATION_S)?.unwrap_or(900.0);
        self.cooldown_duration_s =
            parse_non_negative(config, KEY_COOLDOWN_DURATION_S)?.unwrap_or(0.0);
        self.gains = GainFractions::from_config(config, &self.descriptor.name)?;
        self.descriptor.zone = resolve_load_zone(
            config,
            &self.descriptor.end_use,
            self.gains.gives_zone_heat(),
            env,
        )?;

        // Resolve the canonical ZIP model (sidecar -> class defaults ->
        // constant power) and validate the coefficient-sum invariants.
        warn_if_no_zip_class(config, &self.descriptor.name, &mut self.warnings);
        self.zip = crate::config::resolve_zip(config);
        self.zip_pf_cache = PowerFactorCache::new(self.zip.pf);
        crate::config::validate_zip_sums(&self.zip, &self.descriptor.name)?;
        #[cfg(feature = "observe")]
        tracing::debug!(
            equipment_type = config.ochre_class.as_str(),
            instance = %self.descriptor.name,
            zp = self.zip.zp,
            ip = self.zip.ip,
            pp = self.zip.pp,
            zq = self.zip.zq,
            iq = self.zip.iq,
            pq = self.zip.pq,
            pf = self.zip.pf,
            "resolved ZIP coefficients",
        );

        self.month_multipliers = parse_month_multipliers(config)?;

        self.fuel_type = match config.get_str(KEY_FUEL_TYPE) {
            None => FuelType::Electric,
            Some(raw) => parse_fuel_type(Some(raw))
                .ok_or_else(|| HaresError::Equipment(format!("unrecognised fuel_type: {raw}")))?,
        };
        self.descriptor.fuel = self.fuel_type;
        self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC
            | if self.zip.pf != 0.0 {
                // pf = 0.0 is the "no reactive ZIP configured" sentinel; any
                // nonzero pf (including 1.0, which yields Q = 0 exactly)
                // declares REACTIVE.
                CoreCapabilities::REACTIVE
            } else {
                CoreCapabilities::empty()
            }
            | if has_combustion_fuel(self.fuel_type) {
                CoreCapabilities::FUEL
            } else {
                CoreCapabilities::empty()
            };

        self.phase = EventPhase::Idle;
        self.remaining_phase_s = 0.0;
        self.load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.forced_mode = None;
        self.power_setpoint_override = None;
        self.delay_remaining_s = 0.0;
        self.telemetry = default_event_load_telemetry();
        self.core_output = CoreOutput::default();

        self.ports = ports_for_zone(self.descriptor.zone);
        if self.fuel_type != FuelType::Electric {
            self.ports.push(PortDeclaration::fuel());
        }
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);

        self.start_draws = Some(StartDraws::at(
            require_stream(config.rng_stream, &config.name)?,
            0,
        ));

        self.replay = EventReplay::from_config(config)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        match self.phase {
            EventPhase::Idle => OperatingMode::Off,
            EventPhase::Active => OperatingMode::On,
            EventPhase::Cooldown => OperatingMode::Off,
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.apply_overrides();

        // Grid outage (de-energized bus): no power, no gains, but time and
        // schedule state keep advancing: replayed events follow the schedule
        // row, delay_remaining_s decrements and phase timers run. Cycles that
        // fall during the outage are missed, not deferred. Islanded homes keep
        // an energized bus and are not affected. See docs/outage-behavior.md.
        // An unavailable period zeroing the load's table row (a Vacancy for
        // the occupant-driven rows, a Power Outage for the rest) zeroes the
        // step's outputs the same way, beside the column zeroing the
        // resolution applies.
        let period_zeroed = self.unavailable_mask.is_zeroed(env.unavailable_periods);
        if period_zeroed {
            tracing::debug!(
                load = %self.descriptor.name,
                "the step's unavailable periods zero the event load's table \
                 row: the load's outputs are zero for the step"
            );
        }
        let bus_energized = env.grid.bus_energized(self.electrical_bus_id()) && !period_zeroed;

        let dt_s = dt.as_secs_f64();
        if self.delay_remaining_s > 0.0 {
            self.delay_remaining_s = (self.delay_remaining_s - dt_s).max(0.0);
        }

        if self.replay.is_active() {
            if self.replay.locate(env)? {
                self.phase = EventPhase::Active;
                self.remaining_phase_s = dt_s;
            } else {
                self.phase = EventPhase::Idle;
            }
        } else {
            // Stochastic fallback (no schedule data).
            let window_open = self.event_window_source.value_at(env)? > 0.0;
            let probability = self.event_probability_source.value_at(env)?;
            self.maybe_start_event(window_open, probability, dt_s)?;
        }

        let month_scale = self
            .month_multipliers
            .map(|m| m[env.civil_time().month0() as usize])
            .unwrap_or(1.0);
        let powered_fraction = self.step_powered_fraction(dt_s);
        self.update_outputs(
            ports,
            month_scale,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
            bus_energized,
            powered_fraction,
            BusAvailability::of(&env.grid, self.electrical_bus_id()),
        )?;

        if !self.replay.is_active() {
            self.advance_phase_timer(dt_s);
        }
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        Some(self.zip)
    }

    fn expected_mean_power_w(&self) -> Option<crate::ExpectedMeanPower> {
        // Non-electric event loads draw combustion fuel rather than electric
        // power, so their expected electric draw is identically zero.
        if self.fuel_type != FuelType::Electric {
            return Some(crate::ExpectedMeanPower::W(0.0));
        }
        crate::scale_expected_mean_power(
            self.replay.expected_mean_power_w(self.month_multipliers),
            self.runtime_usage_multiplier,
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        let start_draws = require_stream(self.start_draws.as_ref(), &self.descriptor.name)?;
        try_save_versioned(
            &EventBasedLoadState {
                phase: self.phase,
                remaining_phase_s: self.remaining_phase_s,
                load_fraction: self.load_fraction,
                runtime_usage_multiplier: self.runtime_usage_multiplier,
                forced_mode: self.forced_mode,
                rng_stream: start_draws.stream,
                rng_draws: start_draws.draws,
                event_window_source_state: capture_schedule_source_state(&self.event_window_source),
                event_probability_source_state: capture_schedule_source_state(
                    &self.event_probability_source,
                ),
                delay_remaining_s: self.delay_remaining_s,
            },
            Self::checkpoint_version(),
            "EventBasedLoad",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::None,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(
            state,
            "EventBasedLoad",
            self.descriptor().id,
            |snap| {
                snap.extra_none("EventBasedLoad", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: EventBasedLoadState = load_versioned(
            state,
            Self::checkpoint_version(),
            "EventBasedLoad",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = validate_usage_multiplier(decoded.runtime_usage_multiplier)
            .map_err(|err| {
                HaresError::Equipment(format!(
                    "EventBasedLoad checkpoint has invalid runtime_usage_multiplier: {err}"
                ))
            })?;
        self.phase = decoded.phase;
        self.remaining_phase_s = decoded.remaining_phase_s;
        self.load_fraction = decoded.load_fraction;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.power_setpoint_override = None;
        self.forced_mode = decoded.forced_mode;
        self.delay_remaining_s = decoded.delay_remaining_s;
        self.start_draws = Some(StartDraws::at(decoded.rng_stream, decoded.rng_draws));

        restore_schedule_source_state(
            &mut self.event_window_source,
            &decoded.event_window_source_state,
        )?;
        restore_schedule_source_state(
            &mut self.event_probability_source,
            &decoded.event_probability_source_state,
        )?;

        self.ports = ports_for_zone(self.descriptor.zone);
        if self.fuel_type != FuelType::Electric {
            self.ports.push(PortDeclaration::fuel());
        }
        // The per-step committed power is not stored in the checkpoint
        // (it depends on the event phase, the live schedule, and the RNG
        // stream), so the restore-instant output publishes the zero-flow
        // truth — gated on the declared capabilities exactly as the
        // step's own literal gates them. `CoreOutput::default()` (all
        // fields `None`) violates the presence rules for the declared
        // ELECTRIC/REACTIVE/FUEL capabilities — the restore contract is
        // that a checkpoint restores a state `validate_core_contract`
        // accepts. The next step recomputes the committed power.
        let caps = self.descriptor.core_capabilities;
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.0)),
                reactive_power_var: caps.contains(CoreCapabilities::REACTIVE).then_some(0.0),
                fuel_w: caps.contains(CoreCapabilities::FUEL).then_some(FuelPower {
                    fuel_type: self.fuel_type,
                    consumption_w: 0.0,
                }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        // Telemetry is populated on the next step() call, not reconstructed here.
        // This avoids stale values when month_multipliers are configured.
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::LoadFraction { fraction } => {
                if !fraction.is_finite() {
                    return Err(HaresError::Control(
                        "EventBasedLoad LoadFraction must be finite".to_string(),
                    ));
                }
                self.load_fraction = fraction.max(0.0);
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                self.runtime_usage_multiplier = validate_usage_multiplier(*multiplier)?;
            }
            ControlSignal::ModeOverride { mode } => {
                self.forced_mode = Some(mode_to_forced(*mode));
            }
            ControlSignal::ModeOverrideRelease => {
                self.forced_mode = None;
            }
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "EventBasedLoad PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                let setpoint_w = *active_power_w;
                self.power_setpoint_override = Some(setpoint_w.max(0.0));
            }
            ControlSignal::EventDelay { delay_s } => {
                if self.phase == EventPhase::Active {
                    return Err(HaresError::Control(
                        "cannot delay an active event".to_string(),
                    ));
                }
                if *delay_s <= 0.0 {
                    return Err(HaresError::Control(
                        "EventDelay delay_s must be positive".to_string(),
                    ));
                }
                self.delay_remaining_s += delay_s;
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "EventBasedLoad does not handle control signal: {signal:?}"
                )));
            }
        }
        Ok(())
    }
}

fn wet_appliance_schedule_info_from_config(config: &EquipmentConfig) -> WetApplianceScheduleInfo {
    let parameter = |key: &str| match &config.payload {
        ConfigPayload::Raw { data } => data.get(key).cloned(),
        _ => None,
    };
    let number = |key: &str| match parameter(key) {
        Some(ConfigValue::Float(value)) => value,
        _ => 0.0,
    };
    let flag = |key: &str| match parameter(key) {
        Some(ConfigValue::Bool(value)) => value,
        _ => false,
    };
    WetApplianceScheduleInfo {
        daily_hot_water_m3: number(KEY_DAILY_HOT_WATER_M3),
        is_shared_appliance: flag(KEY_IS_SHARED_APPLIANCE),
        attached_water_heating_system_id: match parameter(KEY_ATTACHED_WATER_HEATING_SYSTEM_ID) {
            Some(ConfigValue::Text(value)) => Some(value),
            _ => None,
        },
        attached_hot_water_distribution: flag(KEY_ATTACHED_HOT_WATER_DISTRIBUTION),
    }
}

impl WetAppliance {
    #[must_use]
    pub fn new(config: EquipmentConfig, name: &'static str) -> Self {
        let equipment_name = config.name.clone();
        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: equipment_name,
            end_use: EndUse::OTHER,
            equipment_type: Cow::Borrowed(name),
            zone: parse_zone_id(&config),
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::EVENT_DELAY
                | ControlCapabilities::USAGE_MULTIPLIER,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: wet_appliance_telemetry_fields(),
            zone_type: None,
        };
        let ports = ports_for_zone(descriptor.zone);
        Self {
            descriptor,
            ports,
            telemetry: default_wet_appliance_telemetry(),
            core_output: CoreOutput::default(),
            fuel_type: FuelType::Electric,
            schedule_info: wet_appliance_schedule_info_from_config(&config),
            event_window_source: ScheduleSource::Constant(1.0),
            event_probability_source: ScheduleSource::Constant(1.0),
            phases: vec![CyclePhase {
                power_w: 1.0,
                duration_s: 900.0,
            }],
            n_units: 1.0,
            gains: GainFractions::default(),
            month_multipliers: None,
            active: false,
            phase_index: 0,
            elapsed_in_phase_s: 0.0,
            load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            forced_mode: None,
            delay_remaining_s: 0.0,
            start_draws: config.rng_stream.map(|stream| StartDraws::at(stream, 0)),
            replay: EventReplay::default(),
            zip: ResolvedZip::governing(ZipLoad::constant_power()),
            zip_pf_cache: PowerFactorCache::new(0.0),
            warnings: Vec::new(),
            telemetry_caches: EventLoadTelemetryCaches::default(),
        }
    }

    fn maybe_start_cycle(
        &mut self,
        window_open: bool,
        probability: f64,
        dt_s: f64,
    ) -> crate::Result<()> {
        if self.active || self.delay_remaining_s > 0.0 {
            return Ok(());
        }
        let should_start = match self.forced_mode {
            Some(ForcedMode::Idle) => false,
            Some(ForcedMode::Active) => true,
            None => {
                window_open
                    && require_stream(self.start_draws.as_mut(), &self.descriptor.name)?
                        .starts(probability, dt_s)
            }
        };

        if should_start {
            self.active = true;
            self.phase_index = 0;
            self.elapsed_in_phase_s = 0.0;
        }
        Ok(())
    }

    fn apply_overrides(&mut self) {
        match self.forced_mode {
            Some(ForcedMode::Idle) => {
                self.active = false;
                self.phase_index = 0;
                self.elapsed_in_phase_s = 0.0;
            }
            Some(ForcedMode::Active) if !self.active => {
                self.active = true;
                self.phase_index = 0;
                self.elapsed_in_phase_s = 0.0;
            }
            Some(ForcedMode::Active) => {}
            None => {}
        }
    }

    fn advance_cycle(&mut self, dt_s: f64) {
        if !self.active || dt_s <= 0.0 || matches!(self.forced_mode, Some(ForcedMode::Active)) {
            return;
        }

        let mut remaining_dt = dt_s;
        while remaining_dt > 0.0 && self.active {
            let phase = self.phases[self.phase_index];
            let remaining_phase = (phase.duration_s - self.elapsed_in_phase_s).max(0.0);
            if remaining_phase > remaining_dt {
                self.elapsed_in_phase_s += remaining_dt;
                break;
            }

            remaining_dt -= remaining_phase;
            self.phase_index += 1;
            self.elapsed_in_phase_s = 0.0;

            if self.phase_index >= self.phases.len() {
                self.active = false;
                self.phase_index = 0;
            }
        }
    }

    /// The cycle energy [W·s, per unit] the phases consume within a step of
    /// `dt_s`, starting from the current position: each phase's power times
    /// the seconds the step spends in it, across as many phases as the step
    /// reaches. A cycle longer than the step spans steps and the step
    /// carries its first `dt_s`; a cycle shorter than the step completes
    /// inside it and the step carries the whole cycle, not a whole step.
    fn cycle_energy_in_step(&self, dt_s: f64) -> f64 {
        let mut remaining_dt = dt_s.max(0.0);
        let mut energy_ws = 0.0;
        let mut index = self.phase_index;
        let mut elapsed_s = self.elapsed_in_phase_s;
        while remaining_dt > 0.0 && index < self.phases.len() {
            let phase = self.phases[index];
            let remaining_phase_s = (phase.duration_s - elapsed_s).max(0.0);
            let in_phase_s = remaining_phase_s.min(remaining_dt);
            energy_ws += phase.power_w * in_phase_s;
            remaining_dt -= in_phase_s;
            index += 1;
            elapsed_s = 0.0;
        }
        energy_ws
    }

    /// The per-unit average phase power [W] the step's flows carry: the
    /// cycle energy the step consumes over the step length. A forced Active
    /// mode owns the whole step at its pinned phase's power: the command
    /// pins the mode and the cycle timer does not run under it.
    fn step_phase_power_w(&self, dt_s: f64) -> f64 {
        if !self.active || dt_s <= 0.0 {
            return 0.0;
        }
        if matches!(self.forced_mode, Some(ForcedMode::Active)) {
            return self.phases[self.phase_index].power_w;
        }
        self.cycle_energy_in_step(dt_s) / dt_s
    }

    fn update_outputs(
        &mut self,
        ports: &mut PortSlots,
        month_scale: f64,
        voltage_pu: f64,
        bus_energized: bool,
        phase_power_w: f64,
        availability: BusAvailability,
    ) -> std::result::Result<(), HaresError> {
        let active_power_w = if self.active && bus_energized {
            // A replayed event draws its own power; a stochastic cycle draws
            // the step's average phase power times n_units.
            let base_w = self
                .replay
                .power_w()
                .unwrap_or(phase_power_w * self.n_units);
            let base = base_w * self.load_fraction.max(0.0) * month_scale;
            let scaled = if self.runtime_usage_multiplier == 1.0 {
                base
            } else {
                base * self.runtime_usage_multiplier
            };
            if !scaled.is_finite() {
                return Err(HaresError::Simulation(format!(
                    "wet appliance `{}` produced a non-finite electric draw: \
                     base {base_w} W x load_fraction {} x month_scale {month_scale} x \
                     runtime_usage_multiplier {}",
                    self.descriptor.name, self.load_fraction, self.runtime_usage_multiplier,
                )));
            }
            scaled
        } else {
            0.0
        };

        let is_fuel = self.fuel_type != FuelType::Electric;
        let fuel_consumption_w = if is_fuel { active_power_w } else { 0.0 };
        let raw_electric_w = if is_fuel { 0.0 } else { active_power_w };

        let (electric_power_w, reactive_power_var) = if raw_electric_w > 0.0 {
            // The declared deep-sag response: the draw evaluates the row's
            // real polynomial at the ACTUAL bus voltage through the
            // recorded deep-sag form; the reactive side scales with the
            // evaluated real draw.
            let real_w = raw_electric_w * self.zip.deep_sag_real_multiplier(voltage_pu);
            let reactive_var = self
                .zip
                .reactive_var_cached(&self.zip_pf_cache, real_w, voltage_pu);
            (real_w, reactive_var)
        } else {
            (0.0, 0.0)
        };

        let switchover_unserved_w = availability.unserved(electric_power_w);
        let electric_power_w = availability.served(electric_power_w);
        let reactive_power_var = availability.served(reactive_power_var);
        let fuel_consumption_w = availability.served(fuel_consumption_w);

        let active_power_w = electric_power_w;
        let gain_source_w = active_power_w + fuel_consumption_w;
        let Some((gain, total_sensible_w)) = self.gains.checked_of(gain_source_w) else {
            return Err(HaresError::Simulation(format!(
                "wet appliance `{}` produced a non-finite thermal gain: input {gain_source_w} W",
                self.descriptor.name,
            )));
        };

        if electric_power_w != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w,
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }

        if fuel_consumption_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: self.fuel_type,
                consumption_w: fuel_consumption_w,
            })?;
        }

        accumulate_zone_gain(ports, self.descriptor.zone, gain)?;

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.active_power_kw,
            tk::ACTIVE_POWER_KW,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.sensible_gain_w,
            tk::SENSIBLE_GAIN_W,
            total_sensible_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_gain_w,
            tk::LATENT_GAIN_W,
            gain.latent_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            fuel_consumption_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.cycle_phase,
            tk::CYCLE_PHASE,
            cycle_phase_ordinal(self.active, self.phase_index),
        );
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_power_w.max(0.0))),
                reactive_power_var: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::REACTIVE)
                    .then_some(reactive_power_var),
                fuel_w: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::FUEL)
                    .then_some(FuelPower {
                        fuel_type: self.fuel_type,
                        consumption_w: fuel_consumption_w.max(0.0),
                    }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }
}

impl Equipment for WetAppliance {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn wet_appliance_schedule_info(&self) -> Option<WetApplianceScheduleInfo> {
        Some(self.schedule_info.clone())
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            Some(&self.event_window_source),
            Some(&self.event_probability_source),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [
            Some(&mut self.event_window_source),
            Some(&mut self.event_probability_source),
        ];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn checkpoint_version() -> u32 {
        EVENT_LOAD_CHECKPOINT_VERSION
    }

    fn reset_stochastic_state(&mut self) {
        // The construction position: idle mid-cycle nowhere, no delay, the
        // start stream at its first draw, the schedule sources at their
        // seeds.
        self.active = false;
        self.phase_index = 0;
        self.elapsed_in_phase_s = 0.0;
        self.delay_remaining_s = 0.0;
        self.replay.reset();
        self.event_window_source.reset();
        self.event_probability_source.reset();
        if let Some(draws) = self.start_draws.as_mut() {
            draws.draws = 0;
            draws.rng = draws.stream.rng_at(0);
        }
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![hares_types::ResolvedParameter::new(
            "n_units",
            self.n_units,
            hares_types::Unit::Count,
        )]
    }

    fn uses_rng_stream(&self) -> bool {
        true
    }

    fn reseed(&mut self, seed: [u8; 32]) -> crate::Result<()> {
        match self.start_draws.as_mut() {
            Some(draws) => {
                draws.stream = RngStream {
                    seed,
                    stream: draws.stream.stream,
                };
                draws.rng = draws.stream.rng_at(0);
                draws.draws = 0;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
        self.start_draws
            .as_ref()
            .map(|draws| hares_types::rng::RngStreamState {
                seed: draws.stream.seed,
                stream: draws.stream.stream,
                word_pos: draws.rng.get_word_pos(),
            })
    }

    fn capture_continuity_state(&self) -> Option<crate::EquipmentContinuityState> {
        continuity::capture_wet_appliance(self)
    }

    fn apply_continuity_state(
        &mut self,
        state: &crate::EquipmentContinuityState,
    ) -> crate::Result<()> {
        continuity::apply_wet_appliance(self, state)
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        Some(UsageGroup::Appliances)
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.warnings.clear();
        let (window_source, probability_source) = parse_event_schedule_sources(config)?;
        self.event_window_source = window_source;
        self.event_probability_source = probability_source;
        self.phases = parse_cycle_phases(config)?;
        let schedule_info = wet_appliance_schedule_info_from_config(config);
        if !schedule_info.daily_hot_water_m3.is_finite() || schedule_info.daily_hot_water_m3 < 0.0 {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: config.name.clone(),
                key: KEY_DAILY_HOT_WATER_M3.to_string(),
                reason: "must be finite and non-negative".to_string(),
            });
        }
        self.schedule_info = schedule_info;
        self.n_units = parse_non_negative(config, KEY_N_UNITS)?.unwrap_or(1.0);
        self.gains = GainFractions::from_config(config, &self.descriptor.name)?;
        self.descriptor.zone = resolve_load_zone(
            config,
            &self.descriptor.end_use,
            self.gains.gives_zone_heat(),
            env,
        )?;

        // Resolve the canonical ZIP model (sidecar -> class defaults ->
        // constant power) and validate the coefficient-sum invariants.
        warn_if_no_zip_class(config, &self.descriptor.name, &mut self.warnings);
        self.zip = crate::config::resolve_zip(config);
        self.zip_pf_cache = PowerFactorCache::new(self.zip.pf);
        crate::config::validate_zip_sums(&self.zip, &self.descriptor.name)?;
        #[cfg(feature = "observe")]
        tracing::debug!(
            equipment_type = config.ochre_class.as_str(),
            instance = %self.descriptor.name,
            zp = self.zip.zp,
            ip = self.zip.ip,
            pp = self.zip.pp,
            zq = self.zip.zq,
            iq = self.zip.iq,
            pq = self.zip.pq,
            pf = self.zip.pf,
            "resolved ZIP coefficients",
        );

        self.month_multipliers = parse_month_multipliers(config)?;

        self.fuel_type = match config.get_str(KEY_FUEL_TYPE) {
            None => FuelType::Electric,
            Some(raw) => parse_fuel_type(Some(raw))
                .ok_or_else(|| HaresError::Equipment(format!("unrecognised fuel_type: {raw}")))?,
        };
        self.descriptor.fuel = self.fuel_type;
        self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC
            | if self.zip.pf != 0.0 {
                // pf = 0.0 is the "no reactive ZIP configured" sentinel; any
                // nonzero pf (including 1.0, which yields Q = 0 exactly)
                // declares REACTIVE.
                CoreCapabilities::REACTIVE
            } else {
                CoreCapabilities::empty()
            }
            | if has_combustion_fuel(self.fuel_type) {
                CoreCapabilities::FUEL
            } else {
                CoreCapabilities::empty()
            };

        self.ports = ports_for_zone(self.descriptor.zone);
        if self.fuel_type != FuelType::Electric {
            self.ports.push(PortDeclaration::fuel());
        }

        self.active = false;
        self.phase_index = 0;
        self.elapsed_in_phase_s = 0.0;
        self.load_fraction = 1.0;
        self.runtime_usage_multiplier = 1.0;
        self.forced_mode = None;
        self.delay_remaining_s = 0.0;
        self.telemetry = default_wet_appliance_telemetry();
        self.core_output = CoreOutput::default();

        self.start_draws = Some(StartDraws::at(
            require_stream(config.rng_stream, &config.name)?,
            0,
        ));

        self.replay = EventReplay::from_config(config)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn drain_warnings(&mut self, out: &mut Vec<Warning>) {
        out.append(&mut self.warnings);
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        if self.active {
            OperatingMode::On
        } else {
            OperatingMode::Off
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        self.apply_overrides();

        // Grid outage (de-energized bus): no power, no gains, but time and
        // schedule state keep advancing: replayed events follow the schedule
        // row, delay_remaining_s decrements and cycle phases advance. Cycles
        // that fall during the outage are missed, not deferred. Islanded homes
        // keep an energized bus and are not affected. See
        // docs/outage-behavior.md.
        let bus_energized = env.grid.bus_energized(self.electrical_bus_id());

        let dt_s = dt.as_secs_f64();
        if self.delay_remaining_s > 0.0 {
            self.delay_remaining_s = (self.delay_remaining_s - dt_s).max(0.0);
        }

        if self.replay.is_active() {
            self.active = self.replay.locate(env)?;
            if self.active {
                self.phase_index = 0;
            }
        } else {
            // Stochastic fallback.
            let window_open = self.event_window_source.value_at(env)? > 0.0;
            let probability = self.event_probability_source.value_at(env)?;
            self.maybe_start_cycle(window_open, probability, dt_s)?;
        }

        let month_scale = self
            .month_multipliers
            .map(|m| m[env.civil_time().month0() as usize])
            .unwrap_or(1.0);
        let phase_power_w = self.step_phase_power_w(dt_s);
        self.update_outputs(
            ports,
            month_scale,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
            bus_energized,
            phase_power_w,
            BusAvailability::of(&env.grid, self.electrical_bus_id()),
        )?;
        if !self.replay.is_active() {
            self.advance_cycle(dt_s);
        }
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<ResolvedZip> {
        Some(self.zip)
    }

    fn expected_mean_power_w(&self) -> Option<crate::ExpectedMeanPower> {
        // Non-electric wet appliances draw combustion fuel rather than
        // electric power, so their expected electric draw is identically zero.
        if self.fuel_type != FuelType::Electric {
            return Some(crate::ExpectedMeanPower::W(0.0));
        }
        crate::scale_expected_mean_power(
            self.replay.expected_mean_power_w(self.month_multipliers),
            self.runtime_usage_multiplier,
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        let start_draws = require_stream(self.start_draws.as_ref(), &self.descriptor.name)?;
        try_save_versioned(
            &WetApplianceState {
                active: self.active,
                phase_index: self.phase_index,
                elapsed_in_phase_s: self.elapsed_in_phase_s,
                load_fraction: self.load_fraction,
                runtime_usage_multiplier: self.runtime_usage_multiplier,
                forced_mode: self.forced_mode,
                rng_stream: start_draws.stream,
                rng_draws: start_draws.draws,
                event_window_source_state: capture_schedule_source_state(&self.event_window_source),
                event_probability_source_state: capture_schedule_source_state(
                    &self.event_probability_source,
                ),
                delay_remaining_s: self.delay_remaining_s,
            },
            Self::checkpoint_version(),
            "WetAppliance",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::None,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "WetAppliance", self.descriptor().id, |snap| {
            snap.extra_none("WetAppliance", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: WetApplianceState = load_versioned(
            state,
            Self::checkpoint_version(),
            "WetAppliance",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = validate_usage_multiplier(decoded.runtime_usage_multiplier)
            .map_err(|err| {
                HaresError::Equipment(format!(
                    "WetAppliance checkpoint has invalid runtime_usage_multiplier: {err}"
                ))
            })?;
        self.active = decoded.active;
        if decoded.phase_index >= self.phases.len() {
            return Err(HaresError::Equipment(format!(
                "checkpoint phase_index {} exceeds configured phase count {}",
                decoded.phase_index,
                self.phases.len()
            )));
        }
        self.phase_index = decoded.phase_index;
        self.elapsed_in_phase_s = decoded.elapsed_in_phase_s;
        self.load_fraction = decoded.load_fraction;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.forced_mode = decoded.forced_mode;
        self.delay_remaining_s = decoded.delay_remaining_s;

        self.ports = ports_for_zone(self.descriptor.zone);
        if self.fuel_type != FuelType::Electric {
            self.ports.push(PortDeclaration::fuel());
        }

        self.start_draws = Some(StartDraws::at(decoded.rng_stream, decoded.rng_draws));
        restore_schedule_source_state(
            &mut self.event_window_source,
            &decoded.event_window_source_state,
        )?;
        restore_schedule_source_state(
            &mut self.event_probability_source,
            &decoded.event_probability_source_state,
        )?;
        // The per-step committed power is not stored in the checkpoint (it
        // depends on the event phase, the live schedule, and the RNG
        // stream), so the restore-instant output publishes the zero-flow
        // truth. `CoreOutput::default()` (all fields `None`) violates the
        // presence rule for the declared ELECTRIC capability — the restore
        // contract is that a checkpoint restores a state
        // `validate_core_contract` accepts. The next step recomputes the
        // committed power.
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.0)),
                reactive_power_var: None,
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };

        // Telemetry is populated on the next step() call, not reconstructed here.
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::LoadFraction { fraction } => {
                if !fraction.is_finite() {
                    return Err(HaresError::Control(
                        "WetAppliance LoadFraction must be finite".to_string(),
                    ));
                }
                self.load_fraction = fraction.max(0.0);
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                self.runtime_usage_multiplier = validate_usage_multiplier(*multiplier)?;
            }
            ControlSignal::ModeOverride { mode } => {
                self.forced_mode = Some(mode_to_forced(*mode));
            }
            ControlSignal::ModeOverrideRelease => {
                self.forced_mode = None;
            }
            ControlSignal::EventDelay { delay_s } => {
                if self.active {
                    return Err(HaresError::Control(
                        "cannot delay an active event".to_string(),
                    ));
                }
                if *delay_s <= 0.0 {
                    return Err(HaresError::Control(
                        "EventDelay delay_s must be positive".to_string(),
                    ));
                }
                self.delay_remaining_s += delay_s;
            }
            _ => {
                return Err(HaresError::Control(format!(
                    "WetAppliance does not handle control signal: {signal:?}"
                )));
            }
        }
        Ok(())
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    for class in EVENT_LOAD_CLASSES {
        registry.register(
            class,
            Box::new(|config| Box::new(EventBasedLoad::new(config))),
        );
    }
    for class in WET_APPLIANCE_CLASSES {
        registry.register(
            class,
            Box::new(move |config| Box::new(WetAppliance::new(config, class))),
        );
    }
}

/// Convert a 1440-minute OCHRE-style daily start-probability vector (`pdf_*.csv`)
/// into a timestep-aligned event-window/probability schedule.
///
/// Mapping contract:
/// - `minute_pdf[i]` is interpreted as the probability mass for minute `i`.
/// - For each simulation step, probabilities in that step window are summed and
///   clamped to `[0, 1]`.
/// - `event_window[k]` is `1.0` when the step probability is non-zero, else `0.0`.
/// - `event_probability[k]` is the summed/clamped probability for that step.
///
/// This function is intended for ingestion layers that flatten OCHRE schedule
/// inputs into `EquipmentConfig` keys.
pub fn map_ochre_pdf_to_cycle_schedule(
    minute_pdf: &[f64],
    timestep_minutes: usize,
) -> Result<(Vec<f64>, Vec<f64>), HaresError> {
    if minute_pdf.len() != 1_440 {
        return Err(HaresError::Equipment(format!(
            "OCHRE daily PDF must contain 1440 entries, got {}",
            minute_pdf.len()
        )));
    }
    if timestep_minutes == 0 {
        return Err(HaresError::Equipment(
            "timestep_minutes must be > 0".to_string(),
        ));
    }

    let mut window = Vec::new();
    let mut probability = Vec::new();

    let mut start = 0;
    while start < 1_440 {
        let end = (start + timestep_minutes).min(1_440);
        let p_sum = minute_pdf[start..end]
            .iter()
            .copied()
            .sum::<f64>()
            .clamp(0.0, 1.0);
        probability.push(p_sum);
        window.push(if p_sum > 0.0 { 1.0 } else { 0.0 });
        start = end;
    }

    Ok((window, probability))
}

fn parse_event_schedule_sources(
    config: &EquipmentConfig,
) -> crate::Result<(ScheduleSource, ScheduleSource)> {
    let window_source = if let Some(col_idx) = parse_usize(config, KEY_EVENT_WINDOW_SCHEDULE_COL)? {
        ScheduleSource::ColumnRef {
            col_idx,
            boundary: BoundaryPolicy::Wrap,
        }
    } else {
        let source = config.get_str(KEY_EVENT_WINDOW_SOURCE).ok_or_else(|| {
            HaresError::Equipment(format!(
                "missing required key `{KEY_EVENT_WINDOW_SCHEDULE_COL}` or `{KEY_EVENT_WINDOW_SOURCE}`"
            ))
        })?;
        match source.to_ascii_lowercase().as_str() {
            "constant" => ScheduleSource::Constant(1.0),
            other => {
                return Err(HaresError::Equipment(format!(
                    "unsupported {KEY_EVENT_WINDOW_SOURCE} value `{other}` (expected `constant`)"
                )));
            }
        }
    };

    let probability_source = parse_event_probability_source(config)?.unwrap_or_else(|| {
        // Default: use the same CSV column as event window if present; otherwise
        // flat schedules are deterministic starts while window is open.
        match &window_source {
            ScheduleSource::ColumnRef { col_idx, .. } => ScheduleSource::ColumnRef {
                col_idx: *col_idx,
                boundary: BoundaryPolicy::Wrap,
            },
            _ => ScheduleSource::Constant(1.0),
        }
    });

    Ok((window_source, probability_source))
}

fn parse_event_probability_source(
    config: &EquipmentConfig,
) -> crate::Result<Option<ScheduleSource>> {
    if let Some(col_idx) = parse_usize(config, KEY_EVENT_PROBABILITY_SCHEDULE_COL)? {
        return Ok(Some(ScheduleSource::ColumnRef {
            col_idx,
            boundary: BoundaryPolicy::Wrap,
        }));
    }

    let Some(source) = config.get_str(KEY_EVENT_PROBABILITY_SOURCE) else {
        return Ok(None);
    };
    let source = source.to_ascii_lowercase();
    match source.as_str() {
        "constant" => Ok(Some(ScheduleSource::Constant(
            config
                .get_f64(KEY_EVENT_PROBABILITY_CONSTANT)
                .unwrap_or(1.0),
        ))),
        "column" => {
            let Some(col_idx) = parse_usize(config, KEY_EVENT_PROBABILITY_SCHEDULE_COL)? else {
                return Err(HaresError::Equipment(format!(
                    "missing required key `{KEY_EVENT_PROBABILITY_SCHEDULE_COL}` for column event probability schedule"
                )));
            };
            Ok(Some(ScheduleSource::ColumnRef {
                col_idx,
                boundary: BoundaryPolicy::Wrap,
            }))
        }
        _ => Err(HaresError::Equipment(format!(
            "unsupported {KEY_EVENT_PROBABILITY_SOURCE} value `{source}` (expected `column` or `constant`)"
        ))),
    }
}

fn parse_cycle_phases(config: &EquipmentConfig) -> crate::Result<Vec<CyclePhase>> {
    let count = parse_usize(config, KEY_PHASE_LEN)?.unwrap_or(0);
    if count == 0 {
        // The raw key enters in W (SI); the phase holds W (SI).
        let power_w = parse_non_negative(config, KEY_ACTIVE_POWER_W)?.unwrap_or(1000.0);
        return Ok(vec![CyclePhase {
            power_w,
            duration_s: parse_positive(config, KEY_ACTIVE_DURATION_S)?.unwrap_or(900.0),
        }]);
    }

    let mut phases = Vec::with_capacity(count);
    for idx in 0..count {
        let power_key = format!("{PHASE_PREFIX}{idx}{PHASE_POWER_SUFFIX}");
        let duration_key = format!("{PHASE_PREFIX}{idx}{PHASE_DURATION_SUFFIX}");

        // The raw key enters in W (SI); the phase holds W (SI).
        let power_w = config.get_f64(&power_key).ok_or_else(|| {
            HaresError::Equipment(format!(
                "missing wet appliance phase power at index {idx} (key '{power_key}')"
            ))
        })?;
        let duration_s = config.get_f64(&duration_key).ok_or_else(|| {
            HaresError::Equipment(format!(
                "missing wet appliance phase duration at index {idx} (key '{duration_key}')"
            ))
        })?;

        if !power_w.is_finite() || power_w < 0.0 {
            return Err(HaresError::Equipment(format!(
                "wet appliance phase power at index {idx} must be finite and >= 0"
            )));
        }
        if !duration_s.is_finite() || duration_s <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "wet appliance phase duration at index {idx} must be finite and > 0"
            )));
        }

        phases.push(CyclePhase {
            power_w,
            duration_s,
        });
    }

    Ok(phases)
}

fn parse_non_negative(config: &EquipmentConfig, key: &str) -> crate::Result<Option<f64>> {
    let Some(value) = config.get_f64(key) else {
        return Ok(None);
    };
    if !value.is_finite() || value < 0.0 {
        return Err(HaresError::Equipment(format!(
            "{key} must be finite and >= 0, got {value}"
        )));
    }
    Ok(Some(value))
}

fn parse_positive(config: &EquipmentConfig, key: &str) -> crate::Result<Option<f64>> {
    let Some(value) = config.get_f64(key) else {
        return Ok(None);
    };
    if !value.is_finite() || value <= 0.0 {
        return Err(HaresError::Equipment(format!(
            "{key} must be finite and > 0, got {value}"
        )));
    }
    Ok(Some(value))
}

/// An event load's random stream and the start draws taken from it.
///
/// The start probability the draws read is the probability of starting
/// within one hour of open window (the probability's declared basis): the
/// per-step chance is derived from it and the step length, so the same
/// hourly rate holds for any step of an hour or less.
#[derive(Clone, Debug)]
struct StartDraws {
    stream: RngStream,
    draws: u64,
    rng: ChaCha8Rng,
}

impl StartDraws {
    fn at(stream: RngStream, draws: u64) -> Self {
        Self {
            stream,
            draws,
            rng: stream.rng_at(u128::from(draws) * WORDS_PER_DRAW),
        }
    }

    /// Whether an idle load starts: certain at a probability outside
    /// (0, 1), otherwise one draw against the step's chance. The
    /// probability is the per-hour basis (the value configured through
    /// the probability source, a constant or a schedule column, is the
    /// chance of starting within one hour of open window); the step's
    /// chance is `1 - (1 - p)^(dt / SECONDS_PER_HOUR)`, the per-hour
    /// probability compounded over the step, so the same hourly rate
    /// holds for any step of an hour or less: the hourly probability of
    /// at least one start is exact there, while the start count runs a
    /// few percent high (starts can coincide within an hour, about 102
    /// percent of the hourly rate's count at 900 s) and, for supra-hourly
    /// steps, low (a step longer than the hour starts at most once,
    /// about 88 percent at 6 h). The zero and one
    /// endpoints are exact at every resolution (never start, always
    /// start). A step draws once whatever its length.
    fn starts(&mut self, probability: f64, dt_s: f64) -> bool {
        let p_hour = probability.clamp(0.0, 1.0);
        if p_hour <= 0.0 {
            return false;
        }
        if p_hour >= 1.0 {
            return true;
        }
        let p_step = 1.0 - libm::pow(1.0 - p_hour, dt_s / SECONDS_PER_HOUR);
        self.draws = self.draws.saturating_add(1);
        self.rng.random::<f64>() < p_step
    }
}

/// The dwelling assigns each event load its stream; a load built outside a
/// dwelling must be given one through `EquipmentConfig::rng_stream`.
fn require_stream<T>(stream: Option<T>, name: &str) -> crate::Result<T> {
    stream.ok_or_else(|| {
        HaresError::Equipment(format!(
            "event load '{name}' has no random stream: set EquipmentConfig::rng_stream \
             when building it outside a dwelling"
        ))
    })
}

/// Reports one event load whose class supplies no ZIP coefficients and that
/// carries no explicit sidecar, so the constant-power (zero reactive power)
/// fallback is not a silent default. The equipment's own name is the
/// warning's source.
fn warn_if_no_zip_class(
    config: &EquipmentConfig,
    equipment_name: &str,
    warnings: &mut Vec<Warning>,
) {
    let class_name = config.ochre_class.as_str();
    if config.zip.is_some() || hares_physics::zip::zip_defaults_for_class(class_name).is_some() {
        return;
    }
    let message = format!(
        "no type-specific ZIP coefficients for class '{class_name}'; \
         using constant power with zero reactive power"
    );
    tracing::warn!(
        equipment_type = class_name,
        instance = equipment_name,
        "no type-specific ZIP coefficients; reactive power will be zero",
    );
    warnings.push(Warning::new(equipment_name, message));
}

fn mode_to_forced(mode: OperatingMode) -> ForcedMode {
    match mode {
        OperatingMode::Off => ForcedMode::Idle,
        _ => ForcedMode::Active,
    }
}

fn phase_ordinal(phase: EventPhase) -> f64 {
    match phase {
        EventPhase::Idle => 0.0,
        EventPhase::Active => 1.0,
        EventPhase::Cooldown => 2.0,
    }
}

fn cycle_phase_ordinal(active: bool, phase_index: usize) -> f64 {
    if active {
        (phase_index + 1) as f64
    } else {
        0.0
    }
}

fn has_combustion_fuel(fuel: FuelType) -> bool {
    !matches!(fuel, FuelType::Electric | FuelType::None)
}

fn ports_for_zone(zone: Option<ZoneId>) -> Vec<PortDeclaration> {
    let mut ports = vec![PortDeclaration::electrical()];
    if let Some(zone) = zone {
        ports.push(PortDeclaration::thermal(zone));
    }
    ports
}

fn default_event_load_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(6);
    telemetry.insert(tk::ACTIVE_POWER_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::LATENT_GAIN_W, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::STATE, 0.0);
    telemetry
}

fn default_wet_appliance_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(8);
    telemetry.insert(tk::ACTIVE_POWER_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::LATENT_GAIN_W, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry.insert(tk::CYCLE_PHASE, 0.0);
    telemetry
}

fn event_load_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ACTIVE_POWER_KW, "Active electrical power draw"),
        TelemetryField::power_kvar(tk::REACTIVE_POWER_KVAR, "Reactive power draw"),
        TelemetryField::power_w(
            tk::SENSIBLE_GAIN_W,
            "Sensible thermal gain to assigned zone",
        ),
        TelemetryField::power_w(tk::LATENT_GAIN_W, "Latent thermal gain to assigned zone"),
        TelemetryField::power_w(
            tk::FUEL_INPUT_W,
            "Gas fuel consumption rate converted to watts",
        ),
        TelemetryField::code_code(
            tk::STATE,
            &["Idle", "Active", "Cooldown"],
            "State machine phase (0=Idle,1=Active,2=Cooldown)",
        ),
    ]
}

fn wet_appliance_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ACTIVE_POWER_KW, "Active electrical power draw"),
        TelemetryField::power_kvar(tk::REACTIVE_POWER_KVAR, "Reactive power draw"),
        TelemetryField::power_w(
            tk::SENSIBLE_GAIN_W,
            "Sensible thermal gain to assigned zone",
        ),
        TelemetryField::power_w(tk::LATENT_GAIN_W, "Latent thermal gain to assigned zone"),
        TelemetryField::power_w(
            tk::FUEL_INPUT_W,
            "Gas fuel consumption rate converted to watts",
        ),
        TelemetryField::code_code(
            tk::CYCLE_PHASE,
            &["Idle"],
            "Cycle phase (0=Idle,1..N=phase index + 1)",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        ControlSignal, CoreCapabilities, DomainUpdate, EnvironmentState, ExecutionStage, FuelType,
        GridState, PortSlots, PortType, SCHEDULE_DOMAIN_ID, Warning, WeatherState, ZoneId,
        ZoneState, telemetry_keys as tk,
    };

    use super::{
        EventBasedLoad, EventReplay, ExtractedEvent, KEY_EVENT_POWER_W_SERIES, ResolvedZip,
        RngStream, WetAppliance, ZipLoad, map_ochre_pdf_to_cycle_schedule,
    };
    use hares_types::rng::dwelling_seed;

    use crate::{Equipment, EquipmentConfig, EquipmentRegistry};

    fn base_env() -> EnvironmentState {
        let mut env = EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                ..Default::default()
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
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: ChronoDuration::minutes(1),
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(vec![0.0, 0.0]),
            interzone_exchanges: Vec::new(),
        });
        env
    }

    /// A raw config carrying the stream a dwelling would assign `name`.
    fn raw_config(
        name: String,
        class_name: String,
        raw: HashMap<String, crate::config::ConfigValue>,
    ) -> EquipmentConfig {
        let stream = RngStream::event_load(dwelling_seed(1234, 7), &name);
        EquipmentConfig::raw(name, class_name, raw).with_rng_stream(stream)
    }

    fn event_config(name: &str, class_name: &str) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1500.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 60.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.4.into());
        raw.insert("latent_gain_fraction".to_string(), 0.1.into());
        raw_config(name.to_string(), class_name.to_string(), raw)
    }

    fn wet_config(name: &str, class_name: &str, n_units: f64) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 2.0.into());
        raw.insert("phase_0_power_w".to_string(), 500.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("phase_1_power_w".to_string(), 1200.0.into());
        raw.insert("phase_1_duration_s".to_string(), 120.0.into());
        raw.insert("n_units".to_string(), n_units.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.2.into());
        raw.insert("latent_gain_fraction".to_string(), 0.05.into());
        raw_config(name.to_string(), class_name.to_string(), raw)
    }

    /// An event load carrying the clothes washer's voltage-dependent ZIP
    /// row (power factor 0.65), so its real and reactive draws move with
    /// the bus voltage.
    fn event_config_with_washer_zip(name: &str) -> EquipmentConfig {
        let mut config = event_config(name, "EventBasedLoad");
        config.zip = hares_physics::zip::zip_defaults_for_class("Clothes Washer");
        config
    }

    fn set_schedule_payload(env: &mut EnvironmentState, values: Vec<f64>) {
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(values),
            interzone_exchanges: Vec::new(),
        });
    }

    #[test]
    fn event_loads_relocate_schedule_column_references() {
        let event_config = event_config("event", "EventBasedLoad");
        let mut event = EventBasedLoad::new(event_config.clone());
        event.init(&event_config, &base_env()).unwrap();
        let wet_config = wet_config("washer", "Clothes Washer", 1.0);
        let mut wet = WetAppliance::new(wet_config.clone(), "Clothes Washer");
        wet.init(&wet_config, &base_env()).unwrap();

        for equipment in [
            &mut event as &mut dyn Equipment,
            &mut wet as &mut dyn Equipment,
        ] {
            let remaps = [
                hares_types::ScheduleColumnRemap { from: 0, to: 2 },
                hares_types::ScheduleColumnRemap { from: 1, to: 3 },
            ];
            assert!(equipment.remap_schedule_columns(&remaps).unwrap());
            assert_eq!(equipment.schedule_column_indices(), vec![2, 3]);

            let missing = [hares_types::ScheduleColumnRemap { from: 0, to: 4 }];
            assert!(!equipment.remap_schedule_columns(&missing).unwrap());
            assert_eq!(equipment.schedule_column_indices(), vec![2, 3]);
        }
    }

    #[test]
    fn load_fraction_rejects_out_of_domain_on_unchecked_path() {
        use hares_types::ControlSignal;

        // Both arms guard finiteness but then clamp only at zero
        // (`fraction.max(0.0)`): a fraction above 1 is stored raw and
        // scales the event's power directly, while a negative fraction is
        // silently resolved to 0.0. The central validator rejects both on
        // the checked path; the arms must not silently rewrite them.
        let mut cfg = event_config("event", "EventBasedLoad");
        let mut e = EventBasedLoad::new(cfg.clone());
        e.init(&cfg, &base_env()).unwrap();
        for bad in [5.0, -0.5] {
            let err = e
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }

        cfg = wet_config("washer", "Clothes Washer", 1.0);
        let mut w = WetAppliance::new(cfg.clone(), "Clothes Washer");
        w.init(&cfg, &base_env()).unwrap();
        for bad in [5.0, -0.5] {
            let err = w
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn descriptors_are_independent_stage() {
        let e = EventBasedLoad::new(event_config("event", "EventBasedLoad"));
        assert_eq!(e.descriptor().stage, ExecutionStage::Independent);

        let w = WetAppliance::new(
            wet_config("washer", "Clothes Washer", 1.0),
            "Clothes Washer",
        );
        assert_eq!(w.descriptor().stage, ExecutionStage::Independent);
    }

    #[test]
    fn event_triggers_within_one_timestep_window() {
        let mut env = base_env();
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(slots.electrical.load_power_w, 0.0);

        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!((slots.electrical.load_power_w - 1500.0).abs() < 1e-6);
    }

    /// The start probability is the probability of starting within an hour
    /// of open window, so the same hourly rate holds at 3600 s and 900 s
    /// steps, both within the hour (the hourly probability of at least
    /// one start is exact there; the 900 s count runs about 2 percent
    /// high, since starts can coincide within an hour - far inside the
    /// test's tolerance). (Per-step application made the event
    /// rate scale with the resolution: four times the steps, four times
    /// the events.) The event is short against both step sizes, so every
    /// step is idle and open when it begins, one draw decides it, and the
    /// steps that start an event are exactly the steps whose power is on.
    #[test]
    fn the_start_probability_is_per_hour_across_resolutions() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_source".to_string(), "constant".into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 0.05.into());
            raw.insert("active_power_w".to_string(), 1500.0.into());
            raw.insert("active_duration_s".to_string(), 60.0.into());
            raw.insert("cooldown_duration_s".to_string(), 0.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw.insert("latent_gain_fraction".to_string(), 0.0.into());
            raw_config("rate".to_string(), "EventBasedLoad".to_string(), raw)
        };
        let hours = 2000_u64;
        let starts_at = |dt_s: u64| {
            let mut env = base_env();
            set_schedule_payload(&mut env, vec![1.0]);
            let mut eq = EventBasedLoad::new(config.clone());
            eq.init(&config, &env).unwrap();
            let mut slots = PortSlots::from_declarations(eq.ports());
            let mut starts = 0_u64;
            for _ in 0..(hours * 3600 / dt_s) {
                eq.step(&env, Duration::from_secs(dt_s), &mut slots)
                    .expect("the step runs");
                if slots.electrical.load_power_w > 0.0 {
                    starts += 1;
                }
                env.current_time += ChronoDuration::seconds(dt_s as i64);
                slots.zero();
            }
            starts
        };

        let at_3600 = starts_at(3600);
        let at_900 = starts_at(900);
        // 2000 hours at a 0.05 hourly rate: 100 expected starts each, the
        // two counts within a few sigma of the binomial spread. Per-step
        // application starts the 900 s run about four times as often.
        assert!(
            at_3600.abs_diff(at_900) <= 60,
            "the same config starts at the same hourly rate at 900 s and 3600 s, \
             got {at_900} starts at 900 s against {at_3600} at 3600 s"
        );
        assert!(
            (50..=150).contains(&at_3600),
            "the 3600 s run starts at about the configured hourly rate, got {at_3600}"
        );
    }

    /// A dwell shorter than the step powers its fraction of the step, not
    /// the whole step: the step's flows are the step's averages, so a 30 s
    /// dwell inside a 900 s step carries 1000 W x 30/900 = 33 1/3 W and the
    /// step's energy 33 1/3 W x 900 s = 30 000 W·s is exactly the dwell's
    /// 30 s x 1000 W. All-or-nothing step occupancy would carry 1000 W for
    /// the whole step, thirty times the dwell's energy.
    #[test]
    fn a_dwell_shorter_than_the_step_powers_its_fraction() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 1.0.into());
            raw.insert("active_power_w".to_string(), 1000.0.into());
            raw.insert("active_duration_s".to_string(), 30.0.into());
            raw.insert("cooldown_duration_s".to_string(), 0.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config("duty".to_string(), "EventBasedLoad".to_string(), raw)
        };
        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        // The window opens for the first step only, so the second step shows
        // the state after the dwell exhausts inside the first one.
        set_schedule_payload(&mut env, vec![1.0]);
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(900);
        set_schedule_payload(&mut env, vec![0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let second = slots.electrical.load_power_w;

        let expected = 1000.0 * 30.0 / 900.0;
        assert!(
            (first - expected).abs() < 1e-9,
            "the 30 s dwell in a 900 s step must carry its 1/30 duty \
             ({expected} W), got {first} W"
        );
        assert_eq!(second, 0.0, "the dwell exhausts inside the first step");
    }

    /// A dwell longer than the step spans steps at full power and its tail
    /// step carries the remaining fraction: a 90 s dwell at 60 s steps
    /// powers the first step whole (1000 W), the second at 30/60 duty
    /// (500 W), and the energy 60 s x 1000 W + 30 s x 1000 W is exactly the
    /// dwell's 90 s x 1000 W.
    #[test]
    fn a_dwell_spanning_steps_carries_its_tail_fraction() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 1.0.into());
            raw.insert("active_power_w".to_string(), 1000.0.into());
            raw.insert("active_duration_s".to_string(), 90.0.into());
            raw.insert("cooldown_duration_s".to_string(), 0.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config("span".to_string(), "EventBasedLoad".to_string(), raw)
        };
        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(60);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let second = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(60);
        set_schedule_payload(&mut env, vec![0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let third = slots.electrical.load_power_w;

        assert_eq!(first, 1000.0, "the spanning dwell's full step");
        assert!(
            (second - 500.0).abs() < 1e-9,
            "the tail step carries the remaining 30 s of 60 s (500 W), got {second} W"
        );
        assert_eq!(third, 0.0, "the dwell exhausts in the tail step");
    }

    /// A wet appliance's cycle shorter than the step blends its phases into
    /// the step's average: (500 W, 60 s) then (1200 W, 120 s) inside a
    /// 3600 s step carries (500x60 + 1200x120)/3600 = 48 1/3 W, whose
    /// energy over the step is exactly the cycle's 174 000 W·s.
    /// All-or-nothing occupancy would carry the first phase's 500 W for the
    /// whole step, over ten times the cycle's energy.
    #[test]
    fn a_cycle_shorter_than_the_step_blends_its_phases() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 1.0.into());
            raw.insert("phase_len".to_string(), 2.0.into());
            raw.insert("phase_0_power_w".to_string(), 500.0.into());
            raw.insert("phase_0_duration_s".to_string(), 60.0.into());
            raw.insert("phase_1_power_w".to_string(), 1200.0.into());
            raw.insert("phase_1_duration_s".to_string(), 120.0.into());
            raw.insert("n_units".to_string(), 1.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config("blend".to_string(), "Clothes Washer".to_string(), raw)
        };
        let mut env = base_env();
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        set_schedule_payload(&mut env, vec![1.0]);
        eq.step(&env, Duration::from_secs(3600), &mut slots)
            .unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(3600);
        set_schedule_payload(&mut env, vec![0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(3600), &mut slots)
            .unwrap();
        let second = slots.electrical.load_power_w;

        let expected = (500.0 * 60.0 + 1200.0 * 120.0) / 3600.0;
        assert!(
            (first - expected).abs() < 1e-9,
            "the 180 s cycle in a 3600 s step must carry its blended average \
             ({expected} W), got {first} W"
        );
        assert_eq!(second, 0.0, "the cycle completes inside the first step");
    }

    /// A cycle crossing a phase boundary mid-step carries each phase's
    /// seconds within the step and no more: (500 W, 60 s) then (1200 W,
    /// 120 s) inside 100 s steps carries 500x60 + 1200x40 over the first
    /// step (780 W) and 1200x80 over the second (960 W), whose energies
    /// 78 000 W·s + 96 000 W·s are exactly the cycle's 174 000 W·s.
    /// Billing a whole phase at the boundary would double count or lose
    /// the split.
    #[test]
    fn a_cycle_crossing_a_step_boundary_splits_its_phases() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 1.0.into());
            raw.insert("phase_len".to_string(), 2.0.into());
            raw.insert("phase_0_power_w".to_string(), 500.0.into());
            raw.insert("phase_0_duration_s".to_string(), 60.0.into());
            raw.insert("phase_1_power_w".to_string(), 1200.0.into());
            raw.insert("phase_1_duration_s".to_string(), 120.0.into());
            raw.insert("n_units".to_string(), 1.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config("split".to_string(), "Clothes Washer".to_string(), raw)
        };
        let mut env = base_env();
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        set_schedule_payload(&mut env, vec![1.0]);
        eq.step(&env, Duration::from_secs(100), &mut slots).unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(100);
        set_schedule_payload(&mut env, vec![0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(100), &mut slots).unwrap();
        let second = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(100);
        slots.zero();
        eq.step(&env, Duration::from_secs(100), &mut slots).unwrap();
        let third = slots.electrical.load_power_w;

        let expected_first = (500.0 * 60.0 + 1200.0 * 40.0) / 100.0;
        let expected_second = 1200.0 * 80.0 / 100.0;
        assert!(
            (first - expected_first).abs() < 1e-9,
            "the boundary step carries 60 s at 500 W and 40 s at 1200 W \
             ({expected_first} W), got {first} W"
        );
        assert!(
            (second - expected_second).abs() < 1e-9,
            "the tail step carries the remaining 80 s at 1200 W \
             ({expected_second} W), got {second} W"
        );
        assert_eq!(third, 0.0, "the cycle completes in the second step");
    }

    /// A forced Active mode owns the whole step: the command pins the mode
    /// and the phase timer does not run, so a 30 s dwell under a 900 s step
    /// draws its full rated 1000 W, not the dwell's 1/30 step average.
    #[test]
    fn a_forced_active_event_draws_the_whole_step() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 0.0.into());
            raw.insert("active_power_w".to_string(), 1000.0.into());
            raw.insert("active_duration_s".to_string(), 30.0.into());
            raw.insert("cooldown_duration_s".to_string(), 0.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config("forced".to_string(), "EventBasedLoad".to_string(), raw)
        };
        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        // The window stays closed: only the command can run the load.
        set_schedule_payload(&mut env, vec![0.0]);
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(900);
        slots.zero();
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let second = slots.electrical.load_power_w;

        assert_eq!(first, 1000.0, "the forced event's whole-step draw");
        assert_eq!(second, 1000.0, "the forced mode keeps the whole step");
    }

    /// A forced Active wet appliance owns the whole step at its pinned
    /// phase's power: the command pins the mode and the cycle timer does
    /// not run, so a 60 s, 500 W phase under a 900 s step draws 500 W, not
    /// the phase's 60/900 blend.
    #[test]
    fn a_forced_active_cycle_draws_the_whole_step_at_its_phase() {
        let config = {
            let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
            raw.insert("zone_id".to_string(), 1.0.into());
            raw.insert("event_window_schedule_col".to_string(), 0.0.into());
            raw.insert("event_probability_source".to_string(), "constant".into());
            raw.insert("event_probability_constant".to_string(), 0.0.into());
            raw.insert("phase_len".to_string(), 2.0.into());
            raw.insert("phase_0_power_w".to_string(), 500.0.into());
            raw.insert("phase_0_duration_s".to_string(), 60.0.into());
            raw.insert("phase_1_power_w".to_string(), 1200.0.into());
            raw.insert("phase_1_duration_s".to_string(), 120.0.into());
            raw.insert("n_units".to_string(), 1.0.into());
            raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
            raw_config(
                "forced_cycle".to_string(),
                "Clothes Washer".to_string(),
                raw,
            )
        };
        let mut env = base_env();
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());

        set_schedule_payload(&mut env, vec![0.0]);
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let first = slots.electrical.load_power_w;
        env.current_time += ChronoDuration::seconds(900);
        slots.zero();
        eq.step(&env, Duration::from_secs(900), &mut slots).unwrap();
        let second = slots.electrical.load_power_w;

        assert_eq!(first, 500.0, "the forced cycle's whole-step phase draw");
        assert_eq!(second, 500.0, "the forced mode keeps the whole step");
    }

    #[test]
    fn wet_appliance_multi_phase_profile_sequence() {
        let mut env = base_env();
        let config = wet_config("washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!((slots.electrical.load_power_w - 500.0).abs() < 1e-6);

        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!((slots.electrical.load_power_w - 1200.0).abs() < 1e-6);

        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!((slots.electrical.load_power_w - 1200.0).abs() < 1e-6);

        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(slots.electrical.load_power_w, 0.0);
    }

    #[test]
    fn thermal_gains_are_zero_when_idle() {
        let mut env = base_env();
        let config = event_config("event", "EventBasedLoad");

        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
        assert_eq!(t.sensible_gain_w, 0.0);
        assert_eq!(t.latent_gain_w, 0.0);
    }

    #[test]
    fn wet_appliance_n_units_scales_power_linearly() {
        let mut env = base_env();

        let cfg1 = wet_config("washer1", "Clothes Washer", 1.0);
        let mut eq1 = WetAppliance::new(cfg1.clone(), "Clothes Washer");
        eq1.init(&cfg1, &env).unwrap();
        let mut p1 = PortSlots::from_declarations(eq1.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq1.step(&env, Duration::from_secs(60), &mut p1).unwrap();

        let cfg2 = wet_config("washer2", "Clothes Washer", 2.0);
        let mut eq2 = WetAppliance::new(cfg2.clone(), "Clothes Washer");
        eq2.init(&cfg2, &env).unwrap();
        let mut p2 = PortSlots::from_declarations(eq2.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq2.step(&env, Duration::from_secs(60), &mut p2).unwrap();

        assert!((p2.electrical.load_power_w - 2.0 * p1.electrical.load_power_w).abs() < 1e-9);
    }

    #[test]
    fn save_then_load_restores_identical_followup_behavior() {
        let mut env_a = base_env();
        let config = wet_config("dryer", "Clothes Dryer", 1.0);

        let mut eq_a = WetAppliance::new(config.clone(), "Clothes Dryer");
        eq_a.init(&config, &env_a).unwrap();
        let mut ports_a = PortSlots::from_declarations(eq_a.ports());

        set_schedule_payload(&mut env_a, vec![1.0, 1.0]);
        eq_a.step(&env_a, Duration::from_secs(60), &mut ports_a)
            .unwrap();
        env_a.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env_a, vec![0.0, 0.0]);
        ports_a.zero();
        eq_a.step(&env_a, Duration::from_secs(60), &mut ports_a)
            .unwrap();

        let checkpoint = eq_a.save_state().unwrap();

        let mut env_b = env_a.clone();
        let mut eq_b = WetAppliance::new(config.clone(), "Clothes Dryer");
        eq_b.init(&config, &env_b).unwrap();
        eq_b.load_state(&checkpoint).unwrap();
        let mut ports_b = PortSlots::from_declarations(eq_b.ports());

        env_a.current_time += ChronoDuration::minutes(1);
        env_b.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env_a, vec![0.0, 0.0]);
        set_schedule_payload(&mut env_b, vec![0.0, 0.0]);
        ports_a.zero();
        ports_b.zero();
        eq_a.step(&env_a, Duration::from_secs(60), &mut ports_a)
            .unwrap();
        eq_b.step(&env_b, Duration::from_secs(60), &mut ports_b)
            .unwrap();

        assert!((ports_a.electrical.load_power_w - ports_b.electrical.load_power_w).abs() < 1e-9);
        assert_eq!(
            eq_a.telemetry().get(tk::CYCLE_PHASE),
            eq_b.telemetry().get(tk::CYCLE_PHASE)
        );
    }

    #[test]
    fn registry_contains_wet_appliance_ochre_names() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Clothes Washer").is_some());
        assert!(registry.get("Dishwasher").is_some());
        assert!(registry.get("Clothes Dryer").is_some());
    }

    #[test]
    fn mode_override_and_load_fraction_controls_work() {
        let mut env = base_env();
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();

        let mut ports = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!((ports.electrical.load_power_w - 750.0).abs() < 1e-6);
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the event load back to its own event schedule.
    #[test]
    fn mode_release_returns_the_event_to_its_own_schedule() {
        let mut env = base_env();
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "the forced-off event load must not run its event"
        );

        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            (ports.electrical.load_power_w - 1500.0).abs() < 1e-6,
            "the released event load must start its event from its own schedule"
        );
    }

    #[test]
    fn map_ochre_pdf_to_cycle_schedule_aggregates_probabilities() {
        let mut pdf = vec![0.0; 1_440];
        pdf[0] = 0.2;
        pdf[1] = 0.3;
        pdf[10] = 0.8;
        let (window, probability) = map_ochre_pdf_to_cycle_schedule(&pdf, 5).unwrap();
        assert_eq!(window[0], 1.0);
        assert!((probability[0] - 0.5).abs() < 1e-9);
        assert_eq!(window[2], 1.0);
        assert!((probability[2] - 0.8).abs() < 1e-9);
    }

    #[test]
    fn registry_new_wires_event_loads_module() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("EventBasedLoad").is_some());
    }

    // =======================================================================
    // Cooldown phase returns OperatingMode::Off, not Standby
    // =======================================================================

    #[test]
    fn cooldown_phase_returns_off_not_standby() {
        let mut env = base_env();
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        // Step at index 1 (probability 1.0) to trigger Active phase
        env.current_time += ChronoDuration::minutes(1);
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        // Active phase: update_control should return Standby
        // (internally the step already set phase = Active)
        // After step, we advanced the timer by 60s, which equals active_duration_s,
        // so phase transitions to Cooldown. Let's verify directly with update_control.

        // To get Active mode, step without advancing the timer first
        let mut eq2 = EventBasedLoad::new(config.clone());
        eq2.init(&config, &env).unwrap();

        // Force Active via mode override to ensure we're in Active phase
        eq2.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();
        let mut slots2 = PortSlots::from_declarations(eq2.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq2.step(&env, Duration::from_secs(1), &mut slots2).unwrap();

        // Now remove the override and check phase
        // The eq should be in Active phase
        let mode_active = eq2.update_control(&env);
        assert_eq!(
            mode_active,
            hares_types::OperatingMode::On,
            "Active phase should return On"
        );

        // Clear override, advance past active_duration to enter Cooldown
        eq2.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();
        eq2.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();
        // Actually, let's just directly manipulate a fresh instance more cleanly.
        let mut eq3 = EventBasedLoad::new(config.clone());
        eq3.init(&config, &env).unwrap();
        // Force Active
        eq3.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();
        let mut slots3 = PortSlots::from_declarations(eq3.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq3.step(&env, Duration::from_secs(1), &mut slots3).unwrap();
        // Clear override so natural phase transitions happen
        eq3.forced_mode = None;
        // Advance past active_duration_s (60s) to enter Cooldown
        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        slots3.zero();
        eq3.step(&env, Duration::from_secs(60), &mut slots3)
            .unwrap();

        // After advancing 60s from Active (which had remaining_phase_s=60-1=59),
        // we should be in Cooldown now
        let mode_cooldown = eq3.update_control(&env);
        assert_eq!(
            mode_cooldown,
            hares_types::OperatingMode::Off,
            "Cooldown phase must return OperatingMode::Off, not Standby"
        );
    }

    // =======================================================================
    // Schedule wrap-around for multi-day simulations
    // =======================================================================

    #[test]
    fn column_ref_wrap_boundary_is_used_for_event_schedules() {
        // When col_idx is out of range for current schedule payload, Wrap maps it modulo payload len.
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 2.0.into()); // wraps to 0 for payload len=2
        raw.insert("event_probability_schedule_col".to_string(), 3.0.into()); // wraps to 1 for payload len=2
        raw.insert("active_power_w".to_string(), 2000.0.into());
        raw.insert("active_duration_s".to_string(), 30.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        let config = raw_config("wrap_test".to_string(), "EventBasedLoad".to_string(), raw);

        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(slots.electrical.load_power_w > 0.0);
    }

    #[test]
    fn schedule_len_zero_returns_error() {
        let env = base_env();
        // Create a config with no schedule entries at all
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        // No compact event schedule keys
        let config = raw_config("empty".to_string(), "EventBasedLoad".to_string(), raw);
        let mut eq = EventBasedLoad::new(config.clone());
        let err = eq.init(&config, &env);
        assert!(err.is_err(), "init with no schedule should fail");
    }

    // =======================================================================
    // ChaCha8 set_word_pos regression test
    // =======================================================================

    #[test]
    fn chacha8_set_word_pos_matches_sequential_draws() {
        use rand::RngExt;
        use rand::SeedableRng;
        use rand_chacha::ChaCha8Rng;

        let seed = [42_u8; 32];
        let n_draws = 10_u64;

        // Method 1: sequential draws
        let mut rng_sequential = ChaCha8Rng::from_seed(seed);
        let mut sequential_values = Vec::new();
        for _ in 0..n_draws {
            sequential_values.push(rng_sequential.random::<f64>());
        }
        // Continue drawing after N draws
        let next_sequential = rng_sequential.random::<f64>();

        // Method 2: set_word_pos to skip N draws, then draw
        let mut rng_skip = ChaCha8Rng::from_seed(seed);
        rng_skip.set_word_pos((n_draws as u128) * 2);
        let next_skip = rng_skip.random::<f64>();

        assert_eq!(
            next_sequential,
            next_skip,
            "set_word_pos({}) must produce identical subsequent draws to N sequential draws",
            n_draws * 2
        );

        // Also verify that N+1, N+2 draws match
        let next_sequential_2 = rng_sequential.random::<f64>();
        let next_skip_2 = rng_skip.random::<f64>();
        assert_eq!(next_sequential_2, next_skip_2);
    }

    #[test]
    fn load_state_after_n_draws_matches_sequential_rng() {
        // Integration test: save state after several steps, load into new instance,
        // verify subsequent RNG-dependent behavior is identical.
        let env = base_env();
        let config = event_config("rng_test", "EventBasedLoad");
        let mut eq_a = EventBasedLoad::new(config.clone());
        eq_a.init(&config, &env).unwrap();

        // Run several steps to accumulate rng_draws
        let mut env_step = env.clone();
        for _ in 0..5 {
            let mut slots = PortSlots::from_declarations(eq_a.ports());
            set_schedule_payload(&mut env_step, vec![1.0, 0.5]);
            eq_a.step(&env_step, Duration::from_secs(60), &mut slots)
                .unwrap();
            env_step.current_time += ChronoDuration::minutes(1);
        }

        let checkpoint = eq_a.save_state().unwrap();

        // Create new instance and load state
        let mut eq_b = EventBasedLoad::new(config.clone());
        eq_b.init(&config, &env).unwrap();
        eq_b.load_state(&checkpoint).unwrap();

        // Both should produce identical behavior going forward
        for _ in 0..5 {
            let mut slots_a = PortSlots::from_declarations(eq_a.ports());
            let mut slots_b = PortSlots::from_declarations(eq_b.ports());
            set_schedule_payload(&mut env_step, vec![1.0, 0.5]);
            eq_a.step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            eq_b.step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(
                slots_a.electrical.load_power_w, slots_b.electrical.load_power_w,
                "RNG divergence after load_state"
            );
            env_step.current_time += ChronoDuration::minutes(1);
        }
    }

    #[test]
    fn init_without_a_stream_is_rejected() {
        let env = base_env();
        let mut event = event_config("Dishwasher", "EventBasedLoad");
        event.rng_stream = None;
        let err = EventBasedLoad::new(event.clone())
            .init(&event, &env)
            .expect_err("an event load without a stream must not init");
        assert!(err.to_string().contains("no random stream"), "{err}");

        let mut wet = wet_config("washer", "Clothes Washer", 1.0);
        wet.rng_stream = None;
        let err = WetAppliance::new(wet.clone(), "Clothes Washer")
            .init(&wet, &env)
            .expect_err("a wet appliance without a stream must not init");
        assert!(err.to_string().contains("no random stream"), "{err}");
    }

    #[test]
    fn injected_stream_survives_init_and_is_used_by_equipment() {
        let env = base_env();
        let mut cfg = event_config("Dishwasher", "EventBasedLoad");
        let injected = RngStream {
            seed: [0x42; 32],
            stream: 9,
        };
        cfg.rng_stream = Some(injected);
        let mut eq = EventBasedLoad::new(cfg.clone());
        eq.init(&cfg, &env).unwrap();
        let start_draws = eq.start_draws.as_ref().expect("init supplies the stream");
        assert_eq!(start_draws.stream, injected);
        assert_eq!(start_draws.rng.get_stream(), 9);
    }

    // =======================================================================
    // WetAppliance load_state with invalid phase_index returns error
    // =======================================================================

    #[test]
    fn wet_appliance_load_state_invalid_phase_index_returns_error() {
        let env = base_env();
        let config = wet_config("washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        // eq has 2 phases (phase_len=2). Craft a checkpoint with phase_index=5.
        let bad_state = super::WetApplianceState {
            active: true,
            phase_index: 5,
            elapsed_in_phase_s: 0.0,
            load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            forced_mode: None,
            rng_stream: eq.start_draws.as_ref().expect("initialized").stream,
            rng_draws: 0,
            event_window_source_state: super::ScheduleSourceState::Stateless,
            event_probability_source_state: super::ScheduleSourceState::Stateless,
            delay_remaining_s: 0.0,
        };
        let bytes = crate::try_save_versioned(
            &bad_state,
            WetAppliance::checkpoint_version(),
            "WetAppliance",
        )
        .expect("serialization should not fail in test");

        let err = eq.load_state(&bytes);
        assert!(
            err.is_err(),
            "load_state with phase_index=5 and 2 phases must return an error"
        );
        let err_msg = err.unwrap_err().to_string();
        assert!(
            err_msg.contains("phase_index") && err_msg.contains("5"),
            "error message should mention phase_index and the value 5, got: {err_msg}"
        );
    }

    /// PowerSetpoint overrides active power for the current step only; the next
    /// step without a new signal reverts to the configured active_power_w.
    #[test]
    fn power_setpoint_overrides_active_power_for_one_step() {
        // Use a schedule where index 0 is open with probability 1.0 so the
        // equipment enters the Active phase immediately on the first step.
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        // Long duration so the Active phase persists across multiple steps.
        raw.insert("active_power_w".to_string(), 3000.0.into());
        raw.insert("active_duration_s".to_string(), 3600.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        let config = raw_config(
            "setpoint_test".to_string(),
            "EventBasedLoad".to_string(),
            raw,
        );

        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        // Step once to enter Active phase (window open, probability 1.0).
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut ports).unwrap();
        // Verify the equipment is now drawing at the configured power.
        assert!(
            (ports.electrical.load_power_w - 3000.0).abs() < 1e-6,
            "expected 3000.0 W before setpoint, got {}",
            ports.electrical.load_power_w
        );

        // Apply a PowerSetpoint override for the next step only.
        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        // Step with the setpoint active -- output must be the override value.
        let mut env2 = env.clone();
        env2.current_time += chrono::Duration::minutes(1);
        set_schedule_payload(&mut env2, vec![1.0, 1.0]);
        ports.zero();
        eq.step(&env2, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            (ports.electrical.load_power_w - 500.0).abs() < 1e-6,
            "expected 500.0 W with PowerSetpoint override, got {}",
            ports.electrical.load_power_w
        );

        // Next step without any new signal: override is consumed, output reverts.
        let mut env3 = env2.clone();
        env3.current_time += chrono::Duration::minutes(1);
        set_schedule_payload(&mut env3, vec![1.0, 1.0]);
        ports.zero();
        eq.step(&env3, Duration::from_secs(60), &mut ports).unwrap();
        assert!(
            (ports.electrical.load_power_w - 3000.0).abs() < 1e-6,
            "expected 3000.0 W after setpoint consumed, got {}",
            ports.electrical.load_power_w
        );
    }

    #[test]
    fn wet_appliance_load_state_valid_phase_index_succeeds() {
        let env = base_env();
        let config = wet_config("washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        // phase_index=1 is valid for a 2-phase appliance
        let good_state = super::WetApplianceState {
            active: true,
            phase_index: 1,
            elapsed_in_phase_s: 10.0,
            load_fraction: 1.0,
            runtime_usage_multiplier: 1.0,
            forced_mode: None,
            rng_stream: eq.start_draws.as_ref().expect("initialized").stream,
            rng_draws: 0,
            event_window_source_state: super::ScheduleSourceState::Stateless,
            event_probability_source_state: super::ScheduleSourceState::Stateless,
            delay_remaining_s: 0.0,
        };
        let bytes = crate::try_save_versioned(
            &good_state,
            WetAppliance::checkpoint_version(),
            "WetAppliance",
        )
        .expect("serialization should not fail in test");

        let result = eq.load_state(&bytes);
        assert!(
            result.is_ok(),
            "phase_index=1 should be valid for 2-phase appliance"
        );
        assert_eq!(eq.phase_index, 1);
    }

    // =======================================================================
    // Gas fuel type handling
    // =======================================================================

    fn gas_event_config(name: &str) -> EquipmentConfig {
        let mut cfg = event_config(name, "Cooking Range");
        cfg.test_extras_mut()
            .insert("fuel_type".to_string(), "Gas".into());
        cfg
    }

    fn gas_wet_config(name: &str) -> EquipmentConfig {
        let mut cfg = wet_config(name, "Clothes Dryer", 1.0);
        cfg.test_extras_mut()
            .insert("fuel_type".to_string(), "Gas".into());
        cfg
    }

    #[test]
    fn gas_cooking_range_reports_gas_not_electric() {
        let mut env = base_env();
        let config = gas_event_config("Gas Range");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        assert_eq!(eq.descriptor().fuel, FuelType::Gas);
        assert!(eq.ports().iter().any(|p| p.port_type == PortType::Fuel));

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        // Gas power should be non-zero, electric should be zero.
        assert!(
            slots.fuel.get(FuelType::Gas) > 0.0,
            "gas cooking range must report gas consumption"
        );
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "gas cooking range must not report electrical consumption"
        );
        // Thermal gains must still be emitted (gas energy heats the zone).
        let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
        assert!(t.sensible_gain_w > 0.0);
    }

    #[test]
    fn gas_clothes_dryer_reports_gas() {
        let mut env = base_env();
        let config = gas_wet_config("Gas Dryer");
        let mut eq = WetAppliance::new(config.clone(), "Clothes Dryer");
        eq.init(&config, &env).unwrap();

        assert_eq!(eq.descriptor().fuel, FuelType::Gas);
        assert!(eq.ports().iter().any(|p| p.port_type == PortType::Fuel));

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        assert!(
            slots.fuel.get(FuelType::Gas) > 0.0,
            "gas clothes dryer must report gas consumption"
        );
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "gas clothes dryer must not report electrical consumption"
        );
        let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
        assert!(t.sensible_gain_w > 0.0);
    }

    #[test]
    fn electric_cooking_range_still_reports_electric() {
        let mut env = base_env();
        let config = event_config("Electric Range", "Cooking Range");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        assert_eq!(eq.descriptor().fuel, FuelType::Electric);
        assert!(!eq.ports().iter().any(|p| p.port_type == PortType::Fuel));

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        assert!(
            slots.electrical.load_power_w > 0.0,
            "electric cooking range must report electrical consumption"
        );
        assert_eq!(
            slots.fuel.get(FuelType::Gas),
            0.0,
            "electric cooking range must not report gas consumption"
        );
    }

    #[test]
    fn gas_telemetry_reports_fuel_input_w() {
        let mut env = base_env();
        let config = gas_event_config("Gas Range Telem");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let gas_w = eq.telemetry().get(tk::FUEL_INPUT_W).unwrap();
        let elec_w = eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            gas_w > 0.0,
            "fuel_input_w must be positive for gas equipment"
        );
        assert_eq!(elec_w, 0.0, "active_power_w must be zero for gas equipment");
    }

    // --- Month multiplier tests ---

    fn event_config_with_month_multiplier(month: usize, multiplier: f64) -> EquipmentConfig {
        let mut config = event_config("TestLoad", "EventBasedLoad");
        config
            .test_extras_mut()
            .insert(format!("month_multiplier_{month}"), multiplier.into());
        config
    }

    #[test]
    fn month_multiplier_zero_suppresses_event_output() {
        // month 2 = March (0-indexed) -> env.current_time is March 18
        let config = event_config_with_month_multiplier(2, 0.0);
        let mut eq = EventBasedLoad::new(config.clone());
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        // Force Active phase via ModeOverride
        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let power = eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert_eq!(power, 0.0, "month_multiplier=0 should zero power output");
    }

    #[test]
    fn month_multiplier_scales_event_output() {
        let config = event_config_with_month_multiplier(2, 0.5);
        let mut eq = EventBasedLoad::new(config.clone());
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let power = eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        // active_power_w=1500 W * load_fraction=1.0 * month_scale=0.5 = 750 W
        assert!((power - 750.0).abs() < 1e-9, "expected 750 W, got {power}");
    }

    #[test]
    fn no_month_multiplier_uses_full_power() {
        let config = event_config("TestLoad", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let power = eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert!(
            (power - 1500.0).abs() < 1e-9,
            "expected 1500 W, got {power}"
        );
    }

    #[test]
    fn wet_appliance_month_multiplier_zero_suppresses_output() {
        let mut config = wet_config("Washer", "Clothes Washer", 1.0);
        config
            .test_extras_mut()
            .insert("month_multiplier_2".to_string(), 0.0.into());
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Standby,
        })
        .unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let power = eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
        assert_eq!(
            power, 0.0,
            "month_multiplier=0 should zero wet appliance power"
        );
    }

    #[test]
    fn civil_time_shifts_event_load_month_multiplier() {
        // February (index 1) is zeroed; standard time is 2026-01-31 23:30,
        // so only the civil clock reaches the February multiplier.
        let config = event_config_with_month_multiplier(1, 0.0);
        let mut env = base_env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid UTC timestamp");

        let draw = |env: &EnvironmentState| {
            let mut eq = EventBasedLoad::new(config.clone());
            eq.init(&config, env).unwrap();
            eq.apply_control_unchecked(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Standby,
            })
            .unwrap();
            let mut step_env = env.clone();
            set_schedule_payload(&mut step_env, vec![1.0, 1.0]);
            let mut slots = PortSlots::from_declarations(eq.ports());
            eq.step(&step_env, Duration::from_secs(60), &mut slots)
                .unwrap();
            eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap()
        };

        env.dst_offset_secs = 0;
        assert!(
            draw(&env) > 0.0,
            "January standard-time output must be non-zero"
        );
        env.dst_offset_secs = 3600;
        assert_eq!(
            draw(&env),
            0.0,
            "the civil February multiplier must zero the load"
        );
    }

    #[test]
    fn civil_time_shifts_wet_appliance_month_multiplier() {
        let mut config = wet_config("Washer", "Clothes Washer", 1.0);
        config
            .test_extras_mut()
            .insert("month_multiplier_1".to_string(), 0.0.into());
        let mut env = base_env();
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid UTC timestamp");

        let draw = |env: &EnvironmentState| {
            let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
            eq.init(&config, env).unwrap();
            eq.apply_control_unchecked(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::Standby,
            })
            .unwrap();
            let mut step_env = env.clone();
            set_schedule_payload(&mut step_env, vec![1.0, 1.0]);
            let mut slots = PortSlots::from_declarations(eq.ports());
            eq.step(&step_env, Duration::from_secs(60), &mut slots)
                .unwrap();
            eq.telemetry().get(tk::ACTIVE_POWER_KW).unwrap()
        };

        env.dst_offset_secs = 0;
        assert!(
            draw(&env) > 0.0,
            "January standard-time output must be non-zero"
        );
        env.dst_offset_secs = 3600;
        assert_eq!(
            draw(&env),
            0.0,
            "the civil February multiplier must zero the load"
        );
    }

    #[test]
    fn expected_mean_power_is_zero_when_every_month_is_zeroed() {
        // Deterministic replay of a W series plus month multipliers that
        // zero every month: the equipment's step-time draw is
        // `base_w * load_fraction * month_scale` with month_scale = 0 in
        // all twelve months, so it draws nothing year-round (the step-side
        // zeroing is pinned by month_multiplier_zero_suppresses_event_output
        // and wet_appliance_month_multiplier_zero_suppresses_output above).
        // The published expectation must describe that same load: zero, or
        // an explicit "not computable". The unscaled series mean (event
        // energy / schedule length) is a positive draw the equipment can
        // never take, and the premise aggregation would use it as this
        // equipment's weight. All-zero multipliers are chosen because the
        // honest value is computable without timestamps; with partial
        // multipliers the expectation depends on which month each replay
        // step falls in, which the equipment cannot know.
        let mut config = event_config("Zeroed Season Load", "EventBasedLoad");
        let extras = config.test_extras_mut();
        extras.insert(
            "event_power_w_series".to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
        );
        for month in 0..12 {
            extras.insert(format!("month_multiplier_{month}"), 0.0.into());
        }
        let mut eq = EventBasedLoad::new(config.clone());
        let env = base_env();
        eq.init(&config, &env).unwrap();

        match eq.expected_mean_power_w() {
            None => {}
            Some(crate::ExpectedMeanPower::W(w)) => assert!(
                w.abs() < 1e-12,
                "a load zeroed in every month has zero expected draw, got {w}"
            ),
            other => panic!("unexpected expected-mean shape: {other:?}"),
        }
    }

    #[test]
    fn uniform_month_multipliers_scale_the_published_expectation_exactly() {
        // A uniform multiplier applies to every replay step equally, so the
        // expected mean scales exactly: series [0, 2000, 4000, 0] W has mean
        // 1500 W, and a uniform 0.5 month scale halves every step's draw, so
        // the honest expectation is 750 W, not the unscaled 1500 W the premise
        // aggregate would otherwise use as this equipment's weight.
        let mut config = event_config("Half Year Load", "EventBasedLoad");
        let extras = config.test_extras_mut();
        extras.insert(
            "event_power_w_series".to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
        );
        for month in 0..12 {
            extras.insert(format!("month_multiplier_{month}"), 0.5.into());
        }
        let mut eq = EventBasedLoad::new(config.clone());
        let env = base_env();
        eq.init(&config, &env).unwrap();

        match eq.expected_mean_power_w() {
            Some(crate::ExpectedMeanPower::W(w)) => assert!(
                (w - 750.0).abs() < 1e-9,
                "uniform 0.5 month scale must halve the expected mean, got {w}"
            ),
            other => panic!("a uniformly scaled load has a computable expectation, got {other:?}"),
        }
    }

    #[test]
    fn partial_month_multipliers_are_honestly_not_computable() {
        // With multipliers that vary by month, the expected mean depends on
        // which month each replay step falls in, not derivable from the W
        // series alone. The honest answer is "not computable" (`None`),
        // never an unscaled or naively scaled mean presented as a weight.
        let mut config = event_config("Shoulder Season Load", "EventBasedLoad");
        let extras = config.test_extras_mut();
        extras.insert(
            "event_power_w_series".to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
        );
        for month in 0..12 {
            let multiplier = if month == 11 { 1.0 } else { 0.0 };
            extras.insert(format!("month_multiplier_{month}"), multiplier.into());
        }
        let mut eq = EventBasedLoad::new(config.clone());
        let env = base_env();
        eq.init(&config, &env).unwrap();

        assert_eq!(
            eq.expected_mean_power_w(),
            None,
            "partial month multipliers make the expectation unknowable \
             without simulation; it must be None, not a guessed weight"
        );
    }

    // =======================================================================
    // EventDelay control signal tests
    // =======================================================================

    /// A 120 s delay blocks the event start for the first step (delay decrements
    /// from 120 -> 60, still positive) and allows it on the second step (delay
    /// decrements 60 -> 0, then maybe_start_event fires).
    #[test]
    fn event_delay_blocks_event_start() {
        let mut env = base_env();
        let config = event_config("delay_test", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 120.0 })
            .unwrap();

        // Step 1: delay decrements 120 -> 60; still positive, no start.
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "step 1: event must be blocked while delay is active"
        );

        // Step 2: delay decrements 60 -> 0; maybe_start_event fires.
        env.current_time += ChronoDuration::minutes(1);
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            (slots.electrical.load_power_w - 1500.0).abs() < 1e-6,
            "step 2: event must start once delay has expired, expected 1500.0 W, got {}",
            slots.electrical.load_power_w
        );
    }

    /// Applying EventDelay while the equipment is in the Active phase must return
    /// an error; the running event cannot be postponed retroactively.
    #[test]
    fn event_delay_error_when_active() {
        let mut env = base_env();
        // Use a long active_duration_s so the event persists across the step
        // (active_duration_s=60 with dt=60 would transition to Cooldown by the
        // time advance_phase_timer runs; 3600 s keeps it Active).
        let mut config = event_config("delay_active_test", "EventBasedLoad");
        config
            .test_extras_mut()
            .insert("active_duration_s".to_string(), 3600.0.into());
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        // Trigger an event by stepping with window=1, probability=1.
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            slots.electrical.load_power_w > 0.0,
            "equipment must be Active after first step with open window"
        );

        // Applying EventDelay while Active must fail.
        let result = eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 60.0 });
        assert!(
            result.is_err(),
            "EventDelay on an active event must return Err"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("cannot delay"),
            "error message should mention delay rejection, got: {msg}"
        );
    }

    /// Two EventDelay applications accumulate: 60 s + 60 s = 120 s total, so the
    /// event is still blocked on step 1 and starts on step 2.
    #[test]
    fn event_delay_accumulates() {
        let mut env = base_env();
        let config = event_config("delay_accum_test", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 60.0 })
            .unwrap();
        eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 60.0 })
            .unwrap();

        // Step 1: combined 120 s delay decrements to 60 s; still blocked.
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "step 1: accumulated delay must still block the event"
        );

        // Step 2: delay reaches 0; event starts.
        env.current_time += ChronoDuration::minutes(1);
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            (slots.electrical.load_power_w - 1500.0).abs() < 1e-6,
            "step 2: event must start after accumulated delay expires, expected 1500.0 W, got {}",
            slots.electrical.load_power_w
        );
    }

    /// EventDelay { delay_s: 0.0 } is rejected: delay must be strictly positive.
    #[test]
    fn event_delay_zero_returns_error() {
        let env = base_env();
        let config = event_config("delay_zero_test", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let result = eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 0.0 });
        assert!(result.is_err(), "delay_s=0.0 must be rejected");
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("must be positive"),
            "error should mention positivity, got: {msg}"
        );
    }

    /// EventDelay with negative delay_s is rejected.
    #[test]
    fn event_delay_negative_returns_error() {
        let env = base_env();
        let config = event_config("delay_neg_test", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let result = eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: -10.0 });
        assert!(result.is_err(), "negative delay_s must be rejected");
        let msg = result.unwrap_err().to_string();
        // Negative values are rejected by the central numeric-bounds check
        // (enforced on the unchecked path too, via the `Equipment` trait's
        // provided `apply_control_unchecked`); the arm's own check remains
        // for the zero case, which the central rule allows and the arm
        // rejects as "must be positive".
        assert!(
            msg.contains("must be finite and >= 0") || msg.contains("must be positive"),
            "error should reject the negative delay, got: {msg}"
        );
    }

    /// WetAppliance: a 120 s EventDelay blocks the cycle start on step 1 and
    /// allows it on step 2, mirroring the EventBasedLoad behaviour.
    #[test]
    fn wet_appliance_event_delay_blocks_cycle_start() {
        let mut env = base_env();
        let config = wet_config("washer_delay", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 120.0 })
            .unwrap();

        // Step 1: delay 120 -> 60; still blocked.
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "step 1: WetAppliance cycle must be blocked while delay is active"
        );

        // Step 2: delay 60 -> 0; cycle starts at phase 0 (power=0.5 kW * 1 unit).
        env.current_time += ChronoDuration::minutes(1);
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            (slots.electrical.load_power_w - 500.0).abs() < 1e-6,
            "step 2: WetAppliance cycle must start once delay expired, expected 500.0 W, got {}",
            slots.electrical.load_power_w
        );
    }

    /// WetAppliance: applying EventDelay while a cycle is active must return Err.
    #[test]
    fn wet_appliance_event_delay_error_when_active() {
        let mut env = base_env();
        let config = wet_config("washer_active_delay", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        // Start the cycle on the first step.
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            slots.electrical.load_power_w > 0.0,
            "WetAppliance must be active after first step with open window"
        );

        // Applying EventDelay while active must fail.
        let result = eq.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 60.0 });
        assert!(
            result.is_err(),
            "EventDelay on an active WetAppliance cycle must return Err"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("cannot delay"),
            "error message should mention delay rejection, got: {msg}"
        );
    }

    // -------------------------------------------------------------------------
    // extract_events_from_w_series unit tests
    // -------------------------------------------------------------------------

    #[test]
    fn extract_events_empty_series() {
        let events = super::extract_events_from_w_series(&[]);
        assert!(events.is_empty());
    }

    #[test]
    fn extract_events_all_zeros() {
        let events = super::extract_events_from_w_series(&[0.0, 0.0, 0.0]);
        assert!(events.is_empty());
    }

    #[test]
    fn extract_events_single_step_event() {
        let events = super::extract_events_from_w_series(&[0.0, 0.0, 5.0, 0.0, 0.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 2);
        assert_eq!(events[0].end_step, 3);
        assert!((events[0].power_w - 5.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_multi_step_event_averages_power() {
        let events = super::extract_events_from_w_series(&[0.0, 2.0, 4.0, 6.0, 0.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 1);
        assert_eq!(events[0].end_step, 4);
        // avg(2, 4, 6) = 4.0
        assert!((events[0].power_w - 4.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_two_separate_events() {
        let events = super::extract_events_from_w_series(&[1.0, 0.0, 0.0, 3.0, 3.0, 0.0]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].start_step, 0);
        assert_eq!(events[0].end_step, 1);
        assert!((events[0].power_w - 1.0).abs() < 1e-12);
        assert_eq!(events[1].start_step, 3);
        assert_eq!(events[1].end_step, 5);
        assert!((events[1].power_w - 3.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_adjacent_events_separated_by_zero() {
        let events = super::extract_events_from_w_series(&[1.0, 1.0, 0.0, 2.0, 2.0]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].start_step, 0);
        assert_eq!(events[0].end_step, 2);
        assert!((events[0].power_w - 1.0).abs() < 1e-12);
        assert_eq!(events[1].start_step, 3);
        assert_eq!(events[1].end_step, 5);
        assert!((events[1].power_w - 2.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_event_at_start() {
        let events = super::extract_events_from_w_series(&[5.0, 5.0, 0.0, 0.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 0);
        assert_eq!(events[0].end_step, 2);
        assert!((events[0].power_w - 5.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_event_at_end() {
        let events = super::extract_events_from_w_series(&[0.0, 0.0, 5.0, 5.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 2);
        assert_eq!(events[0].end_step, 4);
        assert!((events[0].power_w - 5.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_entire_series_is_one_event() {
        let events = super::extract_events_from_w_series(&[3.0, 3.0, 3.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 0);
        assert_eq!(events[0].end_step, 3);
        assert!((events[0].power_w - 3.0).abs() < 1e-12);
    }

    #[test]
    fn extract_events_varying_power_averages_correctly() {
        let events = super::extract_events_from_w_series(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].start_step, 0);
        assert_eq!(events[0].end_step, 5);
        // avg(1, 2, 3, 4, 5) = 3.0
        assert!((events[0].power_w - 3.0).abs() < 1e-12);
    }

    /// The legacy extraction's compact triples: expand `fraction_series *
    /// max_w` to `factor` steps per row and scan it with the real
    /// `extract_events_from_w_series`, then flatten the events.
    fn legacy_compact_triples(fraction_series: &[f64], max_w: f64, factor: usize) -> Vec<f64> {
        let w_series: Vec<f64> = fraction_series
            .iter()
            .flat_map(|f| std::iter::repeat_n(f * max_w, factor))
            .collect();
        super::extract_events_from_w_series(&w_series)
            .into_iter()
            .flat_map(|event| {
                [
                    event.start_step as f64,
                    event.end_step as f64,
                    event.power_w,
                ]
            })
            .collect()
    }

    /// The compact extraction is bitwise-identical to the legacy expanded
    /// scan for every factor the upsampler produces, including the
    /// non-power-of-two factors (3, 5, 15) whose repeated addition must not
    /// fold into a multiplication, and the edge shapes (`-0.0`, all-zero,
    /// adjacent runs, zero gaps, trailing zeros, negatives, and NaN rows,
    /// which the legacy `> 0.0` predicate treats as separators).
    #[test]
    fn compact_event_triples_match_the_expanded_extraction_bitwise() {
        let series: [&[f64]; 8] = [
            &[0.0, 1.0, 2.0, 0.0],
            &[-0.0, 1.0, -0.0, 2.0, 0.0],
            &[1.0, 1.0, 0.0, 2.0, 2.0],
            &[0.0, 0.0, 0.0],
            &[3.0, 3.0, 3.0],
            &[-1.0, 1.0, 0.5],
            &[1.0, 0.0, 0.0],
            &[1.0, f64::NAN, 1.0, 0.0],
        ];
        for fraction_series in series {
            for &max_w in &[1234.5, 0.1, 1.0, 1e9, f64::NAN] {
                for &factor in &[1usize, 3, 5, 15, 60] {
                    let compact = super::extract_event_power_triples(
                        fraction_series.iter().copied(),
                        max_w,
                        factor,
                    )
                    .expect("a test series does not overflow the step count");
                    let legacy = legacy_compact_triples(fraction_series, max_w, factor);
                    assert_eq!(
                        compact.len(),
                        legacy.len(),
                        "{fraction_series:?} x {max_w} at {factor}: triple count"
                    );
                    for (index, (actual, expected)) in compact.iter().zip(&legacy).enumerate() {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "{fraction_series:?} x {max_w} at {factor}: value {index} \
                             ({actual} vs {expected})"
                        );
                    }
                }
            }
        }
    }

    /// Deterministic replay: EventBasedLoad driven by event_power_w_series emits
    /// power only during the steps that correspond to the non-zero regions, using
    /// the averaged power for that region.
    ///
    /// Series: [0.0, 2000.0, 4000.0, 0.0, 0.0, 6000.0, 6000.0, 0.0]
    ///   -> event 1: steps 1-3, power 3000.0 W (avg of 2000+4000)
    ///   -> event 2: steps 5-7, power 6000.0 W
    /// Expected per-step output (W): 0, 3000, 3000, 0, 0, 6000, 6000, 0
    #[test]
    fn deterministic_replay_matches_schedule() {
        use super::super::config::ConfigValue;

        // The series enters in W (SI), the replay's event power unchanged.
        let w_series = vec![0.0_f64, 2000.0, 4000.0, 0.0, 0.0, 6000.0, 6000.0, 0.0];
        let expected_w: &[f64] = &[0.0, 3000.0, 3000.0, 0.0, 0.0, 6000.0, 6000.0, 0.0];

        let mut raw: std::collections::HashMap<String, ConfigValue> =
            std::collections::HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        // active_power_w is irrelevant in deterministic mode; the series power wins.
        raw.insert("active_power_w".to_string(), 99000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        raw.insert("latent_gain_fraction".to_string(), 0.0.into());
        raw.insert(
            "event_power_w_series".to_string(),
            ConfigValue::FloatArray(w_series),
        );
        let config = raw_config("replay_test".to_string(), "EventBasedLoad".to_string(), raw);

        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        // Rows out of order: replay reads the row the environment publishes,
        // not a count of its own steps.
        for row in [5, 1, 7, 2, 0, 6, 3, 4] {
            let expected = expected_w[row];
            let mut slots = hares_types::PortSlots::from_declarations(eq.ports());
            env.schedule_row = Some(row);
            eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
            let actual = slots.electrical.load_power_w;
            assert!(
                (actual - expected).abs() < 1e-6,
                "row {row}: expected {expected} W, got {actual} W"
            );
        }

        env.schedule_row = Some(expected_w.len());
        let mut slots = hares_types::PortSlots::from_declarations(eq.ports());
        let err = eq
            .step(&env, Duration::from_secs(60), &mut slots)
            .expect_err("a row past the series is an error");
        assert!(err.to_string().contains("past the"), "got: {err}");

        env.schedule_row = None;
        eq.step(&env, Duration::from_secs(60), &mut slots)
            .expect_err("replay without a schedule row is an error");
    }

    /// The unavailable-period gating follows the instance's name across a
    /// rename: the mask precomputes the rows the name answers, so renaming
    /// into a gated class's multi-instance spelling zeroes a step the
    /// ungated name would have run.
    #[test]
    fn rename_updates_the_unavailable_period_gating() {
        use super::super::config::ConfigValue;

        // One event covering the whole series: every in-bounds row runs it.
        let w_series = vec![2000.0_f64; 8];
        let mut raw: std::collections::HashMap<String, ConfigValue> =
            std::collections::HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 99000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        raw.insert("latent_gain_fraction".to_string(), 0.0.into());
        raw.insert(
            "event_power_w_series".to_string(),
            ConfigValue::FloatArray(w_series),
        );
        let config = raw_config(
            "EventBasedLoad".to_string(),
            "EventBasedLoad".to_string(),
            raw,
        );

        let mut env = base_env();
        env.unavailable_periods.vacancy = true;
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        // "EventBasedLoad" answers no unavailable-period row: the replayed
        // event runs through the flagged Vacancy.
        let mut slots = PortSlots::from_declarations(eq.ports());
        env.schedule_row = Some(0);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            (slots.electrical.load_power_w - 2000.0).abs() < 1e-6,
            "the ungated name runs the replayed event, got {}",
            slots.electrical.load_power_w
        );

        // Renamed into the "Class #2" spelling of a Vacancy-gated class:
        // the same flagged step zeroes.
        eq.rename("TV #2".to_string());
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "the multi-instance spelling resolves to its class's gated row"
        );
    }

    // -----------------------------------------------------------------------
    // EventReplay's forward cursor: the exact-search fallback contract
    // -----------------------------------------------------------------------

    fn replay_of(events: &[(usize, usize)]) -> EventReplay {
        EventReplay {
            events: events
                .iter()
                .map(|&(start_step, end_step)| ExtractedEvent {
                    start_step,
                    end_step,
                    power_w: 1000.0,
                })
                .collect(),
            schedule_len: 96,
            current: None,
            cursor: 0,
            last_row: None,
        }
    }

    fn env_at_row(row: usize) -> EnvironmentState {
        let mut env = base_env();
        env.schedule_row = Some(row);
        env
    }

    /// A compact config whose deterministic replay carries `series` at one
    /// step per row.
    fn compact_series_config(name: &str, class_name: &str, series: &[f64]) -> EquipmentConfig {
        let mut compact = event_config(name, class_name);
        compact.test_extras_mut().insert(
            super::KEY_EVENT_POWER_EVENTS.to_string(),
            crate::config::ConfigValue::FloatArray(
                super::extract_event_power_triples(series.iter().copied(), 1.0, 1)
                    .expect("a test series does not overflow the step count"),
            ),
        );
        compact.test_extras_mut().insert(
            super::KEY_EVENT_SCHEDULE_LEN.to_string(),
            crate::config::ConfigValue::Float(series.len() as f64),
        );
        compact
    }

    /// The legacy and compact configs whose deterministic replay carries
    /// `series` at one step per row: the same events through the two
    /// accepted shapes.
    fn legacy_and_compact_series_configs(
        name: &str,
        class_name: &str,
        series: &[f64],
    ) -> [(&'static str, EquipmentConfig); 2] {
        let mut legacy = event_config(name, class_name);
        legacy.test_extras_mut().insert(
            KEY_EVENT_POWER_W_SERIES.to_string(),
            crate::config::ConfigValue::FloatArray(series.to_vec()),
        );
        [
            ("legacy", legacy),
            ("compact", compact_series_config(name, class_name, series)),
        ]
    }

    /// A compact config from explicit triples and schedule length, for the
    /// fail-closed shape cases.
    fn compact_config(name: &str, triples: Vec<f64>, schedule_len: f64) -> EquipmentConfig {
        let mut cfg = event_config(name, "EventBasedLoad");
        cfg.test_extras_mut().insert(
            super::KEY_EVENT_POWER_EVENTS.to_string(),
            crate::config::ConfigValue::FloatArray(triples),
        );
        cfg.test_extras_mut().insert(
            super::KEY_EVENT_SCHEDULE_LEN.to_string(),
            crate::config::ConfigValue::Float(schedule_len),
        );
        cfg
    }

    /// Steps `cursor_replay` and `exact_replay` (whose `last_row` is
    /// cleared before every locate, forcing the exact-partition-point
    /// fallback) at `rows`, asserting both land on the same event.
    fn assert_locate_agrees_with_the_exact_search(
        cursor_replay: &mut EventReplay,
        exact_replay: &mut EventReplay,
        rows: &[usize],
    ) {
        for &row in rows {
            exact_replay.last_row = None;
            let found = cursor_replay.locate(&env_at_row(row)).unwrap();
            let exact = exact_replay.locate(&env_at_row(row)).unwrap();
            assert_eq!(found, exact, "row {row}: active agreement");
            assert_eq!(cursor_replay.current, exact_replay.current, "row {row}");
            assert_eq!(
                cursor_replay.power_w(),
                exact_replay.power_w(),
                "row {row}: event power agreement"
            );
        }
    }

    #[test]
    fn replay_locate_tracks_the_exact_partition_point_on_a_monotonic_run() {
        // Gaps between events and a multi-event skip: a steady-state run
        // slides the cursor forward, and it must land exactly where the
        // full binary search does at every row.
        let events = &[(1, 3), (6, 9), (20, 21), (30, 40), (41, 42)];
        let mut cursor_replay = replay_of(events);
        let mut exact_replay = replay_of(events);
        let rows: Vec<usize> = (0..96).collect();
        assert_locate_agrees_with_the_exact_search(&mut cursor_replay, &mut exact_replay, &rows);
    }

    #[test]
    fn replay_locate_stays_exact_across_repeats_backward_seeks_and_wraps() {
        let events = &[(1, 3), (6, 9), (20, 60), (61, 62)];
        let mut cursor_replay = replay_of(events);
        let mut exact_replay = replay_of(events);
        // Repeated rows, backward seeks, and a wrap to the schedule start:
        // every non-monotonic query takes the fallback and re-seeds the
        // cursor, and the next forward advance stays exact.
        let rows = [5, 5, 6, 61, 60, 0, 0, 95, 94, 1, 1, 2, 62];
        assert_locate_agrees_with_the_exact_search(&mut cursor_replay, &mut exact_replay, &rows);
    }

    #[test]
    fn replay_locate_errors_leave_the_replay_exact() {
        let mut replay = replay_of(&[(2, 5)]);
        assert!(replay.locate(&env_at_row(3)).unwrap(), "row 3 is in 2..5");

        let missing_row = replay.locate(&base_env());
        assert!(
            missing_row
                .unwrap_err()
                .to_string()
                .contains("needs the schedule row"),
            "a locate without a schedule row is an error"
        );
        let past_end = replay.locate(&env_at_row(96));
        assert!(
            past_end.unwrap_err().to_string().contains("past the"),
            "a row past the series is an error"
        );

        // Errors after a successful locate change no traversal state: a
        // repeated row, a backward seek, and the next forward row stay exact.
        assert!(replay.locate(&env_at_row(3)).unwrap(), "row 3 is in 2..5");
        assert!(replay.locate(&env_at_row(2)).unwrap(), "row 2 starts 2..5");
        assert!(!replay.locate(&env_at_row(5)).unwrap(), "row 5 is past 5");
    }

    #[test]
    fn replays_differing_only_in_traversal_history_compare_equal() {
        let events = &[(1, 3), (6, 9), (20, 60)];
        let mut stepped = replay_of(events);
        let mut fresh = replay_of(events);
        // The stepped instance has run monotonically into the gap between
        // the second and third events (the cursor has slid past both);
        // the fresh instance has located only row 0. Both are idle, so
        // their logical state is identical and only the traversal history
        // differs.
        for row in 0..=10 {
            stepped.locate(&env_at_row(row)).unwrap();
        }
        fresh.locate(&env_at_row(0)).unwrap();

        assert_eq!(stepped.current, None);
        assert_eq!(fresh.current, None);
        assert_ne!(stepped.cursor, fresh.cursor, "the histories differ");
        assert_eq!(
            stepped, fresh,
            "logical equality ignores the traversal history"
        );
    }

    #[test]
    fn event_replay_reset_returns_to_construction_position() {
        let series = [0.0, 1000.0, 1000.0, 0.0, 2000.0, 0.0];
        let env = base_env();

        for (shape, event_cfg) in
            legacy_and_compact_series_configs("replay_reset_event", "EventBasedLoad", &series)
        {
            let mut load = EventBasedLoad::new(event_cfg.clone());
            load.init(&event_cfg, &env).unwrap();
            let mut slots = PortSlots::from_declarations(load.ports());
            for row in 0..=4 {
                load.step(&env_at_row(row), Duration::from_secs(60), &mut slots)
                    .unwrap();
            }
            assert!(load.replay.current.is_some(), "{shape}");
            assert!(load.replay.cursor > 0, "{shape}");
            assert_eq!(load.replay.last_row, Some(4), "{shape}");
            load.reset_stochastic_state();
            assert_eq!(load.replay.current, None, "{shape}");
            assert_eq!(load.replay.cursor, 0, "{shape}");
            assert_eq!(load.replay.last_row, None, "{shape}");
        }

        for (shape, wet_cfg) in
            legacy_and_compact_series_configs("replay_reset_wet", "Dishwasher", &series)
        {
            let mut wet = WetAppliance::new(wet_cfg.clone(), "Dishwasher");
            wet.init(&wet_cfg, &env).unwrap();
            let mut wet_slots = PortSlots::from_declarations(wet.ports());
            for row in 0..=4 {
                wet.step(&env_at_row(row), Duration::from_secs(60), &mut wet_slots)
                    .unwrap();
            }
            assert!(wet.replay.current.is_some(), "{shape}");
            assert!(wet.replay.cursor > 0, "{shape}");
            assert_eq!(wet.replay.last_row, Some(4), "{shape}");
            wet.reset_stochastic_state();
            assert_eq!(wet.replay.current, None, "{shape}");
            assert_eq!(wet.replay.cursor, 0, "{shape}");
            assert_eq!(wet.replay.last_row, None, "{shape}");
        }
    }

    #[test]
    fn replay_after_checkpoint_restore_matches_the_uninterrupted_run() {
        let series = [0.0, 1000.0, 1000.0, 0.0, 2000.0, 0.0, 3000.0, 3000.0, 0.0];
        for (shape, config) in
            legacy_and_compact_series_configs("replay_restore", "EventBasedLoad", &series)
        {
            let env = base_env();
            let mut original = EventBasedLoad::new(config.clone());
            original.init(&config, &env).unwrap();

            // Advance the source replay before checkpointing. The restored
            // instance rebuilds its replay from config with no traversal
            // history.
            for row in 0..=2 {
                let mut slots = PortSlots::from_declarations(original.ports());
                original
                    .step(&env_at_row(row), Duration::from_secs(60), &mut slots)
                    .unwrap();
            }
            let checkpoint = original.save_state().unwrap();
            let mut restored = EventBasedLoad::new(config.clone());
            restored.init(&config, &env).unwrap();
            restored.load_state(&checkpoint).unwrap();

            // Continue forward through gaps, then seek backward and wrap.
            // Both instances must produce the series' power, not merely
            // agree with each other on a shared mistake.
            for (row, expected_w) in [
                (3, 0.0),
                (4, 2000.0),
                (5, 0.0),
                (2, 1000.0),
                (6, 3000.0),
                (7, 3000.0),
                (8, 0.0),
                (0, 0.0),
            ] {
                let env = env_at_row(row);
                let mut original_slots = PortSlots::from_declarations(original.ports());
                let mut restored_slots = PortSlots::from_declarations(restored.ports());
                original
                    .step(&env, Duration::from_secs(60), &mut original_slots)
                    .unwrap();
                restored
                    .step(&env, Duration::from_secs(60), &mut restored_slots)
                    .unwrap();
                assert_eq!(
                    original_slots.electrical.load_power_w, expected_w,
                    "{shape} row {row}"
                );
                assert_eq!(
                    restored_slots.electrical.load_power_w, expected_w,
                    "{shape} restored row {row}"
                );
            }
        }
    }

    #[test]
    fn compact_loaded_replay_cursor_tracks_the_exact_search() {
        let series = [0.0, 1000.0, 1000.0, 0.0, 0.0, 2000.0, 2000.0, 2000.0, 0.0];
        let config = compact_series_config("compact_cursor", "EventBasedLoad", &series);
        let mut cursor_replay = EventReplay::from_config(&config).expect("compact replay");
        let mut exact_replay = EventReplay::from_config(&config).expect("compact replay");
        let rows: Vec<usize> = (0..series.len()).collect();
        assert_locate_agrees_with_the_exact_search(&mut cursor_replay, &mut exact_replay, &rows);
    }

    #[test]
    fn compact_event_replay_matches_the_legacy_w_series_replay() {
        let fraction_series = [0.0, 1.0, 0.5, 0.0, 2.0, 2.0, 0.0];
        let max_w = 4321.0;
        for factor in [1usize, 3, 5, 15, 60] {
            let w_series: Vec<f64> = fraction_series
                .iter()
                .flat_map(|f| std::iter::repeat_n(f * max_w, factor))
                .collect();
            let mut compact_cfg = event_config("compact_parity", "EventBasedLoad");
            compact_cfg.test_extras_mut().insert(
                super::KEY_EVENT_POWER_EVENTS.to_string(),
                crate::config::ConfigValue::FloatArray(
                    super::extract_event_power_triples(
                        fraction_series.iter().copied(),
                        max_w,
                        factor,
                    )
                    .expect("a test series does not overflow the step count"),
                ),
            );
            compact_cfg.test_extras_mut().insert(
                super::KEY_EVENT_SCHEDULE_LEN.to_string(),
                crate::config::ConfigValue::Float((fraction_series.len() * factor) as f64),
            );
            let mut legacy_cfg = event_config("legacy_parity", "EventBasedLoad");
            legacy_cfg.test_extras_mut().insert(
                KEY_EVENT_POWER_W_SERIES.to_string(),
                crate::config::ConfigValue::FloatArray(w_series),
            );

            let compact = EventReplay::from_config(&compact_cfg).expect("compact replay");
            let legacy = EventReplay::from_config(&legacy_cfg).expect("legacy replay");
            assert_eq!(compact.events, legacy.events, "factor {factor}");
            assert_eq!(compact.schedule_len, legacy.schedule_len, "factor {factor}");
        }
    }

    #[test]
    fn malformed_compact_event_keys_are_rejected() {
        let cases: [(&str, Vec<f64>, f64); 19] = [
            ("odd triple count", vec![0.0, 1.0], 4.0),
            ("nan power", vec![0.0, 1.0, f64::NAN], 4.0),
            ("infinite power", vec![0.0, 1.0, f64::INFINITY], 4.0),
            ("fractional start", vec![0.5, 1.0, 1.0], 4.0),
            ("negative start", vec![-1.0, 1.0, 1.0], 4.0),
            ("nan start", vec![f64::NAN, 1.0, 1.0], 4.0),
            ("infinite start", vec![f64::INFINITY, 1.0, 1.0], 4.0),
            ("out-of-range start", vec![1e300, 1e301, 1.0], 1e301),
            ("fractional end", vec![0.0, 1.5, 1.0], 4.0),
            ("empty interval", vec![1.0, 1.0, 1.0], 4.0),
            ("reversed interval", vec![2.0, 1.0, 1.0], 4.0),
            (
                "unsorted intervals",
                vec![2.0, 3.0, 1.0, 1.0, 2.0, 1.0],
                4.0,
            ),
            (
                "overlapping intervals",
                vec![0.0, 2.0, 1.0, 1.0, 3.0, 1.0],
                4.0,
            ),
            ("end past schedule length", vec![0.0, 5.0, 1.0], 4.0),
            ("fractional schedule length", vec![0.0, 1.0, 1.0], 4.5),
            ("negative schedule length", vec![0.0, 1.0, 1.0], -1.0),
            ("nan schedule length", vec![0.0, 1.0, 1.0], f64::NAN),
            (
                "infinite schedule length",
                vec![0.0, 1.0, 1.0],
                f64::INFINITY,
            ),
            (
                "first schedule length past usize",
                Vec::new(),
                2.0_f64.powi(usize::BITS as i32),
            ),
        ];
        for (name, triples, schedule_len) in cases {
            let config = compact_config("malformed", triples, schedule_len);
            let err = EventReplay::from_config(&config)
                .err()
                .unwrap_or_else(|| panic!("{name} must be rejected"));
            assert!(
                !err.to_string().is_empty(),
                "{name} must name the offending value"
            );
        }
    }

    #[test]
    fn half_present_compact_event_keys_are_rejected() {
        let mut only_events = event_config("only_events", "EventBasedLoad");
        only_events.test_extras_mut().insert(
            super::KEY_EVENT_POWER_EVENTS.to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 1.0, 1.0]),
        );
        EventReplay::from_config(&only_events)
            .expect_err("event_power_events without event_schedule_len");

        let mut only_len = event_config("only_len", "EventBasedLoad");
        only_len.test_extras_mut().insert(
            super::KEY_EVENT_SCHEDULE_LEN.to_string(),
            crate::config::ConfigValue::Float(4.0),
        );
        EventReplay::from_config(&only_len)
            .expect_err("event_schedule_len without event_power_events");
    }

    #[test]
    fn wrongly_typed_compact_event_keys_are_rejected() {
        let text = || crate::config::ConfigValue::Text("not numeric".to_string());
        let cases = [
            (Some(text()), None),
            (None, Some(text())),
            (Some(text()), Some(text())),
        ];
        for (events, schedule_len) in cases {
            let mut config = event_config("wrong_compact_type", "EventBasedLoad");
            if let Some(value) = events {
                config
                    .test_extras_mut()
                    .insert(super::KEY_EVENT_POWER_EVENTS.to_string(), value);
            }
            if let Some(value) = schedule_len {
                config
                    .test_extras_mut()
                    .insert(super::KEY_EVENT_SCHEDULE_LEN.to_string(), value);
            }
            assert!(
                EventReplay::from_config(&config).is_err(),
                "a present compact key with the wrong type must not read as absent"
            );
        }
    }

    #[test]
    fn legacy_event_power_w_series_takes_precedence_over_compact_keys() {
        let mut config = compact_config("legacy_precedence", vec![0.0, 1.0, 250.0], 2.0);
        config.test_extras_mut().insert(
            KEY_EVENT_POWER_W_SERIES.to_string(),
            crate::config::ConfigValue::FloatArray(vec![900.0, 900.0]),
        );

        let mut load = EventBasedLoad::new(config.clone());
        load.init(&config, &base_env())
            .expect("legacy override config init");
        let mut ports = PortSlots::from_declarations(load.ports());
        load.step(&env_at_row(0), Duration::from_secs(60), &mut ports)
            .expect("legacy event step 0");
        assert_eq!(ports.electrical.load_power_w, 900.0);

        ports.zero();
        load.step(&env_at_row(1), Duration::from_secs(60), &mut ports)
            .expect("legacy event step 1");
        assert_eq!(ports.electrical.load_power_w, 900.0);
    }

    #[test]
    fn wrongly_typed_legacy_event_series_fails_closed_without_compact_fallback() {
        let mut config = compact_config("wrong_legacy_type", vec![0.0, 1.0, 250.0], 2.0);
        config.test_extras_mut().insert(
            KEY_EVENT_POWER_W_SERIES.to_string(),
            crate::config::ConfigValue::Text("not a list".to_string()),
        );
        let err = EventReplay::from_config(&config)
            .expect_err("a wrongly typed event_power_w_series must fail closed");
        assert!(
            err.to_string().contains(KEY_EVENT_POWER_W_SERIES),
            "error must name the invalid key: {err}"
        );
    }

    #[test]
    fn malformed_compact_events_fail_both_equipment_init_paths() {
        let event = compact_config("malformed_event_init", vec![0.0, 1.0], 4.0);
        let mut wet = wet_config("malformed_wet_init", "Dishwasher", 1.0);
        wet.test_extras_mut().insert(
            super::KEY_EVENT_POWER_EVENTS.to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 1.0]),
        );
        wet.test_extras_mut().insert(
            super::KEY_EVENT_SCHEDULE_LEN.to_string(),
            crate::config::ConfigValue::Float(4.0),
        );

        for config in [event, wet] {
            let class = config.ochre_class.clone();
            let mut equipment = EquipmentRegistry::new()
                .create(&class, config.clone())
                .expect("registered event equipment");
            let err = equipment
                .init(&config, &base_env())
                .expect_err("malformed compact events must fail init");
            assert!(
                err.to_string().contains(super::KEY_EVENT_POWER_EVENTS),
                "{class}: the error names the malformed key: {err}"
            );
        }
    }

    #[test]
    fn empty_compact_event_triples_load_an_inactive_replay() {
        let config = compact_config("empty", Vec::new(), 4.0);
        let replay = EventReplay::from_config(&config).expect("empty triples load");
        assert!(!replay.is_active());
        assert_eq!(replay.schedule_len, 4);
    }

    // -------------------------------------------------------------------------

    /// Checkpoint restore contract: a restored core output must satisfy the
    /// workspace's own `validate_core_contract` (presence rules and the
    /// mode/flow guard). Pre-fix, the restore published
    /// `CoreOutput::default()` — all fields `None` against the declared
    /// capabilities. The committed per-step power is not checkpointed
    /// (it depends on the event phase, the live schedule, and the RNG),
    /// so the restore publishes the zero-flow truth — the same face the
    /// fix implements.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let env = base_env();
        let config = event_config("restore_contract", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let checkpoint = eq.save_state().unwrap();

        let mut restored = EventBasedLoad::new(config);
        restored
            .init(&event_config("restore_contract", "EventBasedLoad"), &env)
            .unwrap();
        restored.load_state(&checkpoint).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("an event load checkpoint must restore a contract-valid output");
    }

    /// save_state captures delay_remaining_s; load_state restores it so the event
    /// remains blocked for the same number of steps as it would have been without
    /// the checkpoint round-trip.
    #[test]
    fn event_delay_checkpoint_round_trip() {
        let mut env = base_env();
        let config = event_config("delay_checkpoint", "EventBasedLoad");

        // Instance A: apply 120 s delay, run one step, save state.
        let mut eq_a = EventBasedLoad::new(config.clone());
        eq_a.init(&config, &env).unwrap();
        eq_a.apply_control_unchecked(&ControlSignal::EventDelay { delay_s: 120.0 })
            .unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots_a = PortSlots::from_declarations(eq_a.ports());
        eq_a.step(&env, Duration::from_secs(60), &mut slots_a)
            .unwrap();
        // After step 1 the delay is 60 s; event has not started.
        assert_eq!(slots_a.electrical.load_power_w, 0.0);

        let checkpoint = eq_a.save_state().unwrap();

        // Instance B: fresh init, load the checkpoint.
        let mut eq_b = EventBasedLoad::new(config.clone());
        eq_b.init(&config, &env).unwrap();
        eq_b.load_state(&checkpoint).unwrap();

        // Step 2 on both A and B -- delay expires, event must start on both.
        env.current_time += ChronoDuration::minutes(1);
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        slots_a.zero();
        let mut slots_b = PortSlots::from_declarations(eq_b.ports());
        eq_a.step(&env, Duration::from_secs(60), &mut slots_a)
            .unwrap();
        eq_b.step(&env, Duration::from_secs(60), &mut slots_b)
            .unwrap();

        assert!(
            (slots_b.electrical.load_power_w - 1500.0).abs() < 1e-6,
            "after load_state, delay must still be active for one more step and then expire; \
             expected 1500.0 W on step 2, got {}",
            slots_b.electrical.load_power_w
        );
        assert_eq!(
            slots_a.electrical.load_power_w, slots_b.electrical.load_power_w,
            "checkpoint round-trip must produce identical behaviour to the original instance"
        );
    }

    // =======================================================================
    // T3: PowerSetpoint on idle EventBasedLoad → electric_w == 0.0
    // =======================================================================

    #[test]
    fn power_setpoint_on_idle_event_load_produces_zero() {
        let mut env = base_env();
        let config = event_config("idle_setpoint", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        assert_eq!(
            slots.electrical.load_power_w, 0.0,
            "PowerSetpoint on an idle load must not produce output"
        );
    }

    // =======================================================================
    // T4: PowerSetpoint on active EventBasedLoad → output equals setpoint
    // =======================================================================

    #[test]
    fn power_setpoint_on_active_event_load_equals_setpoint() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 3000.0.into());
        raw.insert("active_duration_s".to_string(), 3600.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        let config = raw_config(
            "setpoint_active".to_string(),
            "EventBasedLoad".to_string(),
            raw,
        );

        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            slots.electrical.load_power_w > 0.0,
            "equipment must be active"
        );

        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 750.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        env.current_time += chrono::Duration::minutes(1);
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        slots.zero();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        assert!(
            (slots.electrical.load_power_w - 750.0).abs() < 1e-6,
            "active load with PowerSetpoint must output setpoint value; got {}",
            slots.electrical.load_power_w
        );
    }

    // =======================================================================
    // T5: Deterministic event does not mutate active_power_w field
    // =======================================================================

    #[test]
    fn deterministic_event_does_not_mutate_active_power_w_field() {
        use super::super::config::ConfigValue;

        // The series enters in W (SI).
        let w_series = vec![0.0_f64, 5000.0, 5000.0, 0.0];
        let mut raw: std::collections::HashMap<String, ConfigValue> =
            std::collections::HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 99000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        raw.insert(
            "event_power_w_series".to_string(),
            ConfigValue::FloatArray(w_series),
        );
        let config = raw_config(
            "field_unchanged".to_string(),
            "EventBasedLoad".to_string(),
            raw,
        );

        let mut env = base_env();
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        let original_active_power_w = eq.active_power_w;

        for row in 0..4 {
            let mut slots = hares_types::PortSlots::from_declarations(eq.ports());
            env.schedule_row = Some(row);
            eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        }

        assert_eq!(
            eq.active_power_w, original_active_power_w,
            "deterministic replay must not mutate the active power working value; \
             expected {original_active_power_w}, got {}",
            eq.active_power_w
        );
    }

    // =======================================================================
    // T8: Active EventPhase → update_control returns OperatingMode::On
    // =======================================================================

    #[test]
    fn active_phase_update_control_returns_on() {
        let mut env = base_env();
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 3600.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        let config = raw_config("mode_test".to_string(), "EventBasedLoad".to_string(), raw);

        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(1), &mut slots).unwrap();

        assert_eq!(
            eq.phase,
            super::EventPhase::Active,
            "equipment must be in Active phase"
        );
        let mode = eq.update_control(&env);
        assert_eq!(
            mode,
            hares_types::OperatingMode::On,
            "Active phase must return OperatingMode::On, got {mode:?}"
        );
    }

    // =======================================================================
    // sensible_gain_fraction: loud error on missing / out-of-range
    // =======================================================================

    #[test]
    fn event_load_missing_sensible_gain_fraction_returns_err_on_init() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        // NOTE: KEY_SENSIBLE_GAIN_FRACTION deliberately omitted.
        let config = raw_config("no_frac".to_string(), "EventBasedLoad".to_string(), raw);
        let mut eq = EventBasedLoad::new(config.clone());
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("sensible_gain_fraction missing"),
            "expected 'sensible_gain_fraction missing' error, got: {err}"
        );
    }

    #[test]
    fn event_load_sensible_gain_fraction_out_of_range_negative_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), (-0.1_f64).into());
        let config = raw_config("neg_frac".to_string(), "EventBasedLoad".to_string(), raw);
        let mut eq = EventBasedLoad::new(config.clone());
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("must not be negative"),
            "expected 'must not be negative' error, got: {err}"
        );
    }

    #[test]
    fn event_load_sensible_gain_fraction_out_of_range_above_one_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 1.5_f64.into());
        let config = raw_config("over_frac".to_string(), "EventBasedLoad".to_string(), raw);
        let mut eq = EventBasedLoad::new(config.clone());
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("must not exceed 1.0"),
            "expected 'must not exceed 1.0' error, got: {err}"
        );
    }

    #[test]
    fn event_load_sensible_plus_latent_exceeds_one_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("active_power_w".to_string(), 1000.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.7_f64.into());
        raw.insert("latent_gain_fraction".to_string(), 0.5_f64.into());
        let config = raw_config("overflow".to_string(), "EventBasedLoad".to_string(), raw);
        let mut eq = EventBasedLoad::new(config.clone());
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("+ latent_gain_fraction"),
            "expected the sensible plus latent error, got: {err}"
        );
    }

    #[test]
    fn wet_appliance_rejects_non_finite_hot_water_metadata() {
        let mut config = wet_config("bad_water_metadata", "Clothes Washer", 1.0);
        let crate::config::ConfigPayload::Raw { data } = &mut config.payload else {
            panic!("wet appliance config is raw");
        };
        data.insert(
            "daily_hot_water_m3".to_string(),
            crate::config::ConfigValue::Float(f64::NAN),
        );
        let mut equipment = WetAppliance::new(config.clone(), "Clothes Washer");
        let err = equipment.init(&config, &base_env()).unwrap_err();
        assert!(
            matches!(
                err,
                hares_types::HaresError::InvalidEquipmentParameter { .. }
            ),
            "non-finite hot-water metadata must fail closed: {err}"
        );
    }

    #[test]
    fn wet_appliance_missing_sensible_gain_fraction_returns_err_on_init() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("phase_0_power_w".to_string(), 500.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("n_units".to_string(), 1.0.into());
        // NOTE: KEY_SENSIBLE_GAIN_FRACTION deliberately omitted.
        let config = raw_config("no_frac".to_string(), "Clothes Washer".to_string(), raw);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("sensible_gain_fraction missing"),
            "expected 'sensible_gain_fraction missing' error, got: {err}"
        );
    }

    #[test]
    fn wet_appliance_sensible_gain_fraction_negative_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("phase_0_power_w".to_string(), 500.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("n_units".to_string(), 1.0.into());
        raw.insert("sensible_gain_fraction".to_string(), (-0.1_f64).into());
        let config = raw_config("neg_frac".to_string(), "Clothes Washer".to_string(), raw);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("must not be negative"),
            "expected 'must not be negative' error, got: {err}"
        );
    }

    #[test]
    fn wet_appliance_sensible_gain_fraction_above_one_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("phase_0_power_w".to_string(), 500.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("n_units".to_string(), 1.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 1.5_f64.into());
        let config = raw_config("over_frac".to_string(), "Clothes Washer".to_string(), raw);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("must not exceed 1.0"),
            "expected 'must not exceed 1.0' error, got: {err}"
        );
    }

    #[test]
    fn wet_appliance_sensible_plus_latent_exceeds_one_returns_err() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("phase_0_power_w".to_string(), 500.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("n_units".to_string(), 1.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.7_f64.into());
        raw.insert("latent_gain_fraction".to_string(), 0.5_f64.into());
        let config = raw_config("overflow".to_string(), "Clothes Washer".to_string(), raw);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("+ latent_gain_fraction"),
            "expected the sensible plus latent error, got: {err}"
        );
    }

    #[test]
    fn event_based_load_with_zip_produces_reactive_power_under_voltage_deviation() {
        let mut env = base_env();
        let config = event_config_with_washer_zip("zip_event");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        assert!(
            eq.zip.pf != 0.0,
            "EventBasedLoad 'Clothes Washer' should have type-specific ZIP coefficients"
        );

        // At nominal voltage (1.0 pu), ZIP should produce reactive power
        // proportional to real power × tan(acos(pf)).
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let real_w = slots.electrical.load_power_w;
        let reactive_var = slots.electrical.reactive_power_var;
        assert!(real_w > 0.0, "expected non-zero real power");
        assert!(
            reactive_var > 0.0,
            "expected non-zero reactive power at nominal voltage, got {reactive_var}"
        );
        // Clothes Washer has pf=0.65, so tan(acos(0.65)) ≈ 1.169
        // (at v=1.0, multiplier=1.0 and base=1.0, so reactive = real * 1.169 * 1.0).
        let tan_phi = 0.65_f64.clamp(-1.0, 1.0).acos().tan();
        let expected_reactive = real_w * tan_phi;
        assert!(
            (reactive_var - expected_reactive).abs() < 1e-9,
            "expected reactive {expected_reactive} ≈ real × {tan_phi}, got {reactive_var}"
        );

        // Test at sag voltage (0.95 pu) with a fresh instance.
        let mut env2 = base_env();
        env2.grid.voltage_pu = 0.95;
        let mut eq2 = EventBasedLoad::new(config.clone());
        eq2.init(&config, &env2).unwrap();
        let mut slots2 = PortSlots::from_declarations(eq2.ports());
        set_schedule_payload(&mut env2, vec![1.0, 1.0]);
        eq2.step(&env2, Duration::from_secs(60), &mut slots2)
            .unwrap();
        let reactive_sag = slots2.electrical.reactive_power_var;
        assert!(
            reactive_sag > 0.0,
            "expected non-zero reactive power at sag voltage, got {reactive_sag}"
        );
        assert!(
            (reactive_sag - reactive_var).abs() > 1e-9,
            "reactive power should differ between nominal ({reactive_var}) and sag ({reactive_sag})"
        );
    }

    #[test]
    fn wet_appliance_with_zip_produces_reactive_power_under_voltage_deviation() {
        let mut env = base_env();
        let config = wet_config("zip_washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        assert!(
            eq.zip.pf != 0.0,
            "WetAppliance 'Clothes Washer' should have type-specific ZIP coefficients"
        );

        // At nominal voltage, ZIP should produce reactive power.
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let reactive_at_nominal = slots.electrical.reactive_power_var;
        assert!(
            reactive_at_nominal > 0.0,
            "expected non-zero reactive power at nominal voltage, got {reactive_at_nominal}"
        );

        // At sag voltage (0.95 pu), reactive power should differ.
        slots.zero();
        env.current_time += ChronoDuration::minutes(1);
        env.grid.voltage_pu = 0.95;
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let reactive_at_sag = slots.electrical.reactive_power_var;
        assert!(
            reactive_at_sag > 0.0,
            "expected non-zero reactive power at sag voltage, got {reactive_at_sag}"
        );
        assert!(
            (reactive_at_sag - reactive_at_nominal).abs() > 1e-9,
            "reactive power should differ between nominal ({reactive_at_nominal}) and sag ({reactive_at_sag})"
        );
    }

    #[test]
    fn event_based_load_without_zip_produces_zero_reactive_power() {
        let mut env = base_env();
        let config = event_config("no_zip_event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();

        assert_eq!(
            eq.zip,
            ResolvedZip::governing(ZipLoad::constant_power()),
            "EventBasedLoad 'EventBasedLoad' should have no type-specific ZIP coefficients"
        );

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            slots.electrical.reactive_power_var.abs() < 1e-12,
            "expected zero reactive power without ZIP, got {}",
            slots.electrical.reactive_power_var
        );
    }

    /// Grid outage (de-energized bus): a wet appliance draws nothing and
    /// deposits no gains. An islanded home (utility out, backup source
    /// holding the bus at nominal) keeps the appliance running at nominal
    /// power.
    #[test]
    fn grid_outage_stops_wet_appliance_and_islanded_home_keeps_it_running() {
        let mut env = base_env();
        let config = wet_config("outage_washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        // Baseline: appliance draws power on an active event.
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let power_nominal = slots.electrical.load_power_w;
        assert!(power_nominal > 0.0, "baseline event draws power");

        // Utility outage: zero draw, zero vars, zero gains.
        env.current_time += ChronoDuration::minutes(1);
        env.grid.voltage_pu = 0.0;
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.electrical.reactive_power_var, 0.0);

        // Islanded: bus at nominal → appliance runs at nominal power.
        env.current_time += ChronoDuration::minutes(1);
        env.grid.island_bus_voltage_pu = Some(1.0);
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert!(
            slots.electrical.load_power_w > 0.0,
            "islanded bus at nominal voltage restores the appliance draw"
        );
    }

    #[test]
    fn clothes_washer_reactive_power_changes_with_voltage() {
        let mut env = base_env();
        env.grid.voltage_pu = 1.0;

        let config = wet_config("washer_v", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        // Nominal voltage.
        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let power_nominal = slots.electrical.load_power_w;
        let reactive_nominal = slots.electrical.reactive_power_var;

        // Sag voltage.
        env.current_time += ChronoDuration::minutes(1);
        env.grid.voltage_pu = 0.90;
        slots.zero();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let power_sag = slots.electrical.load_power_w;
        let reactive_sag = slots.electrical.reactive_power_var;

        assert!(power_nominal > 0.0, "expected non-zero real power");
        assert!(
            reactive_nominal > 0.0,
            "expected non-zero reactive power at nominal"
        );
        assert!(power_sag > 0.0, "expected non-zero real power at sag");
        assert!(
            reactive_sag > 0.0,
            "expected non-zero reactive power at sag"
        );

        // Real power should change with voltage due to ZIP coefficients.
        assert!(
            (power_sag - power_nominal).abs() > 1e-12,
            "real power should differ between nominal ({power_nominal}) and sag ({power_sag})"
        );
        assert!(
            (reactive_sag - reactive_nominal).abs() > 1e-12,
            "reactive power should differ between nominal ({reactive_nominal}) and sag ({reactive_sag})"
        );
    }

    #[test]
    fn event_based_load_thermal_gain_varies_with_zip_voltage() {
        // Thermal gains must use ZIP-adjusted real power, not pre-ZIP nominal.
        // At sag voltage, real power drops → thermal gain must also drop.
        let mut env_nominal = base_env();
        env_nominal.grid.voltage_pu = 1.0;
        let config = event_config_with_washer_zip("zip_thermal");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env_nominal).unwrap();
        assert!(
            eq.zip.pf != 0.0,
            "Clothes Washer must have ZIP coefficients"
        );

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env_nominal, vec![1.0, 1.0]);
        eq.step(&env_nominal, Duration::from_secs(60), &mut slots)
            .unwrap();
        let thermal_nominal = slots
            .thermal
            .iter()
            .find(|t| t.zone == ZoneId(1))
            .expect("thermal port must exist")
            .sensible_gain_w;

        let mut env_sag = base_env();
        env_sag.grid.voltage_pu = 0.90;
        let mut eq_sag = EventBasedLoad::new(config.clone());
        eq_sag.init(&config, &env_sag).unwrap();
        let mut slots_sag = PortSlots::from_declarations(eq_sag.ports());
        set_schedule_payload(&mut env_sag, vec![1.0, 1.0]);
        eq_sag
            .step(&env_sag, Duration::from_secs(60), &mut slots_sag)
            .unwrap();
        let thermal_sag = slots_sag
            .thermal
            .iter()
            .find(|t| t.zone == ZoneId(1))
            .expect("thermal port must exist")
            .sensible_gain_w;

        assert!(
            thermal_nominal > 0.0,
            "thermal gain must be > 0 at nominal voltage"
        );
        assert!(thermal_sag > 0.0, "thermal gain must be > 0 at sag voltage");
        assert!(
            thermal_sag < thermal_nominal,
            "thermal gain at sag ({thermal_sag}) must be less than nominal ({thermal_nominal})"
        );
    }

    #[test]
    fn wet_appliance_thermal_gain_varies_with_zip_voltage() {
        let mut env_nominal = base_env();
        env_nominal.grid.voltage_pu = 1.0;
        let config = wet_config("zip_thermal_wet", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env_nominal).unwrap();
        assert!(
            eq.zip.pf != 0.0,
            "Clothes Washer WetAppliance must have ZIP coefficients"
        );

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env_nominal, vec![1.0, 1.0]);
        eq.step(&env_nominal, Duration::from_secs(60), &mut slots)
            .unwrap();
        let thermal_nominal = slots
            .thermal
            .iter()
            .find(|t| t.zone == ZoneId(1))
            .expect("thermal port must exist")
            .sensible_gain_w;

        let mut env_sag = base_env();
        env_sag.grid.voltage_pu = 0.90;
        let mut eq_sag = WetAppliance::new(config.clone(), "Clothes Washer");
        eq_sag.init(&config, &env_sag).unwrap();
        let mut slots_sag = PortSlots::from_declarations(eq_sag.ports());
        set_schedule_payload(&mut env_sag, vec![1.0, 1.0]);
        eq_sag
            .step(&env_sag, Duration::from_secs(60), &mut slots_sag)
            .unwrap();
        let thermal_sag = slots_sag
            .thermal
            .iter()
            .find(|t| t.zone == ZoneId(1))
            .expect("thermal port must exist")
            .sensible_gain_w;

        assert!(
            thermal_nominal > 0.0,
            "thermal gain must be > 0 at nominal voltage"
        );
        assert!(thermal_sag > 0.0, "thermal gain must be > 0 at sag voltage");
        assert!(
            thermal_sag < thermal_nominal,
            "thermal gain at sag ({thermal_sag}) must be less than nominal ({thermal_nominal})"
        );
    }

    /// A phase has one spelling, `phase_<n>_*`; a phase given only under
    /// another is missing, not read from it.
    #[test]
    fn parse_cycle_phases_reads_one_spelling() {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("cycle_phase_0_power_w".to_string(), 0.5.into());
        raw.insert("cycle_phase_0_duration_s".to_string(), 60.0.into());

        let config = raw_config("test_alt_key".to_string(), "Dishwasher".to_string(), raw);
        let err = super::parse_cycle_phases(&config).unwrap_err();
        assert!(err.to_string().contains("phase_0_power_w"), "{err}");
    }

    #[test]
    fn gas_wet_appliance_sets_core_capabilities_fuel() {
        let env = base_env();
        let config = gas_wet_config("Gas Dryer Core");
        let mut eq = WetAppliance::new(config.clone(), "Clothes Dryer");
        eq.init(&config, &env).unwrap();

        assert_eq!(eq.descriptor().fuel, FuelType::Gas);
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(CoreCapabilities::FUEL),
            "gas WetAppliance must set CoreCapabilities::FUEL"
        );

        // non-gas WetAppliance should not have FUEL
        let config_elec = wet_config("Elec Washer", "Clothes Washer", 1.0);
        let mut eq_elec = WetAppliance::new(config_elec.clone(), "Clothes Washer");
        eq_elec.init(&config_elec, &env).unwrap();
        assert!(
            !eq_elec
                .descriptor()
                .core_capabilities
                .contains(CoreCapabilities::FUEL),
            "electric WetAppliance must not have CoreCapabilities::FUEL"
        );
    }

    fn dryer_config(name: &str) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_schedule_col".to_string(), 0.0.into());
        raw.insert("event_probability_schedule_col".to_string(), 1.0.into());
        raw.insert("phase_len".to_string(), 1.0.into());
        raw.insert("phase_0_power_w".to_string(), 2.0.into());
        raw.insert("phase_0_duration_s".to_string(), 60.0.into());
        raw.insert("n_units".to_string(), 1.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.5.into());
        raw.insert("latent_gain_fraction".to_string(), 0.5.into());
        raw_config(name.to_string(), "Clothes Dryer".to_string(), raw)
    }

    fn zoneless_event_loads(sensible: f64) -> Vec<(Box<dyn Equipment>, EquipmentConfig)> {
        let mut range = event_config("Cooking Range", "Cooking Range");
        let mut dryer = dryer_config("Clothes Dryer");
        for config in [&mut range, &mut dryer] {
            config.test_extras_mut().remove("zone_id");
            config
                .test_extras_mut()
                .insert("sensible_gain_fraction".to_string(), sensible.into());
            config
                .test_extras_mut()
                .insert("latent_gain_fraction".to_string(), 0.0.into());
        }
        vec![
            (
                Box::new(EventBasedLoad::new(range.clone())) as Box<dyn Equipment>,
                range,
            ),
            (
                Box::new(WetAppliance::new(dryer.clone(), "Clothes Dryer")),
                dryer,
            ),
        ]
    }

    /// An event load whose heat goes to a zone fails init, naming itself,
    /// when it has no zone_id and no zone map to find its zone in.
    #[test]
    fn event_load_without_a_zone_errors_when_it_has_gains() {
        for (mut eq, config) in zoneless_event_loads(0.5) {
            let err = eq
                .init(&config, &base_env())
                .expect_err("a heat-giving event load with no zone must fail init");
            assert!(
                err.to_string().contains(&config.name),
                "the error must name the load, got: {err}"
            );
        }
    }

    /// The dwelling's zone map gives an event load with no zone_id the
    /// conditioned zone, and its gain reaches that zone's port.
    #[test]
    fn event_load_takes_the_conditioned_zone_from_the_zone_map() {
        for (mut eq, mut config) in zoneless_event_loads(0.5) {
            let mut zone_map = hares_types::ZoneMap::new();
            zone_map
                .insert(hares_types::ZoneRecord::new(
                    ZoneId(1),
                    "conditioned",
                    hares_types::SpaceKind::Indoor,
                    hares_types::Conditioning::Conditioned,
                ))
                .expect("unique zone record");
            config.zone_map = Some(zone_map);
            eq.init(&config, &base_env()).unwrap();
            assert_eq!(eq.descriptor().zone, Some(ZoneId(1)), "{}", config.name);
            assert!(
                eq.ports()
                    .iter()
                    .any(|p| p.port_type == hares_types::PortType::Thermal
                        && p.zone == Some(ZoneId(1))),
                "{}: declares a thermal port on its zone",
                config.name
            );
        }
    }

    /// The radiant part of an event load's sensible heat reaches its zone's
    /// radiant accumulator and the rest the convective one, for both event
    /// load kinds.
    #[test]
    fn event_load_splits_its_sensible_heat_radiant_and_convective() {
        let mut range = event_config("Cooking Range", "Cooking Range");
        let mut dryer = dryer_config("Clothes Dryer");
        for config in [&mut range, &mut dryer] {
            config
                .test_extras_mut()
                .insert("sensible_gain_fraction".to_string(), 0.4.into());
            config
                .test_extras_mut()
                .insert("radiative_gain_fraction".to_string(), 0.24.into());
            config
                .test_extras_mut()
                .insert("latent_gain_fraction".to_string(), 0.1.into());
        }
        let loads: [(Box<dyn Equipment>, EquipmentConfig); 2] = [
            (Box::new(EventBasedLoad::new(range.clone())), range),
            (
                Box::new(WetAppliance::new(dryer.clone(), "Clothes Dryer")),
                dryer,
            ),
        ];
        for (mut eq, config) in loads {
            let mut env = base_env();
            eq.init(&config, &env).unwrap();
            eq.apply_signal(&hares_types::ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::On,
            })
            .unwrap();
            set_schedule_payload(&mut env, vec![1.0, 1.0]);
            let mut slots = PortSlots::from_declarations(eq.ports());
            eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
            let input_w = slots.electrical.load_power_w;
            assert!(input_w > 0.0, "{} runs", config.name);
            let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
            assert!(
                (t.radiant_gain_w - 0.24 * input_w).abs() < 1e-9,
                "{}",
                config.name
            );
            assert!(
                (t.sensible_gain_w - 0.16 * input_w).abs() < 1e-9,
                "{}",
                config.name
            );
            assert!(
                (t.latent_gain_w - 0.1 * input_w).abs() < 1e-9,
                "{}",
                config.name
            );
        }
    }

    /// An event load that gives no heat to a zone needs none.
    #[test]
    fn event_load_without_gains_needs_no_zone() {
        for (mut eq, config) in zoneless_event_loads(0.0) {
            eq.init(&config, &base_env()).unwrap();
            assert_eq!(eq.descriptor().zone, None, "{}", config.name);
        }
    }

    /// A dryer's venting reaches it only through its configured split.
    #[test]
    fn dryer_uses_its_configured_split() {
        let mut env = base_env();
        let config = dryer_config("vented_dryer");
        let mut eq = WetAppliance::new(config.clone(), "Clothes Dryer");
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let total_power_w = slots.electrical.load_power_w;
        assert!(total_power_w > 0.0);

        let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
        let expected_sens = total_power_w * 0.5;
        let expected_lat = total_power_w * 0.5;
        assert!(
            (t.sensible_gain_w - expected_sens).abs() < 1e-6,
            "vented dryer should use configured sensible_gain_fraction"
        );
        assert!(
            (t.latent_gain_w - expected_lat).abs() < 1e-6,
            "vented dryer should use configured latent_gain_fraction"
        );
    }

    #[test]
    fn washer_uses_its_configured_split() {
        let mut env = base_env();
        let config = wet_config("washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
        eq.init(&config, &env).unwrap();

        let mut slots = PortSlots::from_declarations(eq.ports());
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();

        let total_power_w = slots.electrical.load_power_w;
        assert!(total_power_w > 0.0);

        let t = slots.thermal.iter().find(|t| t.zone == ZoneId(1)).unwrap();
        let expected_sens = total_power_w * 0.2;
        let expected_lat = total_power_w * 0.05;
        assert!(
            (t.sensible_gain_w - expected_sens).abs() < 1e-6,
            "non-dryer appliance should use configured fractions"
        );
        assert!(
            (t.latent_gain_w - expected_lat).abs() < 1e-6,
            "non-dryer appliance should use configured fractions"
        );
    }

    /// An event load whose class has no ZIP coefficients and that carries no
    /// explicit sidecar warns at init, drains the warning once, and adds
    /// none on a clean step.
    #[test]
    fn event_load_without_zip_class_warns_at_init() {
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &base_env()).unwrap();

        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert_eq!(drained.len(), 1, "one init warning, got {drained:?}");
        assert_eq!(drained[0].source.as_ref(), "event");
        assert_eq!(drained[0].step_index, None, "an init warning has no step");
        assert!(
            drained[0].message.contains("ZIP coefficients"),
            "the warning must name the missing ZIP coefficients: {}",
            drained[0].message
        );

        // Drain is a take: a second drain is empty.
        let mut again: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut again);
        assert!(again.is_empty());

        // A clean step adds no warning: the fallback is an init decision.
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let mut after_step: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut after_step);
        assert!(after_step.is_empty(), "a clean step adds no warning");
    }

    /// Re-initialising an event load clears the prior fallback warning
    /// instead of duplicating it.
    #[test]
    fn reinit_clears_prior_event_load_warning() {
        let config = event_config("event", "EventBasedLoad");
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &base_env()).unwrap();

        // Re-init with the same fallback replaces, rather than duplicates,
        // the warning that is still buffered from the first init.
        eq.init(&config, &base_env()).unwrap();
        let mut repeated: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut repeated);
        assert_eq!(
            repeated.len(),
            1,
            "two identical inits leave one pending warning, got {repeated:?}"
        );

        // Re-init with an explicit sidecar: the fallback no longer applies,
        // so a warning buffered since the previous init must be gone too.
        eq.init(&config, &base_env()).unwrap();
        let mut with_zip = config.clone();
        with_zip.zip = hares_physics::zip::zip_defaults_for_class("Clothes Washer");
        eq.init(&with_zip, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "re-init must clear the prior warning, got {drained:?}"
        );
    }

    /// A class-default ZIP row or an explicit sidecar leaves an event load
    /// warning-free: the constant-power fallback is not reached.
    #[test]
    fn event_load_with_zip_coefficients_warns_nothing() {
        let class_default = event_config("range", "Cooking Range");
        let mut eq = EventBasedLoad::new(class_default.clone());
        eq.init(&class_default, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "a class-default ZIP row must warn nothing, got {drained:?}"
        );

        let mut explicit = event_config("event", "EventBasedLoad");
        explicit.zip = hares_physics::zip::zip_defaults_for_class("Clothes Washer");
        let mut eq = EventBasedLoad::new(explicit.clone());
        eq.init(&explicit, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "an explicit sidecar must warn nothing, got {drained:?}"
        );
    }

    /// The wet appliance carries the same constant-power fallback warning as
    /// the event load, with its own name as the source. The registered wet
    /// classes all have class-default ZIP rows, so the fallback is exercised
    /// with a class outside the ZIP table, the shape a caller-built wet
    /// appliance can carry.
    #[test]
    fn wet_appliance_without_zip_class_warns_at_init() {
        let config = wet_config("washer", "Legacy Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "WetAppliance");
        eq.init(&config, &base_env()).unwrap();

        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert_eq!(drained.len(), 1, "one init warning, got {drained:?}");
        assert_eq!(drained[0].source.as_ref(), "washer");
        assert!(
            drained[0].message.contains("ZIP coefficients"),
            "the warning must name the missing ZIP coefficients: {}",
            drained[0].message
        );

        let mut again: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut again);
        assert!(again.is_empty());

        // The constant-power decision belongs to init, not to every step.
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        let mut after_step: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut after_step);
        assert!(after_step.is_empty(), "a clean step adds no warning");
    }

    /// A class-default ZIP row or an explicit sidecar leaves a wet appliance
    /// warning-free.
    #[test]
    fn wet_appliance_with_zip_coefficients_warns_nothing() {
        let class_default = wet_config("washer", "Clothes Washer", 1.0);
        let mut eq = WetAppliance::new(class_default.clone(), "WetAppliance");
        eq.init(&class_default, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "a class-default ZIP row must warn nothing, got {drained:?}"
        );

        let mut explicit = wet_config("legacy", "Legacy Washer", 1.0);
        explicit.zip = hares_physics::zip::zip_defaults_for_class("Clothes Washer");
        let mut eq = WetAppliance::new(explicit.clone(), "WetAppliance");
        eq.init(&explicit, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "an explicit sidecar must warn nothing, got {drained:?}"
        );
    }

    /// Re-initialising a wet appliance clears the prior fallback warning
    /// instead of duplicating it.
    #[test]
    fn reinit_clears_prior_wet_appliance_warning() {
        let config = wet_config("washer", "Legacy Washer", 1.0);
        let mut eq = WetAppliance::new(config.clone(), "WetAppliance");
        eq.init(&config, &base_env()).unwrap();

        // The same fallback on re-init replaces its pending warning. A
        // further init with explicit ZIP also clears a newly buffered one.
        eq.init(&config, &base_env()).unwrap();
        let mut repeated: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut repeated);
        assert_eq!(
            repeated.len(),
            1,
            "two identical inits leave one pending warning, got {repeated:?}"
        );
        eq.init(&config, &base_env()).unwrap();

        let mut with_zip = config.clone();
        with_zip.zip = hares_physics::zip::zip_defaults_for_class("Clothes Washer");
        eq.init(&with_zip, &base_env()).unwrap();
        let mut drained: Vec<Warning> = Vec::new();
        eq.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "re-init must clear the prior warning, got {drained:?}"
        );
    }
    fn active_event_draw(
        config: &EquipmentConfig,
        multiplier: Option<f64>,
        fraction: Option<f64>,
    ) -> (f64, f64) {
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![0.0, 0.0]);
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(config, &env).unwrap();
        if let Some(m) = multiplier {
            eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: m })
                .unwrap();
        }
        if let Some(f) = fraction {
            eq.apply_control(&ControlSignal::LoadFraction { fraction: f })
                .unwrap();
        }
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        (slots.electrical.load_power_w, slots.fuel.get(FuelType::Gas))
    }

    fn active_wet_draw(
        config: &EquipmentConfig,
        class: &'static str,
        multiplier: Option<f64>,
        fraction: Option<f64>,
    ) -> (f64, f64) {
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut eq = WetAppliance::new(config.clone(), class);
        eq.init(config, &env).unwrap();
        if let Some(m) = multiplier {
            eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: m })
                .unwrap();
        }
        if let Some(f) = fraction {
            eq.apply_control(&ControlSignal::LoadFraction { fraction: f })
                .unwrap();
        }
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        (slots.electrical.load_power_w, slots.fuel.get(FuelType::Gas))
    }

    #[test]
    fn event_load_runtime_usage_multiplier_scales_both_carriers_orthogonally() {
        for config in [
            event_config("event_scale", "EventBasedLoad"),
            gas_event_config("gas_event_scale"),
        ] {
            let is_gas = config.get_str("fuel_type").is_some();
            let baseline = active_event_draw(&config, None, None);
            let explicit_one = active_event_draw(&config, Some(1.0), None);
            assert_eq!(
                baseline.0.to_bits(),
                explicit_one.0.to_bits(),
                "multiplier 1.0 must preserve electric bits"
            );
            assert_eq!(
                baseline.1.to_bits(),
                explicit_one.1.to_bits(),
                "multiplier 1.0 must preserve gas bits"
            );
            let expected_base = if is_gas { (0.0, 1500.0) } else { (1500.0, 0.0) };
            assert!((baseline.0 - expected_base.0).abs() < 1e-6);
            assert!((baseline.1 - expected_base.1).abs() < 1e-6);

            let zero = active_event_draw(&config, Some(0.0), None);
            assert_eq!(zero, (0.0, 0.0));
            let half = active_event_draw(&config, Some(0.5), None);
            assert!((half.0 - expected_base.0 * 0.5).abs() < 1e-6);
            assert!((half.1 - expected_base.1 * 0.5).abs() < 1e-6);
            let double = active_event_draw(&config, Some(2.0), None);
            assert!((double.0 - expected_base.0 * 2.0).abs() < 1e-6);
            assert!((double.1 - expected_base.1 * 2.0).abs() < 1e-6);

            let double_half = active_event_draw(&config, Some(2.0), Some(0.5));
            assert!((double_half.0 - expected_base.0).abs() < 1e-6);
            assert!((double_half.1 - expected_base.1).abs() < 1e-6);
            let half_half = active_event_draw(&config, Some(0.5), Some(0.5));
            assert!((half_half.0 - expected_base.0 * 0.25).abs() < 1e-6);
            assert!((half_half.1 - expected_base.1 * 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn wet_appliance_runtime_usage_multiplier_scales_both_carriers_orthogonally() {
        for (config, class, is_gas) in [
            (
                wet_config("wet_scale", "Clothes Washer", 1.0),
                "Clothes Washer",
                false,
            ),
            (gas_wet_config("gas_wet_scale"), "Clothes Dryer", true),
        ] {
            let baseline = active_wet_draw(&config, class, None, None);
            let explicit_one = active_wet_draw(&config, class, Some(1.0), None);
            assert_eq!(baseline.0.to_bits(), explicit_one.0.to_bits());
            assert_eq!(baseline.1.to_bits(), explicit_one.1.to_bits());
            let expected_base = if is_gas { (0.0, 500.0) } else { (500.0, 0.0) };
            assert!((baseline.0 - expected_base.0).abs() < 1e-6);
            assert!((baseline.1 - expected_base.1).abs() < 1e-6);

            let zero = active_wet_draw(&config, class, Some(0.0), None);
            assert_eq!(zero, (0.0, 0.0));
            let half = active_wet_draw(&config, class, Some(0.5), None);
            assert!((half.0 - expected_base.0 * 0.5).abs() < 1e-6);
            assert!((half.1 - expected_base.1 * 0.5).abs() < 1e-6);
            let double = active_wet_draw(&config, class, Some(2.0), None);
            assert!((double.0 - expected_base.0 * 2.0).abs() < 1e-6);
            assert!((double.1 - expected_base.1 * 2.0).abs() < 1e-6);

            let double_half = active_wet_draw(&config, class, Some(2.0), Some(0.5));
            assert!((double_half.0 - expected_base.0).abs() < 1e-6);
            assert!((double_half.1 - expected_base.1).abs() < 1e-6);
            let half_half = active_wet_draw(&config, class, Some(0.5), Some(0.5));
            assert!((half_half.0 - expected_base.0 * 0.25).abs() < 1e-6);
            assert!((half_half.1 - expected_base.1 * 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn event_load_power_setpoint_stays_outside_the_runtime_multiplier() {
        let config = event_config("event_setpoint_scale", "EventBasedLoad");
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut eq = EventBasedLoad::new(config.clone());
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 700.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut slots = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(slots.electrical.load_power_w, 700.0);
    }

    #[test]
    fn event_loads_advertise_usage_multiplier_and_appliance_group() {
        let event = EventBasedLoad::new(event_config("group_event", "EventBasedLoad"));
        assert!(
            event
                .descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::USAGE_MULTIPLIER)
        );
        assert_eq!(
            event.usage_group(),
            Some(hares_types::UsageGroup::Appliances)
        );

        let wet = WetAppliance::new(
            wet_config("group_wet", "Clothes Washer", 1.0),
            "Clothes Washer",
        );
        assert!(
            wet.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::USAGE_MULTIPLIER)
        );
        assert_eq!(wet.usage_group(), Some(hares_types::UsageGroup::Appliances));
    }

    fn stochastic_probability_config(name: &str) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("event_window_source".to_string(), "constant".into());
        raw.insert("event_probability_source".to_string(), "constant".into());
        raw.insert("event_probability_constant".to_string(), 0.5.into());
        raw.insert("active_power_w".to_string(), 1500.0.into());
        raw.insert("active_duration_s".to_string(), 60.0.into());
        raw.insert("cooldown_duration_s".to_string(), 0.0.into());
        raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
        raw_config(name.to_string(), "EventBasedLoad".to_string(), raw)
    }

    #[test]
    fn runtime_usage_multiplier_zero_preserves_event_rng_and_phase_timing() {
        let config = stochastic_probability_config("rng_zero");
        let env = base_env();
        let build = || {
            let mut eq = EventBasedLoad::new(config.clone());
            eq.init(&config, &env).unwrap();
            eq
        };
        let mut zeroed = build();
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        let mut reference = build();
        for step in 0..8 {
            let mut env_step = env.clone();
            env_step.current_time += ChronoDuration::minutes(step);
            let mut slots_a = PortSlots::from_declarations(zeroed.ports());
            let mut slots_b = PortSlots::from_declarations(reference.ports());
            zeroed
                .step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            reference
                .step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(slots_a.electrical.load_power_w, 0.0);
        }
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .unwrap();
        for step in 0..4 {
            let mut env_step = env.clone();
            env_step.current_time += ChronoDuration::minutes(8 + step);
            let mut slots_a = PortSlots::from_declarations(zeroed.ports());
            let mut slots_b = PortSlots::from_declarations(reference.ports());
            zeroed
                .step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            reference
                .step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(
                slots_a.electrical.load_power_w.to_bits(),
                slots_b.electrical.load_power_w.to_bits(),
                "step {step} after restoring the multiplier must match: RNG draws and \
                 phase timing must not have been skipped at multiplier 0"
            );
        }
    }

    #[test]
    fn runtime_usage_multiplier_zero_preserves_wet_appliance_phase_timing() {
        let mut config = wet_config("wet_zero_phase", "Clothes Washer", 1.0);
        let extras = config.test_extras_mut();
        extras.insert("active_duration_s".to_string(), 60.0.into());
        extras.insert("phase_len".to_string(), 0.0.into());
        extras.insert("event_window_source".to_string(), "constant".into());
        extras.insert("event_probability_source".to_string(), "constant".into());
        extras.insert("event_probability_constant".to_string(), 0.5.into());
        let env = base_env();
        let build = || {
            let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
            eq.init(&config, &env).unwrap();
            eq
        };
        let mut zeroed = build();
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        let mut reference = build();
        for step in 0..8 {
            let mut env_step = env.clone();
            env_step.current_time += ChronoDuration::minutes(step);
            let mut slots_a = PortSlots::from_declarations(zeroed.ports());
            let mut slots_b = PortSlots::from_declarations(reference.ports());
            zeroed
                .step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            reference
                .step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(slots_a.electrical.load_power_w, 0.0);
        }
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .unwrap();
        for step in 0..4 {
            let mut env_step = env.clone();
            env_step.current_time += ChronoDuration::minutes(8 + step);
            let mut slots_a = PortSlots::from_declarations(zeroed.ports());
            let mut slots_b = PortSlots::from_declarations(reference.ports());
            zeroed
                .step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            reference
                .step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(
                slots_a.electrical.load_power_w.to_bits(),
                slots_b.electrical.load_power_w.to_bits(),
                "step {step} after restoring the multiplier must match: cycle timing and \
                 RNG draws must not have been skipped at multiplier 0"
            );
        }
    }

    #[test]
    fn runtime_usage_multiplier_zero_preserves_replay_traversal() {
        let mut config = event_config("replay_zero", "EventBasedLoad");
        config.test_extras_mut().insert(
            KEY_EVENT_POWER_W_SERIES.to_string(),
            crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
        );
        let env = base_env();
        let build = || {
            let mut eq = EventBasedLoad::new(config.clone());
            eq.init(&config, &env).unwrap();
            eq
        };
        let mut zeroed = build();
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        let mut reference = build();
        for row in 0..4 {
            let mut env_step = env.clone();
            set_schedule_payload(&mut env_step, vec![row as f64, 1.0]);
            env_step.schedule_row = Some(row);
            let mut slots_a = PortSlots::from_declarations(zeroed.ports());
            let mut slots_b = PortSlots::from_declarations(reference.ports());
            zeroed
                .step(&env_step, Duration::from_secs(60), &mut slots_a)
                .unwrap();
            reference
                .step(&env_step, Duration::from_secs(60), &mut slots_b)
                .unwrap();
            assert_eq!(slots_a.electrical.load_power_w, 0.0);
        }
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .unwrap();
        let mut env_step = env.clone();
        set_schedule_payload(&mut env_step, vec![2.0, 1.0]);
        env_step.schedule_row = Some(2);
        let mut slots_a = PortSlots::from_declarations(zeroed.ports());
        let mut slots_b = PortSlots::from_declarations(reference.ports());
        zeroed
            .step(&env_step, Duration::from_secs(60), &mut slots_a)
            .unwrap();
        reference
            .step(&env_step, Duration::from_secs(60), &mut slots_b)
            .unwrap();
        assert_eq!(
            slots_a.electrical.load_power_w.to_bits(),
            slots_b.electrical.load_power_w.to_bits()
        );
    }

    #[test]
    fn event_load_checkpoint_persists_runtime_multiplier_and_clears_transient_setpoint() {
        let mut config = event_config("event_checkpoint", "EventBasedLoad");
        config
            .test_extras_mut()
            .insert("active_duration_s".to_string(), 3600.0.into());
        let env = base_env();
        let mut source = EventBasedLoad::new(config.clone());
        source.init(&config, &env).unwrap();
        source
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        let mut env_active = env.clone();
        set_schedule_payload(&mut env_active, vec![1.0, 1.0]);
        let mut slots = PortSlots::from_declarations(source.ports());
        source
            .step(&env_active, Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(slots.electrical.load_power_w, 3000.0);
        assert_eq!(<EventBasedLoad as Equipment>::checkpoint_version(), 5);
        let blob = source.save_state().unwrap();

        let mut restored = EventBasedLoad::new(config.clone());
        restored.init(&config, &env).unwrap();
        restored
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 500.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        restored.load_state(&blob).unwrap();
        let mut slots_restored = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env_active, Duration::from_secs(60), &mut slots_restored)
            .unwrap();
        assert_eq!(
            slots_restored.electrical.load_power_w, 3000.0,
            "restored runtime multiplier must persist and the transient PowerSetpoint must clear"
        );

        // Reset keeps the persistent multiplier; init resets it.
        restored.reset_stochastic_state();
        restored
            .apply_control(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::On,
            })
            .unwrap();
        let mut slots_reset = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env_active, Duration::from_secs(60), &mut slots_reset)
            .unwrap();
        assert_eq!(slots_reset.electrical.load_power_w, 3000.0);
        restored.init(&config, &env).unwrap();
        restored
            .apply_control(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::On,
            })
            .unwrap();
        let mut slots_reinit = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env_active, Duration::from_secs(60), &mut slots_reinit)
            .unwrap();
        assert_eq!(slots_reinit.electrical.load_power_w, 1500.0);
    }

    #[test]
    fn wet_appliance_runtime_multiplier_persists_until_full_init() {
        let mut config = wet_config("wet_checkpoint", "Clothes Washer", 1.0);
        config
            .test_extras_mut()
            .insert("event_window_source".to_string(), "constant".into());
        config
            .test_extras_mut()
            .insert("event_probability_source".to_string(), "constant".into());
        config
            .test_extras_mut()
            .insert("event_probability_constant".to_string(), 1.0.into());
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut source = WetAppliance::new(config.clone(), "Clothes Washer");
        source.init(&config, &env).unwrap();
        source
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        let mut slots = PortSlots::from_declarations(source.ports());
        source
            .step(&env, Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(slots.electrical.load_power_w, 1000.0);
        assert_eq!(<WetAppliance as Equipment>::checkpoint_version(), 5);
        let blob = source.save_state().unwrap();

        let mut restored = WetAppliance::new(config.clone(), "Clothes Washer");
        restored.init(&config, &env).unwrap();
        restored.load_state(&blob).unwrap();
        let mut slots_restored = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env, Duration::from_secs(60), &mut slots_restored)
            .unwrap();
        assert_eq!(
            slots_restored.electrical.load_power_w, 2400.0,
            "the restored multiplier applies to the next cycle phase"
        );

        restored.reset_stochastic_state();
        restored
            .apply_control(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::On,
            })
            .unwrap();
        let mut slots_reset = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env, Duration::from_secs(60), &mut slots_reset)
            .unwrap();
        assert_eq!(
            slots_reset.electrical.load_power_w, 1000.0,
            "stochastic reset must preserve the latched multiplier"
        );

        restored.init(&config, &env).unwrap();
        restored
            .apply_control(&ControlSignal::ModeOverride {
                mode: hares_types::OperatingMode::On,
            })
            .unwrap();
        let mut slots_reinit = PortSlots::from_declarations(restored.ports());
        restored
            .step(&env, Duration::from_secs(60), &mut slots_reinit)
            .unwrap();
        assert_eq!(
            slots_reinit.electrical.load_power_w, 500.0,
            "full init must restore the default multiplier"
        );
    }

    #[test]
    fn event_load_runtime_usage_multiplier_expected_mean_and_overflow() {
        for (is_wet, mut config) in [
            (false, event_config("mean_event", "EventBasedLoad")),
            (true, wet_config("mean_wet", "Clothes Washer", 1.0)),
        ] {
            config.test_extras_mut().insert(
                KEY_EVENT_POWER_W_SERIES.to_string(),
                crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
            );
            let env = base_env();
            let expected_for = |multiplier: f64| {
                if is_wet {
                    let mut eq = WetAppliance::new(config.clone(), "Clothes Washer");
                    eq.init(&config, &env).unwrap();
                    eq.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                        .unwrap();
                    eq.expected_mean_power_w()
                } else {
                    let mut eq = EventBasedLoad::new(config.clone());
                    eq.init(&config, &env).unwrap();
                    eq.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                        .unwrap();
                    eq.expected_mean_power_w()
                }
            };
            assert_eq!(expected_for(0.0), Some(crate::ExpectedMeanPower::W(0.0)));
            assert_eq!(expected_for(1.0), Some(crate::ExpectedMeanPower::W(1500.0)));
            assert_eq!(expected_for(2.0), Some(crate::ExpectedMeanPower::W(3000.0)));
            assert_eq!(expected_for(f64::MAX), None);
        }

        // Gas-fired event and wet appliances draw combustion fuel rather than
        // electric power, so their expected electric mean stays 0.0 regardless
        // of replay wattage or runtime usage multiplier.
        for (is_wet, mut config) in [
            (false, gas_event_config("gas_mean_event")),
            (true, gas_wet_config("gas_mean_wet")),
        ] {
            config.test_extras_mut().insert(
                KEY_EVENT_POWER_W_SERIES.to_string(),
                crate::config::ConfigValue::FloatArray(vec![0.0, 2000.0, 4000.0, 0.0]),
            );
            let env = base_env();
            for multiplier in [0.0, 1.0, 2.5, f64::MAX] {
                let expected = if is_wet {
                    let mut eq = WetAppliance::new(config.clone(), "Clothes Dryer");
                    eq.init(&config, &env).unwrap();
                    eq.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                        .unwrap();
                    eq.expected_mean_power_w()
                } else {
                    let mut eq = EventBasedLoad::new(config.clone());
                    eq.init(&config, &env).unwrap();
                    eq.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                        .unwrap();
                    eq.expected_mean_power_w()
                };
                assert_eq!(
                    expected,
                    Some(crate::ExpectedMeanPower::W(0.0)),
                    "non-electric load (is_wet={is_wet}, multiplier={multiplier}) must report 0 W expected electric power"
                );
            }
        }
    }

    #[test]
    fn event_load_runtime_usage_multiplier_overflow_fails_before_port_writes() {
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        let mut event_config = event_config("overflow_event", "EventBasedLoad");
        event_config
            .test_extras_mut()
            .insert("event_window_source".to_string(), "constant".into());
        event_config
            .test_extras_mut()
            .insert("event_probability_source".to_string(), "constant".into());
        event_config
            .test_extras_mut()
            .insert("event_probability_constant".to_string(), 1.0.into());
        let mut event = EventBasedLoad::new(event_config.clone());
        event.init(&event_config, &env).unwrap();
        event
            .apply_control(&ControlSignal::UsageMultiplier {
                multiplier: f64::MAX,
            })
            .unwrap();
        let mut slots = PortSlots::from_declarations(event.ports());
        assert!(
            event
                .step(&env, Duration::from_secs(60), &mut slots)
                .is_err()
        );
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.fuel.get(FuelType::Gas), 0.0);

        let mut wet_config = wet_config("overflow_wet", "Clothes Washer", 1.0);
        wet_config
            .test_extras_mut()
            .insert("event_window_source".to_string(), "constant".into());
        wet_config
            .test_extras_mut()
            .insert("event_probability_source".to_string(), "constant".into());
        wet_config
            .test_extras_mut()
            .insert("event_probability_constant".to_string(), 1.0.into());
        let mut wet = WetAppliance::new(wet_config.clone(), "Clothes Washer");
        wet.init(&wet_config, &env).unwrap();
        wet.apply_control(&ControlSignal::UsageMultiplier {
            multiplier: f64::MAX,
        })
        .unwrap();
        let mut slots = PortSlots::from_declarations(wet.ports());
        assert!(wet.step(&env, Duration::from_secs(60), &mut slots).is_err());
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.fuel.get(FuelType::Gas), 0.0);
    }

    #[test]
    fn event_loads_reject_thermal_gain_overflow_before_any_port_write() {
        let mut event_config = event_config("thermal_overflow_event", "EventBasedLoad");
        {
            let extras = event_config.test_extras_mut();
            extras.insert("active_power_w".to_string(), (f64::MAX / 2.0).into());
            extras.insert("event_window_source".to_string(), "constant".into());
            extras.insert("event_probability_source".to_string(), "constant".into());
            extras.insert("event_probability_constant".to_string(), 1.0.into());
            extras.insert("sensible_gain_fraction".to_string(), (1.0 + 5e-10).into());
            extras.insert("latent_gain_fraction".to_string(), 0.0.into());
        }
        let event = Box::new(EventBasedLoad::new(event_config.clone()));

        let mut wet_config = wet_config("thermal_overflow_wet", "Clothes Washer", 1.0);
        {
            let extras = wet_config.test_extras_mut();
            extras.insert("phase_0_power_w".to_string(), (f64::MAX / 2.0).into());
            extras.insert("event_window_source".to_string(), "constant".into());
            extras.insert("event_probability_source".to_string(), "constant".into());
            extras.insert("event_probability_constant".to_string(), 1.0.into());
            extras.insert("sensible_gain_fraction".to_string(), (1.0 + 5e-10).into());
            extras.insert("latent_gain_fraction".to_string(), 0.0.into());
        }
        let wet = Box::new(WetAppliance::new(wet_config.clone(), "Clothes Washer"));

        let cases: [(EquipmentConfig, Box<dyn Equipment>); 2] =
            [(event_config, event), (wet_config, wet)];
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);
        for (config, mut eq) in cases {
            eq.init(&config, &env).unwrap();
            eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
                .unwrap();
            let mut slots = PortSlots::from_declarations(eq.ports());

            eq.step(&env, Duration::from_secs(60), &mut slots)
                .expect_err("thermal gain overflow must reject the step");

            assert_eq!(slots.electrical.load_power_w, 0.0);
            assert!(slots.thermal.iter().all(|slot| {
                slot.sensible_gain_w == 0.0
                    && slot.radiant_gain_w == 0.0
                    && slot.latent_gain_w == 0.0
                    && slot.shortwave_gain_w == 0.0
            }));
        }
    }

    #[test]
    fn gas_event_loads_reject_runtime_multiplier_overflow_before_fuel_writes() {
        let event_config = gas_event_config("gas_overflow_event");
        let event = Box::new(EventBasedLoad::new(event_config.clone()));
        let wet_config = gas_wet_config("gas_overflow_wet");
        let wet = Box::new(WetAppliance::new(wet_config.clone(), "Clothes Dryer"));
        let cases: [(EquipmentConfig, Box<dyn Equipment>); 2] =
            [(event_config, event), (wet_config, wet)];
        let mut env = base_env();
        set_schedule_payload(&mut env, vec![1.0, 1.0]);

        for (config, mut eq) in cases {
            eq.init(&config, &env).unwrap();
            eq.apply_control(&ControlSignal::UsageMultiplier {
                multiplier: f64::MAX,
            })
            .unwrap();
            let mut slots = PortSlots::from_declarations(eq.ports());

            eq.step(&env, Duration::from_secs(60), &mut slots)
                .expect_err("gas draw overflow must reject the step");

            assert_eq!(slots.electrical.load_power_w, 0.0);
            assert_eq!(slots.fuel.get(FuelType::Gas), 0.0);
            assert!(slots.thermal.iter().all(|slot| {
                slot.sensible_gain_w == 0.0
                    && slot.radiant_gain_w == 0.0
                    && slot.latent_gain_w == 0.0
                    && slot.shortwave_gain_w == 0.0
            }));
        }
    }
}
