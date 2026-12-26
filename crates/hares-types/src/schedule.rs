use std::sync::Arc;

use chrono::{Datelike, Timelike, Weekday};
use rand::SeedableRng;
use rand::distr::Distribution;
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

use crate::{DomainId, EnvironmentState, HaresError};

/// Which days a [`TimeWindow`] applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DayFilter {
    /// Every day of the week.
    Any,
    /// Monday through Friday.
    Weekdays,
    /// Saturday and Sunday.
    Weekends,
    /// A specific day of the week.
    Day(Weekday),
}

impl DayFilter {
    /// Returns `true` if `weekday` is matched by this filter.
    pub fn matches(self, weekday: Weekday) -> bool {
        match self {
            Self::Any => true,
            Self::Weekdays => !matches!(weekday, Weekday::Sat | Weekday::Sun),
            Self::Weekends => matches!(weekday, Weekday::Sat | Weekday::Sun),
            Self::Day(d) => weekday == d,
        }
    }
}

/// A time-of-day window with an associated value.
///
/// Times are expressed as minutes from midnight.
/// `start_minute` is in `0..1440`, `end_minute` is in `0..=1440`.
/// The range is half-open: `[start, end)`.
/// `end_minute = 1440` represents end-of-day (24:00), allowing a full-day
/// window as `(0, 1440)`.
///
/// If `start_minute > end_minute` the window wraps across midnight
/// (e.g. 22:00–06:00 → `start_minute: 1320, end_minute: 360`).
/// For midnight-wrapping windows with a day-specific filter, the post-midnight
/// portion matches the *next* calendar day (e.g. `Day(Mon), 1320, 360` matches
/// Monday 22:00–23:59 and Tuesday 00:00–05:59).
///
/// `start_minute == end_minute` is invalid and will panic in debug builds.
///
/// When used inside [`ScheduleSource::TimeWindows`], windows are evaluated in
/// declaration order and the first match wins. Overlapping windows are allowed
/// -- use ordering to express priority.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeWindow {
    pub day: DayFilter,
    pub start_minute: u16,
    pub end_minute: u16,
    pub value: f64,
    /// Optional per-window noise. When set, `value` is the center and the
    /// result is sampled from the distribution each call. When `None`,
    /// `value` is returned exactly (current behavior, zero-cost).
    pub noise: Option<DistributionKind>,
    /// Post-noise output floor. Prevents nonsensical values (e.g., negative
    /// miles driven from Gaussian noise on a small mean).
    pub min_value: Option<f64>,
    /// Post-noise output ceiling.
    pub max_value: Option<f64>,
}

impl TimeWindow {
    /// Create a new time window.
    ///
    /// `start_minute` must be in `0..1440`, `end_minute` in `0..=1440`.
    /// `start_minute == end_minute` panics in debug (zero-width window never matches).
    pub fn new(day: DayFilter, start_minute: u16, end_minute: u16, value: f64) -> Self {
        debug_assert!(start_minute < 1440, "start_minute out of range");
        debug_assert!(end_minute <= 1440, "end_minute out of range");
        debug_assert!(
            start_minute != end_minute,
            "zero-width window never matches; use default instead"
        );
        Self {
            day,
            start_minute,
            end_minute,
            value,
            noise: None,
            min_value: None,
            max_value: None,
        }
    }

    /// Create a time window with additive noise and optional clamping.
    ///
    /// `value` becomes the center of the distribution. The `noise` distribution
    /// should typically have `mean: 0.0` (for Gaussian) so that `value` is the
    /// true center; the `mean` field of the distribution acts as an additional
    /// additive offset. The noise is added to produce the final result, then
    /// clamped to `[min_value, max_value]`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if the distribution parameters are invalid.
    pub fn with_noise(
        day: DayFilter,
        start_minute: u16,
        end_minute: u16,
        value: f64,
        noise: DistributionKind,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Self {
        debug_assert!(start_minute < 1440, "start_minute out of range");
        debug_assert!(end_minute <= 1440, "end_minute out of range");
        debug_assert!(
            start_minute != end_minute,
            "zero-width window never matches; use default instead"
        );
        debug_assert!(
            noise.validate().is_ok(),
            "invalid distribution params: {:?}",
            noise.validate().unwrap_err()
        );
        Self {
            day,
            start_minute,
            end_minute,
            value,
            noise: Some(noise),
            min_value,
            max_value,
        }
    }

    /// Does this window contain the given day and minute-of-day?
    pub fn contains(&self, weekday: Weekday, minute_of_day: u16) -> bool {
        if self.start_minute < self.end_minute {
            // Normal window: [start, end) on the anchor day
            self.day.matches(weekday)
                && minute_of_day >= self.start_minute
                && minute_of_day < self.end_minute
        } else {
            // Midnight-wrapping window: [start, 1440) on anchor day
            //                           ∪ [0, end) on the following day
            if minute_of_day >= self.start_minute {
                self.day.matches(weekday)
            } else if minute_of_day < self.end_minute {
                self.day.matches(weekday.pred())
            } else {
                false
            }
        }
    }
}

/// The day-of-year (1-based) a 365-day annual schedule's row for `date`'s
/// step is indexed by.
///
/// The schedule columns and the unavailable-period dates live on a
/// non-leap calendar (the generated timestamps use 2007), while a
/// simulation's timestamps can fall in a leap year. In a leap year, dates
/// after Feb 29 shift one day back so the row lookup lands on the row
/// whose data the step reads, and Feb 29 itself maps to the Mar 1 slot.
/// The weather-year rule (the calendar-date addressing) keeps the two in
/// step: over a typical file without Feb 29 records the day is not
/// simulated at all (no step reads a Feb 29 slot, so the sharing never
/// fires); a typical file that has Feb 29 records is read by a leap-year
/// run, and that day's schedule row is the Mar 1 slot this function
/// names. Every calendar-day comparison against a schedule row goes
/// through this, so the mapping stays in one place.
#[must_use]
pub fn schedule_day_ordinal<T: Datelike>(date: &T) -> u32 {
    let ordinal = date.ordinal();
    let year = date.year();
    let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    if is_leap && ordinal > 60 {
        ordinal - 1
    } else {
        ordinal
    }
}

/// Canonical domain id of the schedule payload's slot in `EnvironmentState.domains`.
pub const SCHEDULE_DOMAIN_ID: DomainId = DomainId(u16::MAX);

/// Out-of-range index behavior for schedule-backed sources.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoundaryPolicy {
    /// Clamp indices to the first/last valid sample.
    #[default]
    Clamp,
    /// Wrap indices modulo the source length.
    Wrap,
    /// Return an error when the index is out-of-bounds.
    Error,
}

/// The raw serde shape of [`DistributionKind`]: the same externally tagged
/// variants, deserialized with `deny_unknown_fields` and then run through
/// [`DistributionKind`]'s `TryFrom` so a malformed parameter set fails at the
/// parse boundary instead of reaching sampling.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum RawDistributionKind {
    Gaussian { mean: f64, std_dev: f64 },
    Uniform { low: f64, high: f64 },
    LogNormal { mu: f64, sigma: f64 },
    Exponential { lambda: f64 },
    Poisson { lambda: f64 },
    Bernoulli { p: f64 },
}

impl TryFrom<RawDistributionKind> for DistributionKind {
    type Error = HaresError;

    fn try_from(raw: RawDistributionKind) -> Result<Self, Self::Error> {
        let kind = match raw {
            RawDistributionKind::Gaussian { mean, std_dev } => Self::Gaussian { mean, std_dev },
            RawDistributionKind::Uniform { low, high } => Self::Uniform { low, high },
            RawDistributionKind::LogNormal { mu, sigma } => Self::LogNormal { mu, sigma },
            RawDistributionKind::Exponential { lambda } => Self::Exponential { lambda },
            RawDistributionKind::Poisson { lambda } => Self::Poisson { lambda },
            RawDistributionKind::Bernoulli { p } => Self::Bernoulli { p },
        };
        kind.validate()?;
        Ok(kind)
    }
}

/// Parameters for a specific probability distribution.
///
/// Deserialization is routed through a private raw mirror so invalid
/// parameters fail at the parse boundary; [`DistributionKind::validate`]
/// remains the single owner of the acceptance rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawDistributionKind")]
pub enum DistributionKind {
    /// Gaussian (normal): result = mean + std_dev × N(0,1).
    Gaussian { mean: f64, std_dev: f64 },
    /// Uniform: result ~ U(low, high).
    Uniform { low: f64, high: f64 },
    /// Log-normal: result ~ LogNormal(mu, sigma) where mu/sigma parameterise
    /// the underlying normal distribution.
    LogNormal { mu: f64, sigma: f64 },
    /// Exponential: result ~ Exp(lambda), mean = 1/lambda.
    Exponential { lambda: f64 },
    /// Poisson: result = Poisson(lambda) cast to f64.
    Poisson { lambda: f64 },
    /// Bernoulli: result is 1.0 with probability p, else 0.0.
    Bernoulli { p: f64 },
}

impl DistributionKind {
    /// Validate that the distribution parameters are well-formed.
    pub fn validate(&self) -> Result<(), HaresError> {
        match self {
            Self::Gaussian { mean, std_dev }
                if !mean.is_finite() || !std_dev.is_finite() || *std_dev < 0.0 =>
            {
                Err(HaresError::Equipment(
                    "Gaussian requires finite mean and non-negative finite std_dev".into(),
                ))
            }
            Self::Uniform { low, high } if !low.is_finite() || !high.is_finite() || low >= high => {
                Err(HaresError::Equipment(format!(
                    "Uniform requires finite low < high, got {low}, {high}"
                )))
            }
            Self::LogNormal { mu, sigma }
                if !mu.is_finite() || !sigma.is_finite() || *sigma <= 0.0 =>
            {
                Err(HaresError::Equipment(
                    "LogNormal requires finite mu and positive finite sigma".into(),
                ))
            }
            Self::Exponential { lambda } if !lambda.is_finite() || *lambda <= 0.0 => Err(
                HaresError::Equipment("Exponential requires positive finite lambda".into()),
            ),
            Self::Poisson { lambda } if !lambda.is_finite() || *lambda <= 0.0 => Err(
                HaresError::Equipment("Poisson requires positive finite lambda".into()),
            ),
            Self::Bernoulli { p } if !p.is_finite() || !(0.0..=1.0).contains(p) => Err(
                HaresError::Equipment(format!("Bernoulli requires finite p in [0, 1], got {p}")),
            ),
            _ => Ok(()),
        }
    }

    /// Draw a single sample from this distribution using the given RNG.
    ///
    /// Validation runs before any RNG draw: a direct-Rust instance carrying
    /// invalid parameters fails without consuming RNG state, and a valid draw
    /// is bitwise identical to the pre-validation sequence.
    #[expect(
        clippy::disallowed_types,
        reason = "remaining stochastic-sampling residual: replacing rand_distr's samplers changes the seeded ChaCha8 draw stream"
    )]
    pub fn sample(&self, rng: &mut ChaCha8Rng) -> Result<f64, HaresError> {
        self.validate()?;
        match self {
            // StandardNormal is a unit struct value expression, so
            // clippy::disallowed_types does not flag it; it belongs to the same
            // remaining stochastic-sampling residual as the guarded samplers below.
            Self::Gaussian { mean, std_dev } => {
                let z: f64 = rand_distr::StandardNormal.sample(rng);
                Ok(mean + std_dev * z)
            }
            Self::Uniform { low, high } => rand::distr::Uniform::new(*low, *high)
                .map(|d| d.sample(rng))
                .map_err(|e| HaresError::Equipment(format!("invalid Uniform params: {e}"))),
            Self::LogNormal { mu, sigma } => rand_distr::LogNormal::new(*mu, *sigma)
                .map(|d| d.sample(rng))
                .map_err(|e| HaresError::Equipment(format!("invalid LogNormal params: {e}"))),
            Self::Exponential { lambda } => rand_distr::Exp::new(*lambda)
                .map(|d| d.sample(rng))
                .map_err(|e| HaresError::Equipment(format!("invalid Exponential params: {e}"))),
            Self::Poisson { lambda } => {
                // Poisson samples are already integer-valued f64 (e.g. 3.0, not 3.01).
                rand_distr::Poisson::new(*lambda)
                    .map(|d: rand_distr::Poisson<f64>| d.sample(rng))
                    .map_err(|e| HaresError::Equipment(format!("invalid Poisson params: {e}")))
            }
            Self::Bernoulli { p } => rand::distr::Bernoulli::new(*p)
                .map(|d| if d.sample(rng) { 1.0 } else { 0.0 })
                .map_err(|e| HaresError::Equipment(format!("invalid Bernoulli params: {e}"))),
        }
    }

    /// Analytical mean of the distribution.
    pub fn mean(&self) -> f64 {
        match self {
            Self::Gaussian { mean, .. } => *mean,
            Self::Uniform { low, high } => (low + high) / 2.0,
            Self::LogNormal { mu, sigma } => libm::exp(*mu + sigma * sigma / 2.0),
            Self::Exponential { lambda } => 1.0 / lambda,
            Self::Poisson { lambda } => *lambda,
            Self::Bernoulli { p } => *p,
        }
    }
}

/// Shared RNG state for stochastic schedule sources.
#[derive(Clone, Debug)]
pub struct StochasticState {
    pub seed: [u8; 32],
    pub draw_count: u64,
    pub rng: ChaCha8Rng,
}

impl StochasticState {
    pub fn new(seed: [u8; 32]) -> Self {
        Self {
            seed,
            draw_count: 0,
            rng: ChaCha8Rng::from_seed(seed),
        }
    }

    pub fn reset(&mut self) {
        self.rng = ChaCha8Rng::from_seed(self.seed);
        self.draw_count = 0;
    }
}

impl PartialEq for StochasticState {
    fn eq(&self, other: &Self) -> bool {
        self.seed == other.seed && self.draw_count == other.draw_count
    }
}

/// Hot-water draw metadata a wet appliance carries for roster reconciliation.
/// The values come from the equipment config, so a specless trait-object
/// appliance does not have to borrow another dwelling's defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WetApplianceScheduleInfo {
    /// Daily hot-water volume [m^3/day]. Zero means no appliance draw.
    pub daily_hot_water_m3: f64,
    /// Whether the appliance is shared by the building's water heaters.
    pub is_shared_appliance: bool,
    /// Optional attached water-heating system identifier.
    pub attached_water_heating_system_id: Option<String>,
    /// Whether a shared appliance has its own hot-water distribution system.
    pub attached_hot_water_distribution: bool,
}

/// Hot-water schedule metadata a water heater carries for roster
/// reconciliation. The values come from the equipment's own initialized
/// configuration, so a specless trait-object heater does not have to borrow
/// another dwelling's spec.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaterHeaterScheduleInfo {
    /// Canonical water-heater equipment class.
    pub class: String,
    /// Equipment instance name used in diagnostics.
    pub instance_name: String,
    /// Hot supply temperature [°C] the draw mass conversion uses.
    pub hot_supply_temp_c: f64,
    /// Share of the home's DHW load served by this heater.
    pub fraction_dhw_load_served: f64,
    /// Optional HPXML water-heating system identifier.
    pub system_id: Option<String>,
    /// Schedule column holding the wet-appliance appliance draw, when the
    /// heater was initialized with a column-referenced source.
    pub appliance_draw_column_index: Option<usize>,
}

/// One schedule-column index move applied when retained equipment rejoins a
/// dwelling: the old index is replaced by the new index in every schedule
/// source the equipment holds. Named fields keep the direction unambiguous.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduleColumnRemap {
    /// The column index the equipment was configured with.
    pub from: usize,
    /// The column index now carrying the same source data.
    pub to: usize,
}

/// A lazily-evaluated source for schedule values.
#[non_exhaustive]
#[derive(Clone, Debug)]
// value_at reads the profile arrays every step; boxing them would add a pointer chase to each read.
#[allow(clippy::large_enum_variant)]
pub enum ScheduleSource {
    /// Fixed scalar value.
    Constant(f64),
    /// 24-hour weekday/weekend profile with monthly scaling and maximum value.
    DailyProfile {
        weekday: [f64; 24],
        weekend: [f64; 24],
        month_multipliers: [f64; 12],
        max_value: f64,
    },
    /// Column index in the schedule custom-domain payload.
    ColumnRef {
        col_idx: usize,
        boundary: BoundaryPolicy,
    },
    /// Solar-aware profile scaled by monthly multipliers and maximum value.
    ///
    /// Three-phase day model based on solar altitude:
    /// - **Daytime**: solar altitude > `dusk_altitude_threshold_deg`
    /// - **Evening/dusk**: solar altitude ≤ dusk threshold AND > `dawn_altitude_threshold_deg`
    /// - **Overnight**: solar altitude ≤ `dawn_altitude_threshold_deg`
    ///
    /// Typical thresholds: dusk = 0.0° (geometric sunset), dawn = -6.0° (civil twilight).
    /// Setting both to the same value collapses to a two-phase day/night model.
    SolarAware {
        daytime_fraction: f64,
        evening_fraction: f64,
        overnight_fraction: f64,
        month_multipliers: [f64; 12],
        max_value: f64,
        dusk_altitude_threshold_deg: f64,
        /// Solar altitude threshold below which "evening" becomes "overnight".
        /// Typically a negative value (e.g. -6.0 for civil twilight).
        dawn_altitude_threshold_deg: f64,
    },
    /// Stateful pseudo-random source, deterministic by `seed` + call order.
    Stochastic {
        kind: DistributionKind,
        seed: [u8; 32],
        draw_count: u64,
        rng: ChaCha8Rng,
        clamp_min: Option<f64>,
        clamp_max: Option<f64>,
    },
    /// Shared data with cursor-based advancement.
    Shared {
        data: Arc<[f64]>,
        cursor: usize,
        boundary: BoundaryPolicy,
    },
    /// Window-based lookup by day-of-week and time-of-day.
    ///
    /// Windows are evaluated in order; **the first matching window wins**.
    /// Overlapping windows are permitted -- use ordering to express priority
    /// (e.g. place a day-specific override before a broad weekday catch-all).
    ///
    /// If no window matches, `default` is used. If `default` is `None`
    /// and nothing matches, an error is returned.
    TimeWindows {
        windows: Vec<TimeWindow>,
        default: Option<f64>,
        /// Seeded RNG for windows with noise. `None` when all windows are
        /// deterministic (zero-cost -- no RNG allocated).
        rng_state: Option<Box<StochasticState>>,
    },
}

/// A captured schedule source's mutable position: the state a checkpoint
/// or a warm-up boundary carries so the source's next draw lands where the
/// captured run's would. Stateless sources carry the `Stateless` record,
/// so a snapshot field reads the same on every source shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScheduleSourceState {
    Stateless,
    Stochastic {
        draw_count: u64,
    },
    Shared {
        cursor: usize,
    },
    /// TimeWindows with noisy windows: the RNG word position is saved
    /// directly because replay is impossible (the distribution sampled
    /// varies per matching window).
    NoisyTimeWindows {
        draw_count: u64,
        rng_word_pos: u128,
    },
}

impl ScheduleSource {
    /// The source's mutable position, captured for a checkpoint or a
    /// warm-up boundary.
    #[must_use]
    pub fn capture_state(&self) -> ScheduleSourceState {
        match self {
            Self::Shared { cursor, .. } => ScheduleSourceState::Shared { cursor: *cursor },
            Self::Stochastic { draw_count, .. } => ScheduleSourceState::Stochastic {
                draw_count: *draw_count,
            },
            Self::TimeWindows { rng_state, .. } => match rng_state.as_ref() {
                Some(st) => ScheduleSourceState::NoisyTimeWindows {
                    draw_count: st.draw_count,
                    rng_word_pos: st.rng.get_word_pos(),
                },
                None => ScheduleSourceState::Stateless,
            },
            Self::Constant(_)
            | Self::DailyProfile { .. }
            | Self::ColumnRef { .. }
            | Self::SolarAware { .. } => ScheduleSourceState::Stateless,
        }
    }

    /// Restores a captured position: the source's next draw lands where
    /// the captured run's would. A mismatch between the saved state's
    /// variant and the source's own is an error naming the shapes, never a
    /// silent position loss.
    ///
    /// # Errors
    ///
    /// [`HaresError::Equipment`] when the saved state names a kind this
    /// source is not (`NoisyTimeWindows` state into a source without an
    /// RNG, a `Shared` cursor into a non-shared source), or a stochastic
    /// replay draw fails its distribution's validation.
    pub fn restore_state(&mut self, saved: &ScheduleSourceState) -> Result<(), HaresError> {
        match (self, saved) {
            (Self::Shared { cursor, .. }, ScheduleSourceState::Shared { cursor: saved }) => {
                *cursor = *saved;
                Ok(())
            }
            (
                Self::Stochastic {
                    kind,
                    seed,
                    draw_count,
                    rng,
                    ..
                },
                ScheduleSourceState::Stochastic {
                    draw_count: target_draw_count,
                },
            ) => {
                // Re-seed and replay draws to advance the RNG to the correct
                // state. This is safe for all distribution kinds regardless of
                // per-draw RNG word consumption (e.g. Poisson uses rejection
                // sampling).
                *rng = ChaCha8Rng::from_seed(*seed);
                for _ in 0..*target_draw_count {
                    kind.sample(rng)?;
                }
                *draw_count = *target_draw_count;
                Ok(())
            }
            (
                Self::TimeWindows { rng_state, .. },
                ScheduleSourceState::NoisyTimeWindows {
                    draw_count,
                    rng_word_pos,
                },
            ) => {
                let st = rng_state.as_mut().ok_or_else(|| {
                    HaresError::Equipment(
                        "checkpoint contains NoisyTimeWindows state but source has no rng_state"
                            .into(),
                    )
                })?;
                // Restore RNG to exact position via word-level seek.
                // Replay isn't possible because the distribution sampled
                // varies per matching window at each timestep.
                st.rng = ChaCha8Rng::from_seed(st.seed);
                st.rng.set_word_pos(*rng_word_pos);
                st.draw_count = *draw_count;
                Ok(())
            }
            (
                Self::Constant(_)
                | Self::DailyProfile { .. }
                | Self::ColumnRef { .. }
                | Self::SolarAware { .. },
                ScheduleSourceState::Stateless,
            ) => Ok(()),
            (Self::TimeWindows { .. }, ScheduleSourceState::Stateless) => {
                // A TimeWindows source without noise is stateless; one with
                // noise never captures Stateless. Restore nothing.
                Ok(())
            }
            (source, saved) => Err(HaresError::Equipment(format!(
                "schedule source state mismatch: the saved state is {saved:?} but the live \
                 source is a {:?} source",
                source.kind_name()
            ))),
        }
    }

    /// Re-keys this source to `seed` and rewinds it to its start: the
    /// stochastic generators take the caller's key (the derivation the
    /// source's builder applied), draw counters at zero. Stateless sources
    /// are unchanged; a shared source's cursor rewinds.
    pub fn rederive(&mut self, seed: [u8; 32]) {
        match self {
            Self::Stochastic {
                seed: source_seed,
                draw_count,
                rng,
                ..
            } => {
                *source_seed = seed;
                *draw_count = 0;
                *rng = ChaCha8Rng::from_seed(seed);
            }
            Self::TimeWindows { rng_state, .. } => {
                if let Some(st) = rng_state.as_mut() {
                    st.seed = seed;
                    st.reset();
                }
            }
            Self::Shared { cursor, .. } => *cursor = 0,
            Self::Constant(_)
            | Self::DailyProfile { .. }
            | Self::ColumnRef { .. }
            | Self::SolarAware { .. } => {}
        }
    }

    /// The source kind's name, for error messages.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Constant(_) => "constant",
            Self::DailyProfile { .. } => "daily profile",
            Self::ColumnRef { .. } => "column reference",
            Self::SolarAware { .. } => "solar aware",
            Self::Stochastic { .. } => "stochastic",
            Self::Shared { .. } => "shared",
            Self::TimeWindows { .. } => "time windows",
        }
    }

    /// The literal values this source's shape declares, in Celsius where
    /// the source carries setpoints, for callers that sweep a plausibility
    /// band over a source (the thermostat FSM's setpoint band is the
    /// user). The match is exhaustive over the enum's own variants, so a
    /// variant added here fails to compile until its author states which
    /// of its values the sweep reads: a [`ScheduleSource::ColumnRef`]
    /// declares none (its column is swept whole where the column
    /// resolves), and a [`ScheduleSource::Stochastic`] or
    /// [`ScheduleSource::Shared`] source declares none (no literal).
    /// The scaling fields (`month_multipliers`, `max_value`) are not
    /// returned: every setpoint source ships them at the identity, the
    /// read-time value is the declared literal.
    pub fn declared_literal_values(&self) -> Vec<f64> {
        match self {
            Self::Constant(value) => vec![*value],
            Self::DailyProfile {
                weekday, weekend, ..
            } => weekday.iter().chain(weekend.iter()).copied().collect(),
            Self::ColumnRef { .. } | Self::Stochastic { .. } | Self::Shared { .. } => Vec::new(),
            Self::SolarAware {
                daytime_fraction,
                evening_fraction,
                overnight_fraction,
                ..
            } => vec![*daytime_fraction, *evening_fraction, *overnight_fraction],
            Self::TimeWindows {
                windows, default, ..
            } => {
                let mut values: Vec<f64> = windows.iter().map(|w| w.value).collect();
                if let Some(value) = default {
                    values.push(*value);
                }
                values
            }
        }
    }
}

/// Serde-friendly schedule config representation for typed equipment configs.
///
/// This is the canonical persisted form used in config payloads; runtime code
/// converts it into [`ScheduleSource`] via [`ScheduleSourceConfig::into_runtime`].
///
/// `deny_unknown_fields` rejects a mistyped key on every struct variant. The
/// tuple variant [`ScheduleSourceConfig::Constant`] carries no named fields, so
/// the attribute cannot guard it: internally tagged serialization cannot
/// represent a bare primitive, and the variant is not a valid persisted
/// payload. Constant sources are built directly as [`ScheduleSource::Constant`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
// Mirrors ScheduleSource variant for variant, so into_runtime moves the arrays without allocating.
#[allow(clippy::large_enum_variant)]
pub enum ScheduleSourceConfig {
    Constant(f64),
    DailyProfile {
        weekday: [f64; 24],
        weekend: [f64; 24],
        #[serde(default = "default_month_multipliers")]
        month_multipliers: [f64; 12],
        #[serde(default = "default_max_value")]
        max_value: f64,
    },
    ColumnRef {
        col_idx: usize,
        #[serde(default)]
        boundary: BoundaryPolicy,
    },
    SolarAware {
        daytime_fraction: f64,
        evening_fraction: f64,
        overnight_fraction: f64,
        #[serde(default = "default_month_multipliers")]
        month_multipliers: [f64; 12],
        #[serde(default = "default_max_value")]
        max_value: f64,
        dusk_altitude_threshold_deg: f64,
        dawn_altitude_threshold_deg: f64,
    },
    TimeWindows {
        windows: Vec<TimeWindow>,
        default: Option<f64>,
        #[serde(default)]
        seed: Option<[u8; 32]>,
    },
}

impl ScheduleSourceConfig {
    /// Converts the config into the runtime source.
    ///
    /// `dwelling` is the dwelling's config-stable identity (the building
    /// id the per-dwelling stream derivations key on, as a string) and
    /// `identity` the source's identity within its owner, in the form
    /// `<owner name>:<source role>` (for example
    /// `"Gas Water Heater 1:draw_flow_rate_source"`). The derivation keys
    /// on both, `<dwelling>:<owner name>:<source role>`: HPXML names
    /// equipment by generic type string, so without the dwelling part
    /// every home carrying an identically-configured unspecified-seed
    /// noisy source would derive the same key and draw the same series. A
    /// noisy TimeWindows config with no explicit seed derives its
    /// keystream key from that identity
    /// (`hares_types::rng::schedule_source_key`). An explicit seed always
    /// wins.
    #[must_use]
    pub fn into_runtime(self, dwelling: &str, identity: &str) -> ScheduleSource {
        match self {
            Self::Constant(v) => ScheduleSource::Constant(v),
            Self::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            } => ScheduleSource::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            },
            Self::ColumnRef { col_idx, boundary } => {
                ScheduleSource::ColumnRef { col_idx, boundary }
            }
            Self::SolarAware {
                daytime_fraction,
                evening_fraction,
                overnight_fraction,
                month_multipliers,
                max_value,
                dusk_altitude_threshold_deg,
                dawn_altitude_threshold_deg,
            } => ScheduleSource::SolarAware {
                daytime_fraction,
                evening_fraction,
                overnight_fraction,
                month_multipliers,
                max_value,
                dusk_altitude_threshold_deg,
                dawn_altitude_threshold_deg,
            },
            Self::TimeWindows {
                windows,
                default,
                seed,
            } => {
                let has_noise = windows.iter().any(|w| w.noise.is_some());
                if has_noise {
                    let full_identity = format!("{dwelling}:{identity}");
                    let seed = crate::rng::schedule_source_key(seed, &full_identity);
                    ScheduleSource::noisy_time_windows(windows, default, seed)
                } else {
                    ScheduleSource::TimeWindows {
                        windows,
                        default,
                        rng_state: None,
                    }
                }
            }
        }
    }
}

fn default_month_multipliers() -> [f64; 12] {
    [1.0; 12]
}

fn default_max_value() -> f64 {
    1.0
}

impl PartialEq for ScheduleSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Constant(a), Self::Constant(b)) => a == b,
            (
                Self::DailyProfile {
                    weekday: a_wd,
                    weekend: a_we,
                    month_multipliers: a_mm,
                    max_value: a_max,
                },
                Self::DailyProfile {
                    weekday: b_wd,
                    weekend: b_we,
                    month_multipliers: b_mm,
                    max_value: b_max,
                },
            ) => a_wd == b_wd && a_we == b_we && a_mm == b_mm && a_max == b_max,
            (
                Self::ColumnRef {
                    col_idx: a_idx,
                    boundary: a_boundary,
                },
                Self::ColumnRef {
                    col_idx: b_idx,
                    boundary: b_boundary,
                },
            ) => a_idx == b_idx && a_boundary == b_boundary,
            (
                Self::SolarAware {
                    daytime_fraction: a_day,
                    evening_fraction: a_eve,
                    overnight_fraction: a_overnight,
                    month_multipliers: a_mm,
                    max_value: a_max,
                    dusk_altitude_threshold_deg: a_dusk,
                    dawn_altitude_threshold_deg: a_dawn,
                },
                Self::SolarAware {
                    daytime_fraction: b_day,
                    evening_fraction: b_eve,
                    overnight_fraction: b_overnight,
                    month_multipliers: b_mm,
                    max_value: b_max,
                    dusk_altitude_threshold_deg: b_dusk,
                    dawn_altitude_threshold_deg: b_dawn,
                },
            ) => {
                a_day == b_day
                    && a_eve == b_eve
                    && a_overnight == b_overnight
                    && a_mm == b_mm
                    && a_max == b_max
                    && a_dusk == b_dusk
                    && a_dawn == b_dawn
            }
            (
                Self::Stochastic {
                    kind: a_kind,
                    seed: a_seed,
                    draw_count: a_count,
                    rng: _,
                    clamp_min: a_min,
                    clamp_max: a_max,
                },
                Self::Stochastic {
                    kind: b_kind,
                    seed: b_seed,
                    draw_count: b_count,
                    rng: _,
                    clamp_min: b_min,
                    clamp_max: b_max,
                },
            ) => {
                a_kind == b_kind
                    && a_seed == b_seed
                    && a_count == b_count
                    && a_min == b_min
                    && a_max == b_max
            }
            (
                Self::Shared {
                    data: a_data,
                    cursor: a_cursor,
                    boundary: a_boundary,
                },
                Self::Shared {
                    data: b_data,
                    cursor: b_cursor,
                    boundary: b_boundary,
                },
            ) => a_data == b_data && a_cursor == b_cursor && a_boundary == b_boundary,
            (
                Self::TimeWindows {
                    windows: a_win,
                    default: a_def,
                    rng_state: a_rng,
                },
                Self::TimeWindows {
                    windows: b_win,
                    default: b_def,
                    rng_state: b_rng,
                },
            ) => a_win == b_win && a_def == b_def && a_rng == b_rng,
            _ => false,
        }
    }
}

impl ScheduleSource {
    /// The schedule payload's value at a column index: the read every
    /// per-step column consumer takes. The payload is the environment's
    /// schedule slot's row values, one per column, so `col_idx` is the
    /// column's position in the schedule's own column list; `boundary`
    /// resolves an index past the row's width. A missing slot (an
    /// environment built without a schedule) or a non-finite value is an
    /// error naming the surface: a column a step cannot read is corrupt
    /// input, not the absence of data.
    ///
    /// [`ScheduleSource::ColumnRef`]'s arm delegates here, and the
    /// envelope's scheduled mechanical-ventilation flow reads its
    /// per-step fan rate through the same function, so every column read
    /// carries the same bounds and finiteness contract.
    pub fn schedule_column_value(
        env: &EnvironmentState,
        col_idx: usize,
        boundary: BoundaryPolicy,
    ) -> Result<f64, HaresError> {
        let payload = env
            .domains
            .schedule
            .get()
            .and_then(|d| d.custom_payload.as_ref())
            .ok_or_else(|| {
                HaresError::Equipment(
                    "schedule column read needs the schedule payload, but the environment's \
                     schedule slot holds none"
                        .to_string(),
                )
            })?;
        let idx = resolve_index(col_idx, payload.len(), boundary)?;
        let value = payload[idx];
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "schedule column {col_idx} produced a non-finite value ({value}); \
                 schedule data is corrupt"
            )));
        }
        Ok(value)
    }

    /// Resolve the current value from this source.
    ///
    /// Non-finite values (NaN/±inf) are rejected: every consumer of
    /// schedule data compares or accumulates the value, and a NaN silently
    /// falls out of `> 0.0` comparisons as "no load" — corrupted input
    /// under-reporting consumption with no signal. Rejecting here closes
    /// the class for every source kind and every consumer at once.
    pub fn value_at(&mut self, env: &EnvironmentState) -> Result<f64, HaresError> {
        let value = self.value_at_raw(env)?;
        if !value.is_finite() {
            return Err(HaresError::Equipment(format!(
                "schedule source produced a non-finite value ({value}); \
                 schedule data is corrupt"
            )));
        }
        Ok(value)
    }

    /// True when this source is deterministic and stateless: its value is a
    /// pure function of the environment, never of prior draws or a mutable
    /// cursor, so [`ScheduleSource::value_at_stateless`] can evaluate it
    /// through a shared reference. The deterministic `TimeWindows` shape
    /// (no RNG state and no noisy window) qualifies; either one disqualifies it.
    #[must_use]
    pub fn is_stateless(&self) -> bool {
        match self {
            Self::Constant(_)
            | Self::DailyProfile { .. }
            | Self::ColumnRef { .. }
            | Self::SolarAware { .. } => true,
            // A noisy window needs its rng state; without it the source is
            // malformed and `value_at_stateless` fails closed, so it is not
            // a stateless source.
            Self::TimeWindows {
                windows,
                rng_state: None,
                ..
            } => windows.iter().all(|window| window.noise.is_none()),
            _ => false,
        }
    }

    /// Evaluate a stateless source through a shared reference, validating
    /// the result into the `[0.0, 1.0]` fraction band an operable-window
    /// schedule must lie in.
    ///
    /// The dynamic [`ScheduleSource::ColumnRef`] read is the reason the
    /// band is enforced here rather than only at construction: a schedule
    /// column is external data, and a corrupt value must fail closed
    /// instead of silently clamping into range. The other four stateless
    /// shapes are validated at construction, so this is the single
    /// runtime gate for every one of them.
    ///
    /// # Errors
    ///
    /// [`HaresError::Dwelling`] for a stateful or stochastic source (which
    /// has no pure evaluation), and for a resolved value outside
    /// `[0.0, 1.0]` or non-finite.
    pub fn value_at_stateless(&self, env: &EnvironmentState) -> Result<f64, HaresError> {
        if !self.is_stateless() {
            if let Self::TimeWindows {
                windows,
                rng_state: None,
                ..
            } = self
                && windows.iter().any(|window| window.noise.is_some())
            {
                return Err(HaresError::Dwelling(
                    "time window has noise but no rng_state is set; an operable-window \
                     schedule must be deterministic"
                        .into(),
                ));
            }
            return Err(HaresError::Dwelling(format!(
                "schedule source '{}' is stateful or stochastic and has no stateless \
                 evaluation; an operable-window schedule must be deterministic",
                self.kind_name()
            )));
        }
        let value = self.evaluate_stateless(env)?;
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(HaresError::Dwelling(format!(
                "natural-ventilation schedule value {value} is outside [0, 1]; an \
                 operable-window schedule must be a fraction"
            )));
        }
        Ok(value)
    }

    /// The pure per-kind evaluation shared by [`ScheduleSource::value_at_raw`]
    /// (which delegates its five stateless arms here) and
    /// [`ScheduleSource::value_at_stateless`] (which adds the `[0, 1]`
    /// band). No mutation: a caller needing a mutable source reads it
    /// through `value_at`.
    fn evaluate_stateless(&self, env: &EnvironmentState) -> Result<f64, HaresError> {
        match self {
            Self::Constant(v) => Ok(*v),
            Self::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            } => {
                let now = env.civil_time();
                let hour = now.hour() as usize;
                let month_idx = now.month0() as usize;
                let is_weekend = now.weekday().num_days_from_monday() >= 5;
                let frac = if is_weekend {
                    weekend[hour]
                } else {
                    weekday[hour]
                };
                Ok(frac * month_multipliers[month_idx] * *max_value)
            }
            Self::ColumnRef { col_idx, boundary } => {
                Self::schedule_column_value(env, *col_idx, *boundary)
            }
            Self::SolarAware {
                daytime_fraction,
                evening_fraction,
                overnight_fraction,
                month_multipliers,
                max_value,
                dusk_altitude_threshold_deg,
                dawn_altitude_threshold_deg,
            } => {
                let month_idx = env.civil_time().month0() as usize;
                let sun_alt = env.weather.solar_altitude_deg;

                let frac = if sun_alt > *dusk_altitude_threshold_deg {
                    *daytime_fraction
                } else if sun_alt > *dawn_altitude_threshold_deg {
                    *evening_fraction
                } else {
                    *overnight_fraction
                };

                Ok(frac * month_multipliers[month_idx] * *max_value)
            }
            Self::TimeWindows {
                windows,
                default,
                rng_state: None,
            } => {
                let now = env.civil_time();
                let weekday = now.weekday();
                let minute_of_day = now.hour() as u16 * 60 + now.minute() as u16;
                for w in windows.iter() {
                    if w.contains(weekday, minute_of_day) {
                        if w.noise.is_some() {
                            return Err(HaresError::Equipment(
                                "time window has noise but no rng_state is set".into(),
                            ));
                        }
                        return Ok(w.value);
                    }
                }
                default.ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "no time window matches {} {:02}:{:02} and no default is set",
                        weekday,
                        now.hour(),
                        now.minute(),
                    ))
                })
            }
            other => Err(HaresError::Dwelling(format!(
                "schedule source '{}' is stateful or stochastic and has no stateless \
                 evaluation; an operable-window schedule must be deterministic",
                other.kind_name()
            ))),
        }
    }

    /// Per-source-kind resolution, before the finiteness guard in
    /// [`ScheduleSource::value_at`]. The five stateless arms delegate to
    /// [`ScheduleSource::evaluate_stateless`] so the evaluation logic has
    /// one source of truth.
    fn value_at_raw(&mut self, env: &EnvironmentState) -> Result<f64, HaresError> {
        match self {
            Self::Constant(_)
            | Self::DailyProfile { .. }
            | Self::ColumnRef { .. }
            | Self::SolarAware { .. }
            | Self::TimeWindows {
                rng_state: None, ..
            } => self.evaluate_stateless(env),
            Self::Stochastic {
                kind,
                seed: _,
                draw_count,
                rng,
                clamp_min,
                clamp_max,
            } => {
                let raw = kind.sample(rng)?;
                *draw_count = draw_count.checked_add(1).expect("draw_count overflow");
                let lo = clamp_min.unwrap_or(f64::NEG_INFINITY);
                let hi = clamp_max.unwrap_or(f64::INFINITY);
                Ok(raw.clamp(lo, hi))
            }
            Self::Shared {
                data,
                cursor,
                boundary,
            } => {
                let idx = resolve_index(*cursor, data.len(), *boundary)?;
                let value = data[idx];
                *cursor = cursor.saturating_add(1);
                Ok(value)
            }
            Self::TimeWindows {
                windows,
                default,
                rng_state: rng_state @ Some(_),
            } => {
                let now = env.civil_time();
                let weekday = now.weekday();
                let minute_of_day = now.hour() as u16 * 60 + now.minute() as u16;
                for w in windows.iter() {
                    if w.contains(weekday, minute_of_day) {
                        return resolve_window_value(w, rng_state);
                    }
                }
                default.ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "no time window matches {} {:02}:{:02} and no default is set",
                        weekday,
                        now.hour(),
                        now.minute(),
                    ))
                })
            }
        }
    }

    /// Reset any internal mutable state (for checkpoint restart consistency).
    pub fn reset(&mut self) {
        match self {
            Self::Stochastic {
                seed,
                draw_count,
                rng,
                ..
            } => {
                *rng = ChaCha8Rng::from_seed(*seed);
                *draw_count = 0;
            }
            Self::Shared {
                data: _,
                cursor,
                boundary: _,
            } => {
                *cursor = 0;
            }
            Self::TimeWindows { rng_state, .. } => {
                if let Some(st) = rng_state.as_mut() {
                    st.reset();
                }
            }
            Self::Constant(_)
            | Self::DailyProfile { .. }
            | Self::ColumnRef { .. }
            | Self::SolarAware { .. } => {}
        }
    }
}

impl ScheduleSource {
    /// Approximate statistical mean of this source, computed without mutation.
    ///
    /// Returns the analytical mean for `Constant` and `Shared`.
    /// For `Stochastic`, returns the analytical distribution mean clamped to
    /// `[clamp_min, clamp_max]` -- this is an approximation when clamping is
    /// active (truncated distribution mean differs from clamped analytical mean).
    /// For time-varying sources (`DailyProfile`, `SolarAware`, `TimeWindows`),
    /// returns a representative average (not duration-weighted for `TimeWindows`).
    /// For `ColumnRef`, returns 0 (no data available without environment state).
    pub fn mean(&self) -> f64 {
        match self {
            Self::Constant(v) => *v,
            Self::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            } => {
                // Weighted average: 5 weekday + 2 weekend hours, uniform month.
                let wd_avg: f64 = weekday.iter().sum::<f64>() / 24.0;
                let we_avg: f64 = weekend.iter().sum::<f64>() / 24.0;
                let day_avg = (wd_avg * 5.0 + we_avg * 2.0) / 7.0;
                let month_avg: f64 = month_multipliers.iter().sum::<f64>() / 12.0;
                day_avg * month_avg * max_value
            }
            Self::ColumnRef { .. } => 0.0,
            Self::SolarAware {
                daytime_fraction,
                evening_fraction,
                overnight_fraction,
                month_multipliers,
                max_value,
                ..
            } => {
                // Rough average across a day (12h day, 6h evening, 6h overnight).
                let day_avg =
                    (daytime_fraction * 12.0 + evening_fraction * 6.0 + overnight_fraction * 6.0)
                        / 24.0;
                let month_avg: f64 = month_multipliers.iter().sum::<f64>() / 12.0;
                day_avg * month_avg * max_value
            }
            Self::Stochastic {
                kind,
                clamp_min,
                clamp_max,
                ..
            } => {
                let raw = kind.mean();
                let lo = clamp_min.unwrap_or(f64::NEG_INFINITY);
                let hi = clamp_max.unwrap_or(f64::INFINITY);
                raw.clamp(lo, hi)
            }
            Self::Shared { data, .. } => {
                if data.is_empty() {
                    0.0
                } else {
                    data.iter().sum::<f64>() / data.len() as f64
                }
            }
            Self::TimeWindows {
                windows, default, ..
            } => {
                if windows.is_empty() {
                    return default.unwrap_or(0.0);
                }
                let sum: f64 = windows
                    .iter()
                    .map(|w| w.value + w.noise.as_ref().map(|n| n.mean()).unwrap_or(0.0))
                    .sum();
                sum / windows.len() as f64
            }
        }
    }

    /// Create a `TimeWindows` source with a seeded RNG for noisy windows.
    ///
    /// At least one window should have `noise` set; otherwise prefer the
    /// plain `TimeWindows` constructor (no RNG allocated).
    pub fn noisy_time_windows(
        windows: Vec<TimeWindow>,
        default: Option<f64>,
        seed: [u8; 32],
    ) -> Self {
        assert!(
            windows.iter().any(|w| w.noise.is_some()),
            "noisy_time_windows called but no window has noise; use TimeWindows directly"
        );
        Self::TimeWindows {
            windows,
            default,
            rng_state: Some(Box::new(StochasticState::new(seed))),
        }
    }
}

/// Resolve the value of a matched time window, sampling noise if present.
fn resolve_window_value(
    w: &TimeWindow,
    rng_state: &mut Option<Box<StochasticState>>,
) -> Result<f64, HaresError> {
    let raw = match &w.noise {
        None => w.value,
        Some(dist) => {
            let st = rng_state.as_mut().ok_or_else(|| {
                HaresError::Equipment("time window has noise but no rng_state is set".into())
            })?;
            let noise = dist.sample(&mut st.rng)?;
            st.draw_count = st.draw_count.checked_add(1).expect("draw_count overflow");
            w.value + noise
        }
    };
    let lo = w.min_value.unwrap_or(f64::NEG_INFINITY);
    let hi = w.max_value.unwrap_or(f64::INFINITY);
    Ok(raw.clamp(lo, hi))
}

fn resolve_index(
    raw_idx: usize,
    len: usize,
    boundary: BoundaryPolicy,
) -> Result<usize, HaresError> {
    if len == 0 {
        return Err(HaresError::Equipment(
            "schedule source data is empty".to_string(),
        ));
    }

    if raw_idx < len {
        return Ok(raw_idx);
    }

    match boundary {
        BoundaryPolicy::Clamp => Ok(len - 1),
        BoundaryPolicy::Wrap => Ok(raw_idx % len),
        BoundaryPolicy::Error => Err(HaresError::Equipment(format!(
            "schedule index out of bounds: idx={raw_idx} len={len}"
        ))),
    }
}

/// Which season a tariff rate applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SeasonFilter {
    #[default]
    All,
    Summer,
    Winter,
    /// Shoulder / intermediate season (e.g. spring and fall). When no shoulder
    /// month range is configured, this behaves identically to [`SeasonFilter::All`].
    Shoulder,
}

impl SeasonFilter {
    /// Returns `true` if the given 1-indexed month falls within this season.
    ///
    /// - `Summer` = June through September (months 6..=9)
    /// - `Winter` = October through May (months 1..=5 and 10..=12)
    /// - `All` = always true
    /// - `Shoulder` = always true (safest default — without shoulder range
    ///   configuration, the period matches all months; use
    ///   [`season_contains_month`] with a [`SeasonalSplit`] for accurate
    ///   shoulder matching)
    ///
    /// Debug-asserts that `month` is in 1..=12; in release, returns `false`
    /// for out-of-range months.
    pub fn contains_month(self, month: u8) -> bool {
        debug_assert!((1..=12).contains(&month), "month out of range: {month}");
        if !(1..=12).contains(&month) {
            return false;
        }
        match self {
            Self::All => true,
            Self::Summer => (6..=9).contains(&month),
            Self::Winter => !(6..=9).contains(&month),
            Self::Shoulder => true,
        }
    }
}

/// Configurable summer/winter/shoulder boundary for tariffs that don't use the
/// default June–September split. Supports wrapping (e.g. southern hemisphere
/// where summer might be Nov–Feb). The shoulder range (spring/fall intermediate
/// season) is optional — without it, the split is binary summer/winter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeasonalSplit {
    /// First month of summer (1-indexed, inclusive).
    pub summer_start_month: u8,
    /// Last month of summer (1-indexed, inclusive).
    pub summer_end_month: u8,
    /// First month of shoulder (1-indexed, inclusive). When `None`, the split
    /// is binary (summer/winter only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shoulder_start: Option<u8>,
    /// Last month of shoulder (1-indexed, inclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shoulder_end: Option<u8>,
}

impl SeasonalSplit {
    /// Create a new `SeasonalSplit`, validating that both months are in 1..=12.
    pub fn new(summer_start_month: u8, summer_end_month: u8) -> Result<Self, HaresError> {
        if !(1..=12).contains(&summer_start_month) || !(1..=12).contains(&summer_end_month) {
            return Err(HaresError::Equipment(format!(
                "SeasonalSplit months must be 1..=12, got start={summer_start_month}, end={summer_end_month}"
            )));
        }
        Ok(Self {
            summer_start_month,
            summer_end_month,
            shoulder_start: None,
            shoulder_end: None,
        })
    }

    /// Create a `SeasonalSplit` with an optional shoulder range.
    ///
    /// Both shoulder fields must be `Some` or both `None`. When `Some`, the
    /// shoulder range must be disjoint from the summer range — validated at
    /// construction time, returning an error on overlap.
    pub fn with_shoulder(
        summer_start_month: u8,
        summer_end_month: u8,
        shoulder_start: Option<u8>,
        shoulder_end: Option<u8>,
    ) -> Result<Self, HaresError> {
        if !(1..=12).contains(&summer_start_month) || !(1..=12).contains(&summer_end_month) {
            return Err(HaresError::Equipment(format!(
                "SeasonalSplit months must be 1..=12, got start={summer_start_month}, end={summer_end_month}"
            )));
        }
        match (shoulder_start, shoulder_end) {
            (None, None) => {}
            (Some(s), Some(e)) => {
                if !(1..=12).contains(&s) || !(1..=12).contains(&e) {
                    return Err(HaresError::Equipment(format!(
                        "SeasonalSplit shoulder months must be 1..=12, got start={s}, end={e}"
                    )));
                }
            }
            _ => {
                return Err(HaresError::Equipment(
                    "SeasonalSplit shoulder_start and shoulder_end must be both Some or both None"
                        .into(),
                ));
            }
        }
        let s = Self {
            summer_start_month,
            summer_end_month,
            shoulder_start,
            shoulder_end,
        };
        s.validate()?;
        Ok(s)
    }

    /// Validate that all month fields are in 1..=12 and shoulder/summer ranges
    /// are disjoint.
    pub fn validate(&self) -> Result<(), HaresError> {
        if !(1..=12).contains(&self.summer_start_month)
            || !(1..=12).contains(&self.summer_end_month)
        {
            return Err(HaresError::Tariff(format!(
                "SeasonalSplit months must be 1..=12, got start={}, end={}",
                self.summer_start_month, self.summer_end_month
            )));
        }
        if let (Some(s), Some(e)) = (self.shoulder_start, self.shoulder_end) {
            if !(1..=12).contains(&s) || !(1..=12).contains(&e) {
                return Err(HaresError::Tariff(format!(
                    "SeasonalSplit shoulder months must be 1..=12, got start={s}, end={e}"
                )));
            }
            for m in 1..=12u8 {
                if season_range_contains(self.summer_start_month, self.summer_end_month, m)
                    && season_range_contains(s, e, m)
                {
                    return Err(HaresError::Tariff(format!(
                        "SeasonalSplit shoulder range [{s},{e}] overlaps with summer range [{},{}] at month {m}",
                        self.summer_start_month, self.summer_end_month
                    )));
                }
            }
        }
        Ok(())
    }

    /// Returns `true` if this split defines a meaningful seasonal division.
    ///
    /// A split covering all 12 months is equivalent to no seasonal split
    /// and returns `false`.
    pub fn has_seasonal(&self) -> bool {
        if self.summer_start_month <= self.summer_end_month {
            !(self.summer_start_month == 1 && self.summer_end_month == 12)
        } else {
            self.summer_start_month - self.summer_end_month != 1
        }
    }

    /// Returns `true` if shoulder months are configured.
    pub fn has_shoulder(&self) -> bool {
        self.shoulder_start.is_some() && self.shoulder_end.is_some()
    }

    /// Returns `true` if the given 1-indexed month is in the summer range.
    ///
    /// Handles wrapping: if `summer_start_month > summer_end_month` the range
    /// spans the year boundary (e.g. start=11, end=2 → Nov, Dec, Jan, Feb).
    pub fn is_summer(&self, month: u8) -> bool {
        debug_assert!((1..=12).contains(&month), "month out of range: {month}");
        if !(1..=12).contains(&month) {
            return false;
        }
        season_range_contains(self.summer_start_month, self.summer_end_month, month)
    }

    /// Returns `true` if the given 1-indexed month is in the shoulder range.
    ///
    /// Handles wrapping the same way as [`Self::is_summer`]. Returns `false` if
    /// shoulder is not configured.
    pub fn is_shoulder(&self, month: u8) -> bool {
        debug_assert!((1..=12).contains(&month), "month out of range: {month}");
        if !(1..=12).contains(&month) {
            return false;
        }
        match (self.shoulder_start, self.shoulder_end) {
            (Some(start), Some(end)) => season_range_contains(start, end, month),
            _ => false,
        }
    }
}

/// Returns `true` if `month` falls within the range `[start, end]` handling
/// the wrapping case where `start > end` (range spans year boundary).
fn season_range_contains(start: u8, end: u8, month: u8) -> bool {
    if start <= end {
        month >= start && month <= end
    } else {
        month >= start || month <= end
    }
}

/// Determines whether a given month falls within a season, optionally using
/// a [`SeasonalSplit`] for the summer/winter/shoulder boundary.
///
/// When a non-trivial `SeasonalSplit` is supplied (i.e. `has_seasonal()` is
/// true), summer/winter are determined by the split's `is_summer()` method,
/// and shoulder is determined by `is_shoulder()`. Otherwise, the hardcoded
/// June–September default is used as a fallback for summer/winter.
///
/// When no shoulder range is configured in the split, `Shoulder` always
/// returns `true` (safest fallback — matches all months).
pub fn season_contains_month(
    season: SeasonFilter,
    split: Option<&SeasonalSplit>,
    month: u8,
) -> bool {
    let (is_summer, is_shoulder) = match split {
        Some(s) if s.has_seasonal() => (s.is_summer(month), s.is_shoulder(month)),
        _ => ((6..=9).contains(&month), false),
    };
    match season {
        SeasonFilter::All => true,
        SeasonFilter::Summer => {
            if split.is_some_and(|s| s.has_shoulder()) {
                is_summer && !is_shoulder
            } else {
                is_summer
            }
        }
        SeasonFilter::Winter => {
            if split.is_some_and(|s| s.has_shoulder()) {
                !is_summer && !is_shoulder
            } else {
                !is_summer
            }
        }
        SeasonFilter::Shoulder => {
            if split.is_some_and(|s| s.has_shoulder()) {
                is_shoulder
            } else {
                true
            }
        }
    }
}

/// How often billing periods reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum BillingCycle {
    #[default]
    Monthly,
    /// Custom billing period length in days.
    Custom(u32),
}

/// A named time-of-use period with day/time windows and season applicability.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TouPeriod {
    pub name: String,
    pub schedule: Vec<TimeWindow>,
    pub season: SeasonFilter,
}

impl TouPeriod {
    /// Validate that all contained `TimeWindow`s have valid minute ranges.
    pub fn validate(&self) -> Result<(), HaresError> {
        for (i, tw) in self.schedule.iter().enumerate() {
            if tw.start_minute >= 1440 {
                return Err(HaresError::Tariff(format!(
                    "TouPeriod '{}' schedule[{i}]: start_minute must be < 1440, got {}",
                    self.name, tw.start_minute
                )));
            }
            if tw.end_minute > 1440 {
                return Err(HaresError::Tariff(format!(
                    "TouPeriod '{}' schedule[{i}]: end_minute must be <= 1440, got {}",
                    self.name, tw.end_minute
                )));
            }
            if tw.start_minute == tw.end_minute {
                return Err(HaresError::Tariff(format!(
                    "TouPeriod '{}' schedule[{i}]: zero-width window (start == end == {})",
                    self.name, tw.start_minute
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{FixedOffset, TimeZone};
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use crate::{DomainUpdate, ZoneId, test_utils::default_env};

    use super::{
        BillingCycle, BoundaryPolicy, DayFilter, DistributionKind, SCHEDULE_DOMAIN_ID,
        ScheduleSource, ScheduleSourceConfig, SeasonFilter, SeasonalSplit, TimeWindow, TouPeriod,
        season_contains_month,
    };

    #[test]
    fn constant_returns_constant() {
        let env = default_env();
        let mut source = ScheduleSource::Constant(7.25);
        assert_eq!(
            source.value_at(&env).expect("constant should resolve"),
            7.25
        );
    }

    #[test]
    fn non_finite_values_are_rejected_not_silently_absorbed() {
        // Every consumer compares or accumulates the resolved value; NaN
        // falls out of `> 0.0` comparisons as "no load", silently
        // under-reporting consumption. The guard must reject NaN and ±inf
        // for every source kind at the shared funnel.
        let env = default_env();
        for corrupt in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut source = ScheduleSource::Constant(corrupt);
            let err = source
                .value_at(&env)
                .expect_err("non-finite schedule value must be rejected");
            assert!(
                err.to_string().contains("non-finite"),
                "error must name the defect, got: {err}"
            );
        }
    }

    #[test]
    fn daily_profile_varies_by_hour_weekday_and_month() {
        let mut env = default_env();
        let mut weekday = [0.0; 24];
        weekday[14] = 1.5;
        let mut weekend = [0.0; 24];
        weekend[14] = 0.75;
        let mut month = [1.0; 12];
        month[0] = 2.0;
        month[1] = 0.5;

        let mut source = ScheduleSource::DailyProfile {
            weekday,
            weekend,
            month_multipliers: month,
            max_value: 10.0,
        };

        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 14, 14, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("weekday value"), 30.0);

        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 17, 14, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("weekend value"), 15.0);

        // 2026-02-10 is a Tuesday -- exercises the weekday+month_multiplier path.
        env.current_time = utc
            .with_ymd_and_hms(2026, 2, 10, 14, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("month value"), 7.5);
    }

    #[test]
    fn civil_time_shifts_daily_profile_hour_and_month() {
        let mut env = default_env();
        let mut weekday = [0.0; 24];
        weekday[22] = 1.0;
        weekday[23] = 4.0;
        weekday[0] = 1.0;
        let mut month = [1.0; 12];
        month[0] = 2.0; // January
        month[1] = 7.0; // February
        let mut source = ScheduleSource::DailyProfile {
            weekday,
            weekend: weekday,
            month_multipliers: month,
            max_value: 1.0,
        };
        let utc = FixedOffset::east_opt(0).expect("offset");

        // Friday 2026-01-30 22:30 standard: hour 22, January.
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 30, 22, 30, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 2.0);

        // Civil 23:30 the same day reads hour 23.
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 8.0);

        // 2026-01-31 23:30 standard: the civil clock rolls into February at
        // hour 0, so the month multiplier changes with the hour bucket.
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 8.0);
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 7.0);
    }

    #[test]
    fn civil_time_shifts_daily_profile_weekday() {
        let mut env = default_env();
        let weekday = [2.0; 24];
        let weekend = [5.0; 24];
        let mut source = ScheduleSource::DailyProfile {
            weekday,
            weekend,
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        };
        env.current_time = FixedOffset::east_opt(0)
            .expect("offset")
            .with_ymd_and_hms(2026, 1, 30, 23, 30, 0)
            .single()
            .expect("valid timestamp");

        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 2.0);
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 5.0);
    }

    #[test]
    fn civil_time_shifts_solar_aware_month_multiplier() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = 30.0; // daytime
        let mut month_mults = [1.0; 12];
        month_mults[0] = 2.0; // January
        month_mults[1] = 5.0; // February
        let mut source = ScheduleSource::SolarAware {
            daytime_fraction: 1.0,
            evening_fraction: 0.5,
            overnight_fraction: 0.1,
            month_multipliers: month_mults,
            max_value: 10.0,
            dusk_altitude_threshold_deg: 0.0,
            dawn_altitude_threshold_deg: -6.0,
        };
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid timestamp");

        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 20.0);
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 50.0);
    }

    #[test]
    fn civil_time_shifts_time_window_match() {
        let mut env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::new(
                DayFilter::Any,
                22 * 60 + 30,
                23 * 60 + 30,
                3.0,
            )],
            default: Some(0.0),
            rng_state: None,
        };
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 30, 22, 0, 0)
            .single()
            .expect("valid timestamp");

        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 0.0);
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 3.0);
    }

    #[test]
    fn civil_time_shifts_time_window_weekday() {
        let mut env = default_env();
        // A full-day weekend window: only the civil weekday can match it.
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::new(DayFilter::Weekends, 0, 1440, 3.0)],
            default: Some(0.0),
            rng_state: None,
        };
        let utc = FixedOffset::east_opt(0).expect("offset");
        // Friday 2026-01-30 23:30 standard is a weekday.
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 30, 23, 30, 0)
            .single()
            .expect("valid timestamp");

        env.dst_offset_secs = 0;
        assert_eq!(source.value_at(&env).unwrap(), 0.0);
        // The +1 h civil clock lands on Saturday 00:30.
        env.dst_offset_secs = 3600;
        assert_eq!(source.value_at(&env).unwrap(), 3.0);
    }

    #[test]
    fn civil_time_shifts_time_window_error_formatting() {
        let mut env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::new(DayFilter::Any, 60, 120, 1.0)],
            default: None,
            rng_state: None,
        };
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 30, 23, 30, 0)
            .single()
            .expect("valid timestamp");
        env.dst_offset_secs = 3600;

        let err = source
            .value_at(&env)
            .expect_err("no window matches the civil minute");
        assert!(
            err.to_string().contains("00:30"),
            "the unmatched-window error must name the civil time, got: {err}"
        );
    }

    // ── SolarAware tests ──────────────────────────────────────────

    fn solar_aware_source() -> ScheduleSource {
        ScheduleSource::SolarAware {
            daytime_fraction: 1.0,
            evening_fraction: 0.5,
            overnight_fraction: 0.1,
            month_multipliers: [1.0; 12],
            max_value: 100.0,
            dusk_altitude_threshold_deg: 0.0,
            dawn_altitude_threshold_deg: -6.0,
        }
    }

    #[test]
    fn solar_aware_daytime_when_sun_above_dusk_threshold() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = 30.0; // well above 0°
        let mut source = solar_aware_source();
        assert_eq!(source.value_at(&env).unwrap(), 100.0);
    }

    #[test]
    fn solar_aware_evening_when_sun_between_thresholds() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = -3.0; // below dusk (0°), above dawn (-6°)
        let mut source = solar_aware_source();
        assert_eq!(source.value_at(&env).unwrap(), 50.0);
    }

    #[test]
    fn solar_aware_overnight_when_sun_below_dawn_threshold() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = -10.0; // below dawn (-6°)
        let mut source = solar_aware_source();
        assert_eq!(source.value_at(&env).unwrap(), 10.0);
    }

    #[test]
    fn solar_aware_monthly_scaling() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = 30.0;
        let utc = FixedOffset::east_opt(0).expect("offset");
        // July (month index 6)
        env.current_time = utc
            .with_ymd_and_hms(2026, 7, 15, 12, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut month_mults = [1.0; 12];
        month_mults[6] = 0.75; // July multiplier
        let mut source = ScheduleSource::SolarAware {
            daytime_fraction: 1.0,
            evening_fraction: 0.5,
            overnight_fraction: 0.1,
            month_multipliers: month_mults,
            max_value: 100.0,
            dusk_altitude_threshold_deg: 0.0,
            dawn_altitude_threshold_deg: -6.0,
        };
        assert_eq!(source.value_at(&env).unwrap(), 75.0);
    }

    #[test]
    fn solar_aware_boundary_at_exact_thresholds() {
        let mut env = default_env();
        let mut source = solar_aware_source();

        // Exactly at dusk threshold (0.0) → NOT daytime (strictly >)
        env.weather.solar_altitude_deg = 0.0;
        assert_eq!(source.value_at(&env).unwrap(), 50.0);

        // Exactly at dawn threshold (-6.0) → NOT evening (strictly >)
        env.weather.solar_altitude_deg = -6.0;
        assert_eq!(source.value_at(&env).unwrap(), 10.0);
    }

    #[test]
    fn column_ref_reads_schedule_domain_payload() {
        let mut env = default_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 21.0)],
            custom_payload: Some(vec![2.0, 4.0, 6.0]),
            interzone_exchanges: Vec::new(),
        });

        let mut source = ScheduleSource::ColumnRef {
            col_idx: 1,
            boundary: BoundaryPolicy::Clamp,
        };

        assert_eq!(source.value_at(&env).expect("column value"), 4.0);
    }

    #[test]
    fn boundary_policy_wrap_wraps() {
        let env = default_env();
        let data: Arc<[f64]> = Arc::from(vec![10.0, 20.0, 30.0]);
        let mut source = ScheduleSource::Shared {
            data,
            cursor: 5,
            boundary: BoundaryPolicy::Wrap,
        };

        assert_eq!(source.value_at(&env).expect("wrapped value"), 30.0);
    }

    #[test]
    fn boundary_policy_error_errors_when_out_of_bounds() {
        let env = default_env();
        let data: Arc<[f64]> = Arc::from(vec![10.0, 20.0]);
        let mut source = ScheduleSource::Shared {
            data,
            cursor: 5,
            boundary: BoundaryPolicy::Error,
        };

        let err = source
            .value_at(&env)
            .expect_err("out-of-bounds should error");
        assert!(
            err.to_string().contains("out of bounds"),
            "expected out-of-bounds error, got: {err}"
        );
    }

    #[test]
    fn stochastic_gaussian_deterministic_and_reset() {
        let kind = DistributionKind::Gaussian {
            mean: 5.0,
            std_dev: 1.2,
        };
        assert_deterministic(kind.clone(), 8);

        // reset() must rewind the RNG to the beginning of the sequence.
        let env = default_env();
        let mut src = stochastic(kind, [7_u8; 32]);
        let first = src.value_at(&env).expect("first draw");
        for _ in 0..7 {
            src.value_at(&env).unwrap();
        }
        src.reset();
        assert_eq!(
            src.value_at(&env).expect("after reset"),
            first,
            "reset() did not rewind to the first draw"
        );
    }

    #[test]
    fn shared_cursor_advances() {
        let env = default_env();
        let data: Arc<[f64]> = Arc::from(vec![1.0, 2.0, 3.0]);
        let mut source = ScheduleSource::Shared {
            data,
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };

        assert_eq!(source.value_at(&env).expect("first"), 1.0);
        assert_eq!(source.value_at(&env).expect("second"), 2.0);
        assert_eq!(source.value_at(&env).expect("third"), 3.0);
        assert_eq!(source.value_at(&env).expect("clamped"), 3.0);
    }

    // ── TimeWindows tests ──────────────────────────────────────────

    #[test]
    fn day_filter_matches_correctly() {
        use chrono::Weekday;

        assert!(DayFilter::Any.matches(Weekday::Mon));
        assert!(DayFilter::Any.matches(Weekday::Sat));

        assert!(DayFilter::Weekdays.matches(Weekday::Mon));
        assert!(DayFilter::Weekdays.matches(Weekday::Fri));
        assert!(!DayFilter::Weekdays.matches(Weekday::Sat));
        assert!(!DayFilter::Weekdays.matches(Weekday::Sun));

        assert!(!DayFilter::Weekends.matches(Weekday::Mon));
        assert!(DayFilter::Weekends.matches(Weekday::Sat));
        assert!(DayFilter::Weekends.matches(Weekday::Sun));

        assert!(DayFilter::Day(Weekday::Wed).matches(Weekday::Wed));
        assert!(!DayFilter::Day(Weekday::Wed).matches(Weekday::Thu));
    }

    #[test]
    fn time_window_contains_normal_range() {
        use chrono::Weekday;

        // 07:00–13:00 on any day
        let w = TimeWindow::new(DayFilter::Any, 420, 780, 21.0);

        assert!(!w.contains(Weekday::Mon, 419)); // 06:59
        assert!(w.contains(Weekday::Mon, 420)); // 07:00 inclusive
        assert!(w.contains(Weekday::Mon, 600)); // 10:00
        assert!(!w.contains(Weekday::Mon, 780)); // 13:00 exclusive
    }

    #[test]
    fn time_window_contains_midnight_wrap() {
        use chrono::Weekday;

        // 22:00–06:00 wrapping midnight
        let w = TimeWindow::new(DayFilter::Any, 1320, 360, 18.0);

        assert!(w.contains(Weekday::Tue, 1320)); // 22:00 inclusive
        assert!(w.contains(Weekday::Tue, 1439)); // 23:59
        assert!(w.contains(Weekday::Tue, 0)); // 00:00
        assert!(w.contains(Weekday::Tue, 359)); // 05:59
        assert!(!w.contains(Weekday::Tue, 360)); // 06:00 exclusive
        assert!(!w.contains(Weekday::Tue, 720)); // 12:00
    }

    #[test]
    fn time_windows_first_match_wins() {
        // default_env is 2026-01-01 00:00 UTC = Thursday
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        // Set to Thursday 10:30
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 10, 30, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                // Weekdays 07:00–13:00 → 21.0
                TimeWindow::new(DayFilter::Weekdays, 420, 780, 21.0),
                // Any day 00:00–23:59 → 18.0 (catch-all, lower priority)
                TimeWindow::new(DayFilter::Any, 0, 1440, 18.0),
            ],
            default: None,
            rng_state: None,
        };

        assert_eq!(
            source.value_at(&env).expect("should match weekday window"),
            21.0
        );
    }

    #[test]
    fn time_windows_falls_through_to_later_window() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        // Saturday 10:30
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 3, 10, 30, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                // Weekdays only → won't match Saturday
                TimeWindow::new(DayFilter::Weekdays, 420, 780, 21.0),
                // Any day catch-all
                TimeWindow::new(DayFilter::Any, 0, 1440, 18.0),
            ],
            default: None,
            rng_state: None,
        };

        assert_eq!(
            source.value_at(&env).expect("should fall through to Any"),
            18.0
        );
    }

    #[test]
    fn time_windows_uses_default_when_no_match() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        // Thursday 03:00
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 3, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                // Only 07:00–13:00
                TimeWindow::new(DayFilter::Any, 420, 780, 21.0),
            ],
            default: Some(15.0),
            rng_state: None,
        };

        assert_eq!(source.value_at(&env).expect("should use default"), 15.0);
    }

    #[test]
    fn time_windows_errors_without_match_or_default() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        // Thursday 03:00
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 3, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::new(DayFilter::Any, 420, 780, 21.0)],
            default: None,
            rng_state: None,
        };

        let err = source
            .value_at(&env)
            .expect_err("should error with no match and no default");
        assert!(
            matches!(err, crate::HaresError::Equipment(_)),
            "the generic schedule read keeps its equipment error contract: {err}"
        );
        assert!(
            err.to_string().contains("no time window matches"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn time_windows_specific_day_filter() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        // 2026-01-05 is a Monday
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 8, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                // Monday 00:00–07:00 → 20.5
                TimeWindow::new(DayFilter::Day(chrono::Weekday::Mon), 0, 420, 20.5),
                // Monday 07:00–13:00 → 22.8
                TimeWindow::new(DayFilter::Day(chrono::Weekday::Mon), 420, 780, 22.8),
            ],
            default: Some(19.0),
            rng_state: None,
        };

        // 08:00 Monday → should hit second window
        assert_eq!(source.value_at(&env).expect("Monday 08:00"), 22.8);

        // 06:00 Monday → should hit first window
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 6, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("Monday 06:00"), 20.5);

        // Tuesday 08:00 → neither window matches, use default
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 6, 8, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("Tuesday 08:00"), 19.0);
    }

    #[test]
    fn time_windows_midnight_wrap_integration() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                // Overnight setback: 22:00–06:00 → 18.0
                TimeWindow::new(DayFilter::Any, 1320, 360, 18.0),
                // Daytime: 06:00–22:00 → 22.0
                TimeWindow::new(DayFilter::Any, 360, 1320, 22.0),
            ],
            default: None,
            rng_state: None,
        };

        // 23:00 → overnight
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 23, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("23:00"), 18.0);

        // 02:00 → overnight
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 2, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("02:00"), 18.0);

        // 12:00 → daytime
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("12:00"), 22.0);
    }

    #[test]
    fn time_window_full_day_with_1440() {
        use chrono::Weekday;

        let w = TimeWindow::new(DayFilter::Any, 0, 1440, 20.0);
        assert!(w.contains(Weekday::Mon, 0));
        assert!(w.contains(Weekday::Mon, 720));
        assert!(w.contains(Weekday::Mon, 1439));
    }

    #[test]
    fn time_window_midnight_wrap_with_day_filter() {
        use chrono::Weekday;

        // Monday 22:00 – Tuesday 06:00
        let w = TimeWindow::new(DayFilter::Day(Weekday::Mon), 1320, 360, 18.0);

        // Monday 23:00 → anchor day matches
        assert!(w.contains(Weekday::Mon, 1380));
        // Tuesday 03:00 → post-midnight, predecessor is Monday
        assert!(w.contains(Weekday::Tue, 180));
        // Wednesday 03:00 → predecessor is Tuesday, not Monday
        assert!(!w.contains(Weekday::Wed, 180));
        // Monday 12:00 → outside the time range
        assert!(!w.contains(Weekday::Mon, 720));
    }

    #[test]
    fn time_window_midnight_wrap_weekday_to_weekend_boundary() {
        use chrono::Weekday;

        // Friday 22:00 – Saturday 06:00 with Weekdays filter
        let w = TimeWindow::new(DayFilter::Weekdays, 1320, 360, 18.0);

        // Friday 23:00 → weekday, matches
        assert!(w.contains(Weekday::Fri, 1380));
        // Saturday 03:00 → pred is Friday (weekday), matches
        assert!(w.contains(Weekday::Sat, 180));
        // Sunday 03:00 → pred is Saturday (weekend), no match
        assert!(!w.contains(Weekday::Sun, 180));
    }

    #[test]
    fn time_windows_empty_windows_with_no_default_errors() {
        let env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![],
            default: None,
            rng_state: None,
        };

        let err = source
            .value_at(&env)
            .expect_err("empty windows + no default should error");
        assert!(err.to_string().contains("no time window matches"));
    }

    #[test]
    fn time_windows_empty_windows_with_default() {
        let env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![],
            default: Some(17.0),
            rng_state: None,
        };

        assert_eq!(source.value_at(&env).expect("should use default"), 17.0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "zero-width")]
    fn time_window_zero_width_panics_in_debug() {
        TimeWindow::new(DayFilter::Any, 420, 420, 21.0);
    }

    #[test]
    fn time_windows_weekday_weekend_split() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![
                TimeWindow::new(DayFilter::Weekdays, 0, 1440, 21.0),
                TimeWindow::new(DayFilter::Weekends, 0, 1440, 24.0),
            ],
            default: None,
            rng_state: None,
        };

        // Thursday (weekday)
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("weekday"), 21.0);

        // Saturday (weekend)
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 3, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).expect("weekend"), 24.0);
    }

    // ── Stochastic distribution tests ────────────────────────────────

    /// Helper: build a `Stochastic` source with the given kind and seed.
    fn stochastic(kind: DistributionKind, seed: [u8; 32]) -> ScheduleSource {
        ScheduleSource::Stochastic {
            kind,
            seed,
            draw_count: 0,
            rng: ChaCha8Rng::from_seed(seed),
            clamp_min: None,
            clamp_max: None,
        }
    }

    /// Assert two identically-seeded sources produce the same sequence.
    fn assert_deterministic(kind: DistributionKind, n: usize) {
        let env = default_env();
        let seed = [42_u8; 32];
        let mut a = stochastic(kind.clone(), seed);
        let mut b = stochastic(kind, seed);
        for i in 0..n {
            let va = a.value_at(&env).unwrap();
            let vb = b.value_at(&env).unwrap();
            assert_eq!(va, vb, "draw {i} diverged");
        }
    }

    #[test]
    fn stochastic_uniform_deterministic_and_in_range() {
        let kind = DistributionKind::Uniform {
            low: 2.0,
            high: 5.0,
        };
        assert_deterministic(kind.clone(), 20);

        let env = default_env();
        let mut src = stochastic(kind, [1_u8; 32]);
        for _ in 0..100 {
            let v = src.value_at(&env).unwrap();
            assert!((2.0..5.0).contains(&v), "uniform out of range: {v}");
        }
    }

    #[test]
    fn stochastic_lognormal_deterministic_and_positive() {
        let kind = DistributionKind::LogNormal {
            mu: 0.0,
            sigma: 1.0,
        };
        assert_deterministic(kind.clone(), 20);

        let env = default_env();
        let mut src = stochastic(kind, [2_u8; 32]);
        for _ in 0..100 {
            let v = src.value_at(&env).unwrap();
            assert!(v > 0.0, "lognormal should be positive: {v}");
        }
    }

    #[test]
    fn stochastic_exponential_deterministic_and_non_negative() {
        let kind = DistributionKind::Exponential { lambda: 2.0 };
        assert_deterministic(kind.clone(), 20);

        let env = default_env();
        let mut src = stochastic(kind, [3_u8; 32]);
        for _ in 0..100 {
            let v = src.value_at(&env).unwrap();
            assert!(v >= 0.0, "exponential should be non-negative: {v}");
        }
    }

    #[test]
    fn stochastic_poisson_deterministic_and_integer_valued() {
        let kind = DistributionKind::Poisson { lambda: 5.0 };
        assert_deterministic(kind.clone(), 20);

        let env = default_env();
        let mut src = stochastic(kind, [4_u8; 32]);
        for _ in 0..100 {
            let v = src.value_at(&env).unwrap();
            assert!(v >= 0.0, "poisson should be non-negative: {v}");
            assert_eq!(v, v.floor(), "poisson should be integer-valued: {v}");
        }
    }

    #[test]
    fn stochastic_bernoulli_deterministic_and_binary() {
        let kind = DistributionKind::Bernoulli { p: 0.5 };
        assert_deterministic(kind.clone(), 20);

        let env = default_env();
        let mut src = stochastic(kind, [5_u8; 32]);
        let mut saw_zero = false;
        let mut saw_one = false;
        for _ in 0..100 {
            let v = src.value_at(&env).unwrap();
            assert!(v == 0.0 || v == 1.0, "bernoulli should be 0 or 1: {v}");
            if v == 0.0 {
                saw_zero = true;
            } else {
                saw_one = true;
            }
        }
        assert!(saw_zero && saw_one, "p=0.5 should produce both 0 and 1");
    }

    #[test]
    fn stochastic_poisson_reset_replays_sequence() {
        let env = default_env();
        let kind = DistributionKind::Poisson { lambda: 3.0 };
        let mut src = stochastic(kind, [6_u8; 32]);

        let mut first_values = Vec::with_capacity(10);
        for _ in 0..10 {
            first_values.push(src.value_at(&env).unwrap());
        }

        src.reset();

        for (i, expected) in first_values.iter().enumerate() {
            let v = src.value_at(&env).unwrap();
            assert_eq!(v, *expected, "post-reset draw {i} diverged");
        }
    }

    #[test]
    fn stochastic_clamp_min_prevents_negative() {
        let env = default_env();
        let mut src = ScheduleSource::Stochastic {
            kind: DistributionKind::Gaussian {
                mean: 1.0,
                std_dev: 5.0,
            },
            seed: [8_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([8_u8; 32]),
            clamp_min: Some(0.0),
            clamp_max: None,
        };
        for _ in 0..200 {
            let v = src.value_at(&env).unwrap();
            assert!(v >= 0.0, "clamp_min violated: {v}");
        }
    }

    #[test]
    fn stochastic_clamp_max_caps_output() {
        let env = default_env();
        let mut src = ScheduleSource::Stochastic {
            kind: DistributionKind::Gaussian {
                mean: 90.0,
                std_dev: 20.0,
            },
            seed: [9_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([9_u8; 32]),
            clamp_min: None,
            clamp_max: Some(100.0),
        };
        for _ in 0..200 {
            let v = src.value_at(&env).unwrap();
            assert!(v <= 100.0, "clamp_max violated: {v}");
        }
    }

    // ── Noisy TimeWindows tests (DER-011) ────────────────────────────

    #[test]
    fn noisy_time_windows_backward_compat_no_noise() {
        let env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::new(DayFilter::Any, 0, 1440, 21.0)],
            default: None,
            rng_state: None,
        };
        assert_eq!(source.value_at(&env).unwrap(), 21.0);
    }

    #[test]
    fn noisy_time_windows_gaussian_clusters_around_value() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let seed = [10_u8; 32];
        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                38.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 5.0,
                },
                None,
                None,
            )],
            None,
            seed,
        );

        let mut sum = 0.0;
        let n = 100;
        for _ in 0..n {
            sum += source.value_at(&env).unwrap();
        }
        let mean = sum / n as f64;
        assert!(
            (mean - 38.0).abs() < 3.0,
            "mean should cluster around 38.0, got {mean}"
        );
    }

    #[test]
    fn noisy_time_windows_deterministic_with_same_seed() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let seed = [11_u8; 32];
        let windows = vec![TimeWindow::with_noise(
            DayFilter::Any,
            0,
            1440,
            10.0,
            DistributionKind::Gaussian {
                mean: 0.0,
                std_dev: 3.0,
            },
            None,
            None,
        )];

        let mut a = ScheduleSource::noisy_time_windows(windows.clone(), None, seed);
        let mut b = ScheduleSource::noisy_time_windows(windows, None, seed);

        for i in 0..20 {
            let va = a.value_at(&env).unwrap();
            let vb = b.value_at(&env).unwrap();
            assert_eq!(va, vb, "draw {i} diverged");
        }
    }

    #[test]
    fn noisy_time_windows_different_seeds_differ() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let windows = vec![TimeWindow::with_noise(
            DayFilter::Any,
            0,
            1440,
            10.0,
            DistributionKind::Gaussian {
                mean: 0.0,
                std_dev: 3.0,
            },
            None,
            None,
        )];

        let mut a = ScheduleSource::noisy_time_windows(windows.clone(), None, [12_u8; 32]);
        let mut b = ScheduleSource::noisy_time_windows(windows, None, [13_u8; 32]);

        let mut any_differ = false;
        for _ in 0..10 {
            if a.value_at(&env).unwrap() != b.value_at(&env).unwrap() {
                any_differ = true;
                break;
            }
        }
        assert!(
            any_differ,
            "different seeds should produce different values"
        );
    }

    /// Two noisy TimeWindows sources built from the same config with no
    /// seed configured never share a keystream: the unspecified-seed
    /// default derives from the source's identity, so two same-configured
    /// sources in one dwelling draw different noise series. The shared
    /// all-zero key this replaced drew identical values in every
    /// unspecified-seed source, perfectly correlating their noise. The
    /// same identity is reproducible, and an explicit seed wins.
    /// The across-homes closure: the dwelling identity joins the
    /// derivation, so two homes' identically-configured unspecified-seed
    /// sources never draw the same series. HPXML names equipment by
    /// generic type string ("Gas Water Heater"), so without the dwelling
    /// part the owner-and-role identity is the same string in both homes
    /// and the keys collide, guaranteed.
    #[test]
    fn same_configured_sources_in_two_dwellings_do_not_share_a_keystream() {
        let env = default_env();
        let config = ScheduleSourceConfig::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                10.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 3.0,
                },
                None,
                None,
            )],
            default: None,
            seed: None,
        };
        let mut home_a = config
            .clone()
            .into_runtime("7", "Gas Water Heater:draw_flow_rate_source");
        let mut home_b = config
            .clone()
            .into_runtime("8", "Gas Water Heater:draw_flow_rate_source");
        let mut home_a_again = config
            .clone()
            .into_runtime("7", "Gas Water Heater:draw_flow_rate_source");

        let mut any_differ = false;
        for _ in 0..10 {
            let va = home_a.value_at(&env).unwrap();
            let vb = home_b.value_at(&env).unwrap();
            assert_eq!(
                va,
                home_a_again.value_at(&env).unwrap(),
                "the same dwelling identity is reproducible"
            );
            if va.to_bits() != vb.to_bits() {
                any_differ = true;
            }
        }
        assert!(
            any_differ,
            "two dwellings' same-configured unspecified-seed sources must \
             not draw identical series: the generic HPXML equipment names \
             key every home's identical configuration to one keystream \
             without the dwelling identity"
        );
    }

    #[test]
    fn unspecified_seed_noisy_sources_do_not_share_a_keystream() {
        let env = default_env();
        let windows = || {
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                10.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 3.0,
                },
                None,
                None,
            )]
        };
        let config = ScheduleSourceConfig::TimeWindows {
            windows: windows(),
            default: None,
            seed: None,
        };

        let mut a = config
            .clone()
            .into_runtime("0", "Water Heater 1:draw_flow_rate_source");
        let mut b = config
            .clone()
            .into_runtime("0", "Water Heater 2:draw_flow_rate_source");
        let mut c = config.into_runtime("0", "Water Heater 1:draw_flow_rate_source");

        let mut any_differ = false;
        for _ in 0..10 {
            let va = a.value_at(&env).unwrap();
            let vb = b.value_at(&env).unwrap();
            let vc = c.value_at(&env).unwrap();
            assert_eq!(va, vc, "the same identity is reproducible");
            if va.to_bits() != vb.to_bits() {
                any_differ = true;
            }
        }
        assert!(
            any_differ,
            "two unspecified-seed noisy sources must not draw identical series: \
             a shared keystream correlates every source built without a seed"
        );

        // An explicit seed wins: the source draws the seeded constructor's
        // series.
        let mut explicit = ScheduleSourceConfig::TimeWindows {
            windows: windows(),
            default: None,
            seed: Some([12_u8; 32]),
        }
        .into_runtime("0", "Water Heater 1:draw_flow_rate_source");
        let mut seeded = ScheduleSource::noisy_time_windows(windows(), None, [12_u8; 32]);
        for _ in 0..10 {
            assert_eq!(
                explicit.value_at(&env).unwrap(),
                seeded.value_at(&env).unwrap(),
                "an explicit seed must draw the seeded constructor's series"
            );
        }
    }

    #[test]
    fn noisy_time_windows_reset_replays() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                20.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 4.0,
                },
                None,
                None,
            )],
            None,
            [14_u8; 32],
        );

        let mut first = Vec::with_capacity(5);
        for _ in 0..5 {
            first.push(source.value_at(&env).unwrap());
        }
        source.reset();
        for (i, expected) in first.iter().enumerate() {
            let v = source.value_at(&env).unwrap();
            assert_eq!(v, *expected, "post-reset draw {i} diverged");
        }
    }

    #[test]
    fn noisy_time_windows_mixed_noisy_and_noiseless() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![
                // Weekdays: noisy
                TimeWindow::with_noise(
                    DayFilter::Weekdays,
                    0,
                    1440,
                    12.0,
                    DistributionKind::Gaussian {
                        mean: 0.0,
                        std_dev: 6.0,
                    },
                    Some(0.0),
                    None,
                ),
                // Weekends: fixed
                TimeWindow::new(DayFilter::Weekends, 0, 1440, 25.0),
            ],
            Some(0.0),
            [15_u8; 32],
        );

        // Saturday → fixed, exact
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 3, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        assert_eq!(source.value_at(&env).unwrap(), 25.0);

        // Monday → noisy, varies
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        let v = source.value_at(&env).unwrap();
        assert!(v >= 0.0, "clamp should prevent negative: {v}");
    }

    #[test]
    fn noisy_time_windows_no_match_uses_exact_default() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 3, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                420,
                780,
                10.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 2.0,
                },
                None,
                None,
            )],
            Some(0.0),
            [16_u8; 32],
        );
        assert_eq!(source.value_at(&env).unwrap(), 0.0);
    }

    #[test]
    fn noisy_time_windows_errors_when_noise_without_rng() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                10.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 1.0,
                },
                None,
                None,
            )],
            default: None,
            rng_state: None, // oops -- no RNG
        };

        let err = source
            .value_at(&env)
            .expect_err("should error when noise set but no rng_state");
        assert!(
            err.to_string().contains("no rng_state"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn noisy_time_windows_clamp_min_prevents_negative() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                5.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 10.0,
                },
                Some(0.0),
                None,
            )],
            None,
            [17_u8; 32],
        );

        for _ in 0..1000 {
            let v = source.value_at(&env).unwrap();
            assert!(v >= 0.0, "clamp_min violated: {v}");
        }
    }

    #[test]
    fn noisy_time_windows_clamp_max_caps_output() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                90.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 20.0,
                },
                None,
                Some(100.0),
            )],
            None,
            [18_u8; 32],
        );

        for _ in 0..1000 {
            let v = source.value_at(&env).unwrap();
            assert!(v <= 100.0, "clamp_max violated: {v}");
        }
    }

    #[test]
    fn noiseless_window_with_clamp_returns_exact_value() {
        let env = default_env();
        let mut source = ScheduleSource::TimeWindows {
            windows: vec![{
                let mut w = TimeWindow::new(DayFilter::Any, 0, 1440, 50.0);
                w.min_value = Some(0.0);
                w.max_value = Some(100.0);
                w
            }],
            default: None,
            rng_state: None,
        };
        assert_eq!(source.value_at(&env).unwrap(), 50.0);
    }

    #[test]
    fn noisy_time_windows_weekday_vs_weekend_distributions() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![
                TimeWindow::with_noise(
                    DayFilter::Weekdays,
                    0,
                    1440,
                    12.0,
                    DistributionKind::Gaussian {
                        mean: 0.0,
                        std_dev: 6.0,
                    },
                    Some(0.0),
                    None,
                ),
                TimeWindow::with_noise(
                    DayFilter::Weekends,
                    0,
                    1440,
                    25.0,
                    DistributionKind::Gaussian {
                        mean: 0.0,
                        std_dev: 10.0,
                    },
                    Some(0.0),
                    None,
                ),
            ],
            Some(0.0),
            [19_u8; 32],
        );

        // Collect weekday samples (center=12, clamped ≥ 0)
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        let mut wd_sum = 0.0;
        let n = 200;
        for _ in 0..n {
            wd_sum += source.value_at(&env).unwrap();
        }
        let wd_mean = wd_sum / n as f64;

        // Collect weekend samples (center=25, clamped ≥ 0)
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 3, 12, 0, 0)
            .single()
            .expect("valid timestamp");
        let mut we_sum = 0.0;
        for _ in 0..n {
            we_sum += source.value_at(&env).unwrap();
        }
        let we_mean = we_sum / n as f64;

        // Each mean should be within a reasonable bound of its center.
        assert!(
            (wd_mean - 12.0).abs() < 4.0,
            "weekday mean {wd_mean} should be near 12.0"
        );
        assert!(
            (we_mean - 25.0).abs() < 6.0,
            "weekend mean {we_mean} should be near 25.0"
        );
    }

    // ── Validation tests ─────────────────────────────────────────────

    #[test]
    fn validate_rejects_nan_parameters() {
        assert!(
            DistributionKind::Gaussian {
                mean: f64::NAN,
                std_dev: 1.0
            }
            .validate()
            .is_err()
        );
        assert!(
            DistributionKind::Uniform {
                low: f64::NAN,
                high: 1.0
            }
            .validate()
            .is_err()
        );
        assert!(
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: f64::NAN
            }
            .validate()
            .is_err()
        );
        assert!(
            DistributionKind::Exponential { lambda: f64::NAN }
                .validate()
                .is_err()
        );
        assert!(
            DistributionKind::Poisson { lambda: f64::NAN }
                .validate()
                .is_err()
        );
        assert!(
            DistributionKind::Bernoulli { p: f64::NAN }
                .validate()
                .is_err()
        );
    }

    #[test]
    fn validate_rejects_infinity_parameters() {
        assert!(
            DistributionKind::Gaussian {
                mean: f64::INFINITY,
                std_dev: 1.0
            }
            .validate()
            .is_err()
        );
        assert!(
            DistributionKind::Exponential {
                lambda: f64::INFINITY
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_accepts_valid_parameters() {
        assert!(
            DistributionKind::Gaussian {
                mean: 0.0,
                std_dev: 1.0
            }
            .validate()
            .is_ok()
        );
        assert!(
            DistributionKind::Uniform {
                low: 0.0,
                high: 1.0
            }
            .validate()
            .is_ok()
        );
        assert!(
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 1.0
            }
            .validate()
            .is_ok()
        );
        assert!(
            DistributionKind::Exponential { lambda: 2.0 }
                .validate()
                .is_ok()
        );
        assert!(DistributionKind::Poisson { lambda: 5.0 }.validate().is_ok());
        assert!(DistributionKind::Bernoulli { p: 0.5 }.validate().is_ok());
    }

    // ── Boundary / edge-case tests ───────────────────────────────────

    #[test]
    fn validate_boundary_gaussian_zero_std_dev() {
        assert!(
            DistributionKind::Gaussian {
                mean: 5.0,
                std_dev: 0.0
            }
            .validate()
            .is_ok()
        );
        // Zero std_dev degrades to constant -- verify sampling returns mean.
        let env = default_env();
        let mut src = stochastic(
            DistributionKind::Gaussian {
                mean: 5.0,
                std_dev: 0.0,
            },
            [20_u8; 32],
        );
        assert_eq!(src.value_at(&env).unwrap(), 5.0);
    }

    #[test]
    fn validate_boundary_uniform_low_eq_high() {
        assert!(
            DistributionKind::Uniform {
                low: 3.0,
                high: 3.0
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_boundary_lognormal_zero_sigma() {
        assert!(
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 0.0
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_boundary_bernoulli_zero_and_one() {
        assert!(DistributionKind::Bernoulli { p: 0.0 }.validate().is_ok());
        assert!(DistributionKind::Bernoulli { p: 1.0 }.validate().is_ok());

        // p=0 always returns 0, p=1 always returns 1
        let env = default_env();
        let mut src0 = stochastic(DistributionKind::Bernoulli { p: 0.0 }, [21_u8; 32]);
        for _ in 0..10 {
            assert_eq!(src0.value_at(&env).unwrap(), 0.0);
        }
        let mut src1 = stochastic(DistributionKind::Bernoulli { p: 1.0 }, [22_u8; 32]);
        for _ in 0..10 {
            assert_eq!(src1.value_at(&env).unwrap(), 1.0);
        }
    }

    // ── Parse-boundary validation tests ──────────────────────────────

    /// Every struct variant of `ScheduleSourceConfig` rejects an unexpected
    /// key at the parse boundary, and the same payload without the extra key
    /// round-trips. The tuple `Constant` variant has no named fields for
    /// `deny_unknown_fields` to guard; it is not a persisted wire form.
    #[test]
    fn schedule_source_config_rejects_unknown_fields_across_every_struct_variant() {
        let valid = [
            serde_json::json!({
                "kind": "daily_profile",
                "weekday": vec![0.0; 24],
                "weekend": vec![0.0; 24],
            }),
            serde_json::json!({"kind": "column_ref", "col_idx": 3}),
            serde_json::json!({
                "kind": "solar_aware",
                "daytime_fraction": 0.1,
                "evening_fraction": 0.2,
                "overnight_fraction": 0.3,
                "dusk_altitude_threshold_deg": 0.0,
                "dawn_altitude_threshold_deg": -6.0,
            }),
            serde_json::json!({
                "kind": "time_windows",
                "windows": [],
                "default": null,
            }),
        ];
        for payload in &valid {
            let parsed: ScheduleSourceConfig =
                serde_json::from_value(payload.clone()).expect("valid payload parses");
            let round = serde_json::to_value(&parsed).expect("parsed payload serializes");
            let recovered: ScheduleSourceConfig =
                serde_json::from_value(round).expect("the parsed payload round-trips");
            assert_eq!(recovered, parsed);

            let mut with_unknown = payload.as_object().expect("object payload").clone();
            with_unknown.insert("typo_field".to_string(), serde_json::json!(1));
            let result: Result<ScheduleSourceConfig, _> =
                serde_json::from_value(serde_json::Value::Object(with_unknown));
            let err = result.expect_err("an unknown field must be rejected");
            assert!(
                err.to_string().contains("typo_field"),
                "the error names the unknown field, got: {err}"
            );
        }
    }

    /// Every distribution kind rejects malformed parameters at the parse
    /// boundary, standalone and nested inside a `TimeWindows` window's noise.
    #[test]
    fn malformed_distribution_kinds_are_rejected_at_the_parse_boundary() {
        let malformed = [
            serde_json::json!({"Gaussian": {"mean": 0.0, "std_dev": -1.0}}),
            serde_json::json!({"Gaussian": {"mean": 0.0, "std_dev": 1.0, "typo": 1}}),
            serde_json::json!({"Uniform": {"low": 1.0, "high": 1.0}}),
            serde_json::json!({"LogNormal": {"mu": 0.0, "sigma": 0.0}}),
            serde_json::json!({"Exponential": {"lambda": 0.0}}),
            serde_json::json!({"Poisson": {"lambda": -1.0}}),
            serde_json::json!({"Bernoulli": {"p": 1.5}}),
        ];
        for payload in &malformed {
            assert!(
                serde_json::from_value::<DistributionKind>(payload.clone()).is_err(),
                "a malformed distribution must fail the parse: {payload}"
            );
        }

        let nested = serde_json::json!({
            "kind": "time_windows",
            "windows": [{
                "day": "Any",
                "start_minute": 0,
                "end_minute": 1440,
                "value": 20.0,
                "noise": {"Gaussian": {"mean": 0.0, "std_dev": -1.0}},
            }],
            "default": null,
        });
        let err = serde_json::from_value::<ScheduleSourceConfig>(nested)
            .expect_err("a nested malformed distribution must fail the parse");
        assert!(
            err.to_string().contains("std_dev"),
            "the error names the offending parameter, got: {err}"
        );
    }

    /// Valid distribution kinds survive the `RawDistributionKind` round trip
    /// unchanged, so the parse-boundary validation is transparent to them.
    #[test]
    fn valid_distribution_kinds_round_trip_through_the_parse_boundary() {
        let valid = [
            DistributionKind::Gaussian {
                mean: 1.0,
                std_dev: 2.0,
            },
            DistributionKind::Uniform {
                low: 0.0,
                high: 1.0,
            },
            DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 1.0,
            },
            DistributionKind::Exponential { lambda: 2.0 },
            DistributionKind::Poisson { lambda: 3.0 },
            DistributionKind::Bernoulli { p: 0.5 },
        ];
        for kind in valid {
            let json = serde_json::to_value(&kind).expect("serializes");
            let recovered: DistributionKind =
                serde_json::from_value(json).expect("a valid distribution parses");
            assert_eq!(recovered, kind);
        }
    }

    /// Validation does not consume randomness or otherwise change the
    /// established sample sequence for any valid distribution.
    #[test]
    fn valid_distribution_samples_match_the_established_rng_sequences() {
        let cases = [
            (
                DistributionKind::Gaussian {
                    mean: 1.0,
                    std_dev: 2.0,
                },
                [
                    13_830_363_383_800_631_676,
                    4_611_906_531_153_576_097,
                    4_605_697_687_202_878_189,
                ],
            ),
            (
                DistributionKind::Uniform {
                    low: 0.0,
                    high: 1.0,
                },
                [
                    4_590_196_796_261_597_008,
                    4_605_085_707_748_998_170,
                    4_601_778_449_486_551_768,
                ],
            ),
            (
                DistributionKind::LogNormal {
                    mu: 0.0,
                    sigma: 1.0,
                },
                [
                    4_600_369_412_280_088_479,
                    4_610_476_611_474_228_361,
                    4_606_469_822_148_789_765,
                ],
            ),
            (
                DistributionKind::Exponential { lambda: 2.0 },
                [
                    4_586_007_208_749_683_843,
                    4_599_568_457_048_456_762,
                    4_593_993_923_387_547_107,
                ],
            ),
            (
                DistributionKind::Poisson { lambda: 3.0 },
                [
                    4_611_686_018_427_387_904,
                    4_617_315_517_961_601_024,
                    4_616_189_618_054_758_400,
                ],
            ),
            (
                DistributionKind::Bernoulli { p: 0.5 },
                [4_607_182_418_800_017_408, 0, 4_607_182_418_800_017_408],
            ),
        ];
        for (kind, expected) in cases {
            let mut rng = ChaCha8Rng::from_seed([42_u8; 32]);
            let actual = [
                kind.sample(&mut rng).expect("first valid draw").to_bits(),
                kind.sample(&mut rng).expect("second valid draw").to_bits(),
                kind.sample(&mut rng).expect("third valid draw").to_bits(),
            ];
            assert_eq!(actual, expected, "sequence changed for {kind:?}");
        }
    }

    /// A direct-Rust instance carrying invalid parameters fails `sample`
    /// before any RNG draw, leaving the RNG word position untouched.
    #[test]
    fn sample_rejects_invalid_distribution_without_advancing_the_rng() {
        let mut rng = ChaCha8Rng::from_seed([31_u8; 32]);
        let before = rng.get_word_pos();
        let err = DistributionKind::Gaussian {
            mean: 0.0,
            std_dev: -1.0,
        }
        .sample(&mut rng)
        .expect_err("negative std_dev must fail");
        assert!(err.to_string().contains("std_dev"), "got: {err}");
        assert_eq!(
            rng.get_word_pos(),
            before,
            "an invalid sample must not consume RNG state"
        );
    }

    /// A direct-Rust `ScheduleSource::Stochastic` instance built without serde
    /// fails at its first draw without advancing the RNG or the draw count.
    #[test]
    fn stochastic_source_with_invalid_distribution_fails_without_advancing() {
        let env = default_env();
        let mut src = stochastic(DistributionKind::Exponential { lambda: 0.0 }, [32_u8; 32]);
        let (before_pos, before_count) = match &src {
            ScheduleSource::Stochastic {
                rng, draw_count, ..
            } => (rng.get_word_pos(), *draw_count),
            _ => unreachable!("helper builds a stochastic source"),
        };
        let err = src
            .value_at(&env)
            .expect_err("a direct-Rust invalid distribution must fail");
        assert!(err.to_string().contains("lambda"), "got: {err}");
        match &src {
            ScheduleSource::Stochastic {
                rng, draw_count, ..
            } => {
                assert_eq!(
                    rng.get_word_pos(),
                    before_pos,
                    "an invalid sample must not consume RNG state"
                );
                assert_eq!(*draw_count, before_count, "draw_count must not advance");
            }
            _ => unreachable!("helper builds a stochastic source"),
        }
    }

    #[test]
    fn stochastic_partial_eq_differs_on_clamp() {
        let seed = [23_u8; 32];
        let kind = DistributionKind::Gaussian {
            mean: 0.0,
            std_dev: 1.0,
        };
        let a = ScheduleSource::Stochastic {
            kind: kind.clone(),
            seed,
            draw_count: 0,
            rng: ChaCha8Rng::from_seed(seed),
            clamp_min: Some(0.0),
            clamp_max: None,
        };
        let b = ScheduleSource::Stochastic {
            kind,
            seed,
            draw_count: 0,
            rng: ChaCha8Rng::from_seed(seed),
            clamp_min: None,
            clamp_max: None,
        };
        assert_ne!(a, b);
    }

    #[test]
    fn stochastic_state_reset_zeroes_draw_count() {
        let env = default_env();
        let mut src = stochastic(
            DistributionKind::Gaussian {
                mean: 0.0,
                std_dev: 1.0,
            },
            [24_u8; 32],
        );
        for _ in 0..5 {
            src.value_at(&env).unwrap();
        }
        src.reset();
        match &src {
            ScheduleSource::Stochastic { draw_count, .. } => {
                assert_eq!(*draw_count, 0, "reset should zero draw_count");
            }
            _ => panic!("expected Stochastic"),
        }
    }

    #[test]
    fn noisy_time_windows_reset_zeroes_draw_count() {
        let mut env = default_env();
        let utc = FixedOffset::east_opt(0).expect("offset");
        env.current_time = utc
            .with_ymd_and_hms(2026, 1, 5, 10, 0, 0)
            .single()
            .expect("valid timestamp");

        let mut source = ScheduleSource::noisy_time_windows(
            vec![TimeWindow::with_noise(
                DayFilter::Any,
                0,
                1440,
                10.0,
                DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 1.0,
                },
                None,
                None,
            )],
            None,
            [25_u8; 32],
        );
        for _ in 0..5 {
            source.value_at(&env).unwrap();
        }
        source.reset();
        match &source {
            ScheduleSource::TimeWindows { rng_state, .. } => {
                let st = rng_state.as_ref().unwrap();
                assert_eq!(st.draw_count, 0, "reset should zero draw_count");
            }
            _ => panic!("expected TimeWindows"),
        }
    }

    #[test]
    #[should_panic(expected = "no window has noise")]
    fn noisy_time_windows_panics_without_any_noise() {
        ScheduleSource::noisy_time_windows(
            vec![TimeWindow::new(DayFilter::Any, 0, 1440, 10.0)],
            None,
            [26_u8; 32],
        );
    }

    #[test]
    fn season_filter_contains_month_all() {
        for m in 1..=12 {
            assert!(
                SeasonFilter::All.contains_month(m),
                "All should match month {m}"
            );
        }
    }

    #[test]
    fn season_filter_contains_month_summer() {
        for m in 1..=12 {
            let expected = (6..=9).contains(&m);
            assert_eq!(
                SeasonFilter::Summer.contains_month(m),
                expected,
                "Summer mismatch for month {m}"
            );
        }
    }

    #[test]
    fn season_filter_contains_month_winter() {
        for m in 1..=12 {
            let expected = !(6..=9).contains(&m);
            assert_eq!(
                SeasonFilter::Winter.contains_month(m),
                expected,
                "Winter mismatch for month {m}"
            );
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "month out of range")]
    fn season_filter_debug_asserts_invalid_month_zero() {
        SeasonFilter::All.contains_month(0);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "month out of range")]
    fn season_filter_debug_asserts_invalid_month_thirteen() {
        SeasonFilter::All.contains_month(13);
    }

    #[test]
    fn seasonal_split_is_summer_normal_range() {
        let split = SeasonalSplit::new(6, 9).unwrap();
        assert!(split.is_summer(6));
        assert!(split.is_summer(9));
        assert!(!split.is_summer(5));
        assert!(!split.is_summer(10));
    }

    #[test]
    fn seasonal_split_is_summer_wrapping() {
        let split = SeasonalSplit::new(11, 2).unwrap();
        assert!(split.is_summer(11));
        assert!(split.is_summer(12));
        assert!(split.is_summer(1));
        assert!(split.is_summer(2));
        assert!(!split.is_summer(3));
        assert!(!split.is_summer(10));
    }

    #[test]
    fn seasonal_split_rejects_invalid_months() {
        assert!(SeasonalSplit::new(0, 9).is_err());
        assert!(SeasonalSplit::new(6, 13).is_err());
        assert!(SeasonalSplit::new(0, 0).is_err());
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn season_filter_invalid_month_returns_false_in_release() {
        assert!(!SeasonFilter::All.contains_month(0));
        assert!(!SeasonFilter::All.contains_month(13));
        assert!(!SeasonFilter::Summer.contains_month(0));
        assert!(!SeasonFilter::Winter.contains_month(255));
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn seasonal_split_invalid_month_returns_false_in_release() {
        let split = SeasonalSplit::new(6, 9).unwrap();
        assert!(!split.is_summer(0));
        assert!(!split.is_summer(13));
    }

    #[test]
    fn seasonal_split_has_seasonal_true_for_partial_range() {
        let split = SeasonalSplit::new(6, 9).unwrap();
        assert!(split.has_seasonal());
    }

    #[test]
    fn seasonal_split_has_seasonal_false_for_full_year_non_wrapping() {
        let split = SeasonalSplit::new(1, 12).unwrap();
        assert!(!split.has_seasonal());
    }

    #[test]
    fn seasonal_split_has_seasonal_false_for_full_year_wrapping() {
        let split = SeasonalSplit::new(2, 1).unwrap();
        assert!(!split.has_seasonal());
    }

    #[test]
    fn season_contains_month_southern_hemisphere_summer() {
        let split = SeasonalSplit::new(12, 2).unwrap();
        assert!(split.has_seasonal());
        let split_ref = Some(&split);
        // December, January, February are summer
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 12));
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 1));
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 2));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 12));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 1));
        // July is winter
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 7));
        assert!(season_contains_month(SeasonFilter::Winter, split_ref, 7));
        // All always passes
        assert!(season_contains_month(SeasonFilter::All, split_ref, 7));
        assert!(season_contains_month(SeasonFilter::All, split_ref, 12));
    }

    #[test]
    fn season_contains_month_custom_range_may_to_october() {
        let split = SeasonalSplit::new(5, 10).unwrap();
        let split_ref = Some(&split);
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 5));
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 10));
        assert!(season_contains_month(SeasonFilter::Winter, split_ref, 11));
        assert!(season_contains_month(SeasonFilter::Winter, split_ref, 4));
    }

    #[test]
    fn season_contains_month_fallback_when_none() {
        // None → June–September default
        assert!(season_contains_month(SeasonFilter::Summer, None, 7));
        assert!(!season_contains_month(SeasonFilter::Summer, None, 12));
        assert!(season_contains_month(SeasonFilter::Winter, None, 12));
        assert!(!season_contains_month(SeasonFilter::Winter, None, 7));
    }

    #[test]
    fn season_contains_month_fallback_when_full_year_split() {
        let split = SeasonalSplit::new(1, 12).unwrap();
        assert!(!split.has_seasonal());
        let split_ref = Some(&split);
        // Falls back to June–September default
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 7));
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 12));
    }

    #[test]
    fn season_contains_month_fallback_matches_hardcoded_behavior() {
        // Regression: when no split or has_seasonal() == false, results must
        // match the existing hardcoded SeasonFilter::contains_month().
        for m in 1..=12u8 {
            for season in [
                SeasonFilter::All,
                SeasonFilter::Summer,
                SeasonFilter::Winter,
                SeasonFilter::Shoulder,
            ] {
                assert_eq!(
                    season_contains_month(season, None, m),
                    season.contains_month(m),
                    "mismatch for {season:?} month {m}"
                );
            }
        }
        let full_year = SeasonalSplit::new(1, 12).unwrap();
        assert!(!full_year.has_seasonal());
        for m in 1..=12u8 {
            for season in [
                SeasonFilter::All,
                SeasonFilter::Summer,
                SeasonFilter::Winter,
                SeasonFilter::Shoulder,
            ] {
                assert_eq!(
                    season_contains_month(season, Some(&full_year), m),
                    season.contains_month(m),
                    "mismatch for {season:?} month {m} with full-year split"
                );
            }
        }
    }

    #[test]
    fn seasonal_split_is_shoulder_normal_range() {
        let split = SeasonalSplit::with_shoulder(6, 9, Some(4), Some(5)).unwrap();
        assert!(split.is_shoulder(4));
        assert!(split.is_shoulder(5));
        assert!(!split.is_shoulder(3));
        assert!(!split.is_shoulder(6));
        assert!(!split.is_shoulder(10));
    }

    #[test]
    fn seasonal_split_is_shoulder_october() {
        let split = SeasonalSplit::with_shoulder(6, 9, Some(10), Some(10)).unwrap();
        assert!(split.is_shoulder(10));
        assert!(!split.is_shoulder(9));
        assert!(!split.is_shoulder(11));
    }

    #[test]
    fn seasonal_split_is_shoulder_wrapping() {
        // Shoulder wraps around year boundary (e.g. Nov+Apr = southern spring)
        let split = SeasonalSplit::with_shoulder(12, 2, Some(10), Some(11)).unwrap();
        assert!(split.is_shoulder(10));
        assert!(split.is_shoulder(11));
        assert!(!split.is_shoulder(9));
        assert!(!split.is_shoulder(12));
        assert!(!split.is_shoulder(3));
    }

    #[test]
    fn seasonal_split_without_shoulder_returns_false() {
        let split = SeasonalSplit::new(6, 9).unwrap();
        assert!(!split.has_shoulder());
        for m in 1..=12u8 {
            assert!(!split.is_shoulder(m), "month {m} should not be shoulder");
        }
    }

    #[test]
    fn seasonal_split_with_shoulder_rejects_mixed_some_none() {
        assert!(SeasonalSplit::with_shoulder(6, 9, Some(4), None).is_err());
        assert!(SeasonalSplit::with_shoulder(6, 9, None, Some(4)).is_err());
    }

    #[test]
    fn season_contains_month_shoulder_with_split() {
        // summer=Jun-Sep(6-9), shoulder=Apr-May(4-5)+Oct(10)
        let split = SeasonalSplit::with_shoulder(6, 9, Some(4), Some(5)).unwrap();
        let split_ref = Some(&split);

        // Summer months match Summer only
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 7));
        assert!(!season_contains_month(SeasonFilter::Shoulder, split_ref, 7));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 7));

        // Shoulder months match Shoulder only
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 4));
        assert!(season_contains_month(SeasonFilter::Shoulder, split_ref, 4));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 4));

        // Winter months (non-summer, non-shoulder) match Winter only
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 12));
        assert!(!season_contains_month(
            SeasonFilter::Shoulder,
            split_ref,
            12
        ));
        assert!(season_contains_month(SeasonFilter::Winter, split_ref, 12));

        // All matches every month
        assert!(season_contains_month(SeasonFilter::All, split_ref, 1));
        assert!(season_contains_month(SeasonFilter::All, split_ref, 7));
        assert!(season_contains_month(SeasonFilter::All, split_ref, 12));
    }

    #[test]
    fn season_contains_month_shoulder_without_split_config_falls_back_to_all() {
        // Without shoulder configured, Shoulder season matches every month (safe default)
        let split = SeasonalSplit::new(6, 9).unwrap();
        let split_ref = Some(&split);
        for m in 1..=12u8 {
            assert!(season_contains_month(SeasonFilter::Shoulder, split_ref, m));
        }
    }

    #[test]
    fn season_contains_month_shoulder_with_null_split_falls_back_to_all() {
        for m in 1..=12u8 {
            assert!(season_contains_month(SeasonFilter::Shoulder, None, m));
        }
    }

    #[test]
    fn season_contains_month_summer_excludes_shoulder_overlap() {
        // Defence-in-depth: if an overlapping split is constructed outside
        // of with_shoulder() (e.g. manual field assignment or deserialisation),
        // season_contains_month must still exclude shoulder months from Summer
        // (shoulder takes precedence). Construct the split directly to test this
        // code path since with_shoulder() now rejects overlap at construction.
        // summer=Jun-Sep(6-9), shoulder=Aug-Oct(8-10) — overlap at Aug(8), Sep(9)
        let split = SeasonalSplit {
            summer_start_month: 6,
            summer_end_month: 9,
            shoulder_start: Some(8),
            shoulder_end: Some(10),
        };
        let split_ref = Some(&split);

        // Month 8 (Aug) and 9 (Sep): overlap — Summer must NOT match (shoulder wins)
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 8));
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 9));

        // Month 8 and 9: Shoulder must match
        assert!(season_contains_month(SeasonFilter::Shoulder, split_ref, 8));
        assert!(season_contains_month(SeasonFilter::Shoulder, split_ref, 9));

        // Month 8 and 9: Winter must NOT match
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 8));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 9));

        // Month 7 (Jul): pure summer, no overlap — Summer matches, Shoulder/Winter don't
        assert!(season_contains_month(SeasonFilter::Summer, split_ref, 7));
        assert!(!season_contains_month(SeasonFilter::Shoulder, split_ref, 7));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 7));

        // Month 10 (Oct): pure shoulder, no overlap — Shoulder matches, Summer/Winter don't
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 10));
        assert!(season_contains_month(SeasonFilter::Shoulder, split_ref, 10));
        assert!(!season_contains_month(SeasonFilter::Winter, split_ref, 10));

        // Month 12 (Dec): pure winter
        assert!(!season_contains_month(SeasonFilter::Summer, split_ref, 12));
        assert!(!season_contains_month(
            SeasonFilter::Shoulder,
            split_ref,
            12
        ));
        assert!(season_contains_month(SeasonFilter::Winter, split_ref, 12));
    }

    #[test]
    fn seasonal_split_with_shoulder_rejects_shoulder_summer_overlap() {
        // Normal non-overlapping ranges succeed at construction
        assert!(SeasonalSplit::with_shoulder(6, 9, Some(4), Some(5)).is_ok());

        // Wrapping non-overlapping: summer Nov-Feb(11-2), shoulder Mar-Apr(3-4)
        assert!(SeasonalSplit::with_shoulder(11, 2, Some(3), Some(4)).is_ok());

        // Overlapping: summer Jun-Sep(6-9), shoulder Aug-Oct(8-10)
        assert!(SeasonalSplit::with_shoulder(6, 9, Some(8), Some(10)).is_err());

        // Overlapping wrapping: summer Nov-Feb(11-2), shoulder Dec-Mar(12-3)
        assert!(SeasonalSplit::with_shoulder(11, 2, Some(12), Some(3)).is_err());

        // Identical: summer Jun-Sep(6-9), shoulder Jun-Sep(6-9)
        assert!(SeasonalSplit::with_shoulder(6, 9, Some(6), Some(9)).is_err());
    }

    #[test]
    fn billing_cycle_default_is_monthly() {
        assert_eq!(BillingCycle::default(), BillingCycle::Monthly);
    }

    #[test]
    fn billing_cycle_serde_roundtrip() {
        let monthly = BillingCycle::Monthly;
        let json = serde_json::to_string(&monthly).unwrap();
        let back: BillingCycle = serde_json::from_str(&json).unwrap();
        assert_eq!(back, monthly);

        let custom = BillingCycle::Custom(14);
        let json = serde_json::to_string(&custom).unwrap();
        let back: BillingCycle = serde_json::from_str(&json).unwrap();
        assert_eq!(back, custom);
    }

    #[test]
    fn tou_period_serde_roundtrip() {
        let period = TouPeriod {
            name: "on-peak".to_string(),
            schedule: vec![TimeWindow::new(DayFilter::Weekdays, 780, 1260, 0.25)],
            season: SeasonFilter::Summer,
        };
        let json = serde_json::to_string(&period).unwrap();
        let back: TouPeriod = serde_json::from_str(&json).unwrap();
        assert_eq!(back, period);
    }

    #[test]
    fn tou_period_validate_accepts_valid() {
        let period = TouPeriod {
            name: "on-peak".to_string(),
            schedule: vec![TimeWindow::new(DayFilter::Weekdays, 780, 1260, 0.25)],
            season: SeasonFilter::Summer,
        };
        assert!(period.validate().is_ok());

        let empty = TouPeriod {
            name: "empty".to_string(),
            schedule: vec![],
            season: SeasonFilter::All,
        };
        assert!(empty.validate().is_ok());
    }

    #[test]
    fn tou_period_validate_rejects_invalid_window() {
        let bad_start = TouPeriod {
            name: "bad".to_string(),
            schedule: vec![TimeWindow {
                day: DayFilter::Any,
                start_minute: 1440,
                end_minute: 1440,
                value: 0.0,
                noise: None,
                min_value: None,
                max_value: None,
            }],
            season: SeasonFilter::All,
        };
        assert!(bad_start.validate().is_err());

        let zero_width = TouPeriod {
            name: "zero".to_string(),
            schedule: vec![TimeWindow {
                day: DayFilter::Any,
                start_minute: 300,
                end_minute: 300,
                value: 0.0,
                noise: None,
                min_value: None,
                max_value: None,
            }],
            season: SeasonFilter::All,
        };
        assert!(zero_width.validate().is_err());
    }

    // ── ScheduleSource::mean() tests ────────────────────────────────

    #[test]
    fn mean_constant() {
        assert_eq!(ScheduleSource::Constant(42.0).mean(), 42.0);
        assert_eq!(ScheduleSource::Constant(0.0).mean(), 0.0);
    }

    #[test]
    fn mean_daily_profile() {
        let mut weekday = [0.0; 24];
        weekday.fill(1.0); // all hours = 1.0
        let weekend = [0.5; 24];
        let month = [1.0; 12];
        let source = ScheduleSource::DailyProfile {
            weekday,
            weekend,
            month_multipliers: month,
            max_value: 10.0,
        };
        // wd_avg = 1.0, we_avg = 0.5, day_avg = (5*1.0 + 2*0.5)/7 ≈ 0.857
        // month_avg = 1.0, max = 10.0 → ~8.571
        let expected = (5.0 * 1.0 + 2.0 * 0.5) / 7.0 * 10.0;
        assert!((source.mean() - expected).abs() < 1e-10);
    }

    #[test]
    fn mean_stochastic_gaussian() {
        let source = ScheduleSource::Stochastic {
            kind: DistributionKind::Gaussian {
                mean: 30.0,
                std_dev: 5.0,
            },
            seed: [0; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([0; 32]),
            clamp_min: None,
            clamp_max: None,
        };
        assert_eq!(source.mean(), 30.0);
    }

    #[test]
    fn mean_stochastic_clamped() {
        let source = ScheduleSource::Stochastic {
            kind: DistributionKind::Gaussian {
                mean: 100.0,
                std_dev: 10.0,
            },
            seed: [0; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([0; 32]),
            clamp_min: None,
            clamp_max: Some(50.0),
        };
        assert_eq!(source.mean(), 50.0);
    }

    #[test]
    fn mean_shared() {
        let data: Arc<[f64]> = Arc::from(vec![10.0, 20.0, 30.0]);
        let source = ScheduleSource::Shared {
            data,
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        assert!((source.mean() - 20.0).abs() < 1e-10);
    }

    #[test]
    fn mean_shared_empty() {
        let data: Arc<[f64]> = Arc::from(vec![]);
        let source = ScheduleSource::Shared {
            data,
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        assert_eq!(source.mean(), 0.0);
    }

    #[test]
    fn mean_time_windows() {
        let source = ScheduleSource::TimeWindows {
            windows: vec![
                TimeWindow::new(DayFilter::Weekdays, 0, 1440, 21.0),
                TimeWindow::new(DayFilter::Weekends, 0, 1440, 24.0),
            ],
            default: None,
            rng_state: None,
        };
        assert!((source.mean() - 22.5).abs() < 1e-10);
    }

    #[test]
    fn mean_time_windows_empty_with_default() {
        let source = ScheduleSource::TimeWindows {
            windows: vec![],
            default: Some(15.0),
            rng_state: None,
        };
        assert_eq!(source.mean(), 15.0);
    }

    #[test]
    fn mean_time_windows_with_noise_includes_noise_analytical_mean() {
        // When a window carries a noise distribution (e.g. log-normal),
        // mean() must include the distribution's analytical mean, not just
        // the window's value field. This is the pattern used by NoisyTimeWindows
        // archetypes (WfhOccasional, WeekendWarrior) where value=0.0 and the
        // full distribution mean lives in the noise DistributionKind.
        let lognorm_mean = (2.27_f64 + 0.65_f64 * 0.65_f64 / 2.0_f64).exp(); // ≈ 11.95
        let w1 = TimeWindow::with_noise(
            DayFilter::Weekdays,
            0,
            1440,
            0.0,
            DistributionKind::LogNormal {
                mu: 2.27,
                sigma: 0.65,
            },
            None,
            None,
        );
        let w2 = TimeWindow::with_noise(
            DayFilter::Weekends,
            0,
            1440,
            0.0,
            DistributionKind::LogNormal {
                mu: 3.01,
                sigma: 0.65,
            },
            None,
            None,
        );
        let w2_mean = (3.01_f64 + 0.65_f64 * 0.65_f64 / 2.0_f64).exp(); // ≈ 25.06
        let source = ScheduleSource::TimeWindows {
            windows: vec![w1, w2],
            default: None,
            rng_state: None,
        };
        let expected = (lognorm_mean + w2_mean) / 2.0;
        let got = source.mean();
        assert!(
            (got - expected).abs() / expected < 1e-10,
            "TimeWindows mean with log-normal noise: got {got}, expected {expected}"
        );
        assert!(got > 0.0, "mean should be non-zero with log-normal noise");
    }

    #[test]
    fn mean_time_windows_mixed_noise_and_noise_free() {
        // Window with value=42.0 (no noise) + window with value=0.0
        // and noise mean=30.0 → combined mean = (42.0 + 30.0) / 2 = 36.0
        let noisy = TimeWindow::with_noise(
            DayFilter::Weekdays,
            0,
            1440,
            0.0,
            DistributionKind::Gaussian {
                mean: 30.0,
                std_dev: 5.0,
            },
            None,
            None,
        );
        let plain = TimeWindow::new(DayFilter::Weekends, 0, 1440, 42.0);
        let source = ScheduleSource::TimeWindows {
            windows: vec![noisy, plain],
            default: None,
            rng_state: None,
        };
        let got = source.mean();
        assert!(
            (got - 36.0).abs() < 1e-10,
            "mixed noise/noiseless mean: got {got}, expected 36.0"
        );
    }

    // ── DistributionKind::mean() tests ──────────────────────────────

    #[test]
    fn distribution_mean_uniform() {
        let d = DistributionKind::Uniform {
            low: 10.0,
            high: 20.0,
        };
        assert_eq!(d.mean(), 15.0);
    }

    #[test]
    fn distribution_mean_exponential() {
        let d = DistributionKind::Exponential { lambda: 0.5 };
        assert_eq!(d.mean(), 2.0);
    }

    #[test]
    fn distribution_mean_bernoulli() {
        let d = DistributionKind::Bernoulli { p: 0.3 };
        assert!((d.mean() - 0.3).abs() < 1e-10);
    }

    #[test]
    fn distribution_mean_poisson() {
        let d = DistributionKind::Poisson { lambda: 4.5 };
        assert_eq!(d.mean(), 4.5);
    }

    #[test]
    fn distribution_mean_lognormal() {
        let d = DistributionKind::LogNormal {
            mu: 1.0,
            sigma: 0.5,
        };
        // E[X] = exp(mu + sigma²/2) = exp(1.0 + 0.125) = exp(1.125)
        assert!((d.mean() - 1.125_f64.exp()).abs() < 1e-10);
    }

    // ── Stateless contract ──────────────────────────────────────────

    /// Every deterministic source shape evaluates identically through
    /// `value_at_stateless` and `value_at`, and reports itself stateless.
    #[test]
    fn stateless_sources_match_value_at() {
        let mut env = default_env();
        env.weather.solar_altitude_deg = 45.0;
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 21.0)],
            custom_payload: Some(vec![0.25, 0.5, 0.75]),
            interzone_exchanges: Vec::new(),
        });

        let mut weekday = [0.0; 24];
        weekday[12] = 0.5;
        let mut weekend = [0.0; 24];
        weekend[12] = 0.25;
        let sources = vec![
            ScheduleSource::Constant(0.4),
            ScheduleSource::DailyProfile {
                weekday,
                weekend,
                month_multipliers: [1.0; 12],
                max_value: 1.0,
            },
            ScheduleSource::ColumnRef {
                col_idx: 1,
                boundary: BoundaryPolicy::Clamp,
            },
            ScheduleSource::SolarAware {
                daytime_fraction: 0.6,
                evening_fraction: 0.3,
                overnight_fraction: 0.1,
                month_multipliers: [1.0; 12],
                max_value: 1.0,
                dusk_altitude_threshold_deg: 0.0,
                dawn_altitude_threshold_deg: -6.0,
            },
            ScheduleSource::TimeWindows {
                windows: vec![TimeWindow {
                    day: DayFilter::Any,
                    start_minute: 0,
                    end_minute: 1440,
                    value: 0.8,
                    noise: None,
                    min_value: None,
                    max_value: None,
                }],
                default: None,
                rng_state: None,
            },
        ];

        for source in &sources {
            assert!(source.is_stateless(), "{source:?} is stateless");
            let expected = source.clone().value_at(&env).expect("value_at resolves");
            let actual = source
                .value_at_stateless(&env)
                .expect("value_at_stateless resolves");
            assert_eq!(actual, expected, "{source:?} evaluates identically");
        }
    }

    /// Stateful and stochastic sources have no pure evaluation and are
    /// rejected with the configuration-facing error.
    #[test]
    fn stateless_contract_rejects_stateful_sources() {
        let env = default_env();
        let stochastic = ScheduleSource::Stochastic {
            kind: DistributionKind::Uniform {
                low: 0.0,
                high: 1.0,
            },
            seed: [7; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([7; 32]),
            clamp_min: None,
            clamp_max: None,
        };
        let shared = ScheduleSource::Shared {
            data: Arc::from(vec![0.1, 0.2]),
            cursor: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        let noisy = ScheduleSource::noisy_time_windows(
            vec![TimeWindow {
                day: DayFilter::Any,
                start_minute: 0,
                end_minute: 1440,
                value: 0.5,
                noise: Some(DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 0.01,
                }),
                min_value: None,
                max_value: None,
            }],
            Some(0.5),
            [3; 32],
        );

        for source in [stochastic, shared, noisy] {
            assert!(!source.is_stateless(), "{source:?} is not stateless");
            let err = source
                .value_at_stateless(&env)
                .expect_err("a stateful source has no stateless evaluation");
            assert!(
                err.to_string().contains("stateful or stochastic"),
                "the error names the constraint: {err}"
            );
        }
    }

    /// A `TimeWindows` source that declares noise but carries no rng state
    /// is malformed: it is not stateless, and its evaluation fails closed.
    #[test]
    fn noisy_window_without_rng_state_is_not_stateless() {
        let source = ScheduleSource::TimeWindows {
            windows: vec![TimeWindow {
                day: DayFilter::Any,
                start_minute: 0,
                end_minute: 1440,
                value: 0.5,
                noise: Some(DistributionKind::Gaussian {
                    mean: 0.0,
                    std_dev: 0.01,
                }),
                min_value: None,
                max_value: None,
            }],
            default: Some(0.5),
            rng_state: None,
        };
        assert!(
            !source.is_stateless(),
            "a noisy window without rng state is not a stateless source"
        );
        let err = source
            .value_at_stateless(&default_env())
            .expect_err("the malformed source fails closed");
        assert!(
            err.to_string().contains("noise") && err.to_string().contains("rng_state"),
            "the error names the malformed window: {err}"
        );

        let mut nonmatching = source.clone();
        let ScheduleSource::TimeWindows { windows, .. } = &mut nonmatching else {
            unreachable!("the fixture is a time-window source");
        };
        windows[0].start_minute = 1;
        windows[0].end_minute = 2;
        assert!(!nonmatching.is_stateless());
        assert!(
            nonmatching.value_at_stateless(&default_env()).is_err(),
            "a default must not make a stochastic source valid at 00:00"
        );
    }

    /// A dynamic column value outside `[0, 1]` (or non-finite) fails closed
    /// instead of clamping, while an in-band value passes through.
    #[test]
    fn stateless_contract_rejects_out_of_band_column_values() {
        let mut env = default_env();
        let source = ScheduleSource::ColumnRef {
            col_idx: 0,
            boundary: BoundaryPolicy::Clamp,
        };
        for corrupt in [1.5, -0.1, f64::NAN, f64::INFINITY] {
            env.domains.schedule.set_from(&DomainUpdate {
                domain_id: SCHEDULE_DOMAIN_ID,
                zone_temperatures_c: vec![(ZoneId(1), 21.0)],
                custom_payload: Some(vec![corrupt]),
                interzone_exchanges: Vec::new(),
            });
            let err = source
                .value_at_stateless(&env)
                .expect_err("an out-of-band column value must be rejected");
            assert!(
                err.to_string().contains("outside [0, 1]")
                    || err.to_string().contains("non-finite"),
                "the error names the defect: {err}"
            );
        }
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![(ZoneId(1), 21.0)],
            custom_payload: Some(vec![0.42]),
            interzone_exchanges: Vec::new(),
        });
        assert_eq!(source.value_at_stateless(&env).unwrap(), 0.42);
    }
}
