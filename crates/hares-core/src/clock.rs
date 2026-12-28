//! Simulation clock and time-step management.
//!
//! ## Local Time Convention
//!
//! HARES treats simulation timestamps as **local standard time**. The
//! `.hour()`, `.weekday()`, and `.month()` accessors on `start_time` drive
//! synthetic annual schedule evaluation, daily profiles, and actor logic.
//! Explicitly timestamped CSVs are the exception: offset-aware rows compare
//! exact UTC instants, while naive rows compare local wall-clock fields.
//! For schedule addressing, the clock's [`DstRule`] affects synthetic annual
//! tables alone.
//!
//! For wall-clock-driven inputs, pass the intended local hour in
//! `start_time`. If you mean noon Denver time, pass `12:00` -- not `19:00 UTC`.
//!
//! `SimClock` iterates over timestep indices `0..total_steps()`.
//! `current_time()` maps a step index to its timestamp, inserting one day for
//! every skipped Feb 29 at or before the step's linear position. At iterator
//! exhaustion (`current_step == total_steps()`) it returns that mapped
//! position, which the typical-year skip can place past the step after the
//! last simulated read. A run's reads are half-open: the span they cover ends
//! one `time_res` past the last simulated step, or at `start_time` when
//! `total_steps()` is zero.

#[cfg(feature = "observe")]
use std::cell::Cell;

#[cfg(feature = "observe")]
use chrono::Timelike;
use chrono::{DateTime, Datelike, Duration, FixedOffset, Offset};
use hares_types::DstWindow;

/// The rule a run uses to derive civil (daylight-saving) wall-clock time
/// from its local standard-time clock.
///
/// The simulation's physical state (weather, solar geometry, water mains,
/// cycle and degradation timers, report timestamps) always reads local
/// standard time. A `DstRule` shifts only the schedule-driven domains to the
/// civil clock: a whole-day fixed-date window or an IANA zone's own
/// transitions. Every rule is a pure function of the standard-time instant,
/// so the offset is recomputed on demand with no stored transition table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DstRule {
    /// No daylight saving: civil time is local standard time.
    #[default]
    None,
    /// A fixed-date annual window: every local standard-time calendar day in
    /// `[begin, end]` observes a one-hour offset, including both endpoints.
    FixedDateWindow(DstWindow),
    /// An IANA timezone's own transition rules, resolved by `chrono-tz`.
    Iana(chrono_tz::Tz),
}

impl DstRule {
    /// Fixed-date daylight-saving shift in seconds (1 hour).
    pub const FIXED_DATE_SHIFT_SECS: i32 = 3_600;

    /// Check that applying this rule's maximum daylight-saving shift to
    /// `base_offset` stays inside chrono's representable `FixedOffset`
    /// range `(-86_400, 86_400)` seconds.
    ///
    /// # Errors
    ///
    /// Returns the out-of-range combined offset in seconds when a fixed-date
    /// window shift would push `base_offset` outside `(-86_400, 86_400)`.
    pub fn validate_base_offset(&self, base_offset: FixedOffset) -> Result<(), i64> {
        match self {
            DstRule::None | DstRule::Iana(_) => Ok(()),
            DstRule::FixedDateWindow(_) => {
                let shifted = i64::from(base_offset.local_minus_utc())
                    + i64::from(Self::FIXED_DATE_SHIFT_SECS);
                if i32::try_from(shifted)
                    .ok()
                    .and_then(FixedOffset::east_opt)
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(shifted)
                }
            }
        }
    }

    /// The daylight-saving offset in seconds at local standard-time
    /// `standard_time`: `0` when daylight saving is not in effect, `3600`
    /// inside a fixed-date window, and the IANA zone's own difference
    /// otherwise.
    #[must_use]
    pub fn offset_seconds_at(&self, standard_time: DateTime<FixedOffset>) -> i32 {
        match self {
            DstRule::None => 0,
            DstRule::FixedDateWindow(window) => {
                // The activity test reads the standard-time date before any
                // offset, matching EnergyPlus's fixed-date rule: a day is
                // wholly in or out of daylight saving.
                if window.is_dst_active_on(standard_time.date_naive()) {
                    Self::FIXED_DATE_SHIFT_SECS
                } else {
                    0
                }
            }
            DstRule::Iana(tz) => {
                let civil = standard_time.with_timezone(tz);
                civil.offset().fix().local_minus_utc() - standard_time.offset().local_minus_utc()
            }
        }
    }

    /// The civil (daylight-saving) wall clock at local standard-time
    /// `standard_time`: the same UTC instant read at the standard offset plus
    /// [`Self::offset_seconds_at`]. Zero-alloc and stack-only.
    #[must_use]
    pub fn civil_time(&self, standard_time: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
        let offset_secs = self.offset_seconds_at(standard_time);
        if offset_secs == 0 {
            return standard_time;
        }
        let civil_offset_secs = standard_time
            .offset()
            .local_minus_utc()
            .checked_add(offset_secs)
            .expect("a daylight-saving offset cannot overflow the fixed-offset range");
        let civil_offset = FixedOffset::east_opt(civil_offset_secs)
            .expect("a daylight-saving offset stays inside the representable range");
        standard_time.with_timezone(&civil_offset)
    }
}

/// Monotonic simulation clock over a fixed horizon.
///
/// Pass `start_time` with the intended local wall-clock time (see module docs).
/// The `.hour()` component is used directly by schedule-based equipment.
///
/// The clock carries a [`DstRule`], and `current_civil_time()` reads the
/// position through it. The fixed-offset clock itself never adjusts for DST
/// -- its `.ordinal()` / `.hour()` may produce wrong calendar-field values
/// during transitions. Use `current_civil_time()` for any calendar-sensitive
/// computation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimClock {
    pub start_time: DateTime<FixedOffset>,
    pub time_res: Duration,
    pub duration: Duration,
    pub(crate) current_step: u64,
    /// Whether Feb 29 days are skipped (not simulated): the typical-year
    /// rule over a weather file that has no Feb 29 records. The clock
    /// steps from the last step of Feb 28 to Mar 1 00:00, no step is
    /// labelled Feb 29, and the run's step count is the calendar steps
    /// less the skipped day's. Weather and synthetic annual schedules share
    /// the 365-day mapping rule (EnergyPlus, "Treat Weather as Actual" = No,
    /// simulates such a leap year as a 365-day year).
    pub skip_feb29: bool,
    /// The daylight-saving rule for civil-time queries.
    /// [`current_civil_time`](Self::current_civil_time) derives the civil wall
    /// clock from the fixed-offset clock position through it.
    pub dst_rule: DstRule,
    /// Observer capture: last civil hour computed by `current_civil_time()`.
    #[cfg(feature = "observe")]
    pub obs_civil_hour: Cell<Option<u32>>,
    /// Observer capture: last civil ordinal (day of year) computed by `current_civil_time()`.
    #[cfg(feature = "observe")]
    pub obs_civil_ordinal: Cell<Option<u32>>,
    /// Observer capture: last fixed-offset hour from `current_time()` at civil query time.
    #[cfg(feature = "observe")]
    pub obs_fixed_offset_hour: Cell<Option<u32>>,
}

impl SimClock {
    /// Create a simulation clock starting at `start_time` (local time).
    ///
    /// The total number of steps is the integer floor `duration / time_res`.
    /// If `duration` is not an exact multiple of `time_res`, the remainder is
    /// truncated and a warning is emitted. Callers should ensure `duration`
    /// is divisible by `time_res` to avoid unintended horizon shortening.
    #[must_use]
    pub fn new(start_time: DateTime<FixedOffset>, time_res: Duration, duration: Duration) -> Self {
        let res = time_res.num_seconds();
        if res > 0 {
            let duration_secs = duration.num_seconds();
            if duration_secs > 0 {
                let remainder = duration_secs % res;
                if remainder != 0 {
                    let effective = duration_secs - remainder;
                    tracing::warn!(
                        duration_secs = duration_secs,
                        time_res_secs = res,
                        truncated_remainder_secs = remainder,
                        effective_duration_secs = effective,
                        "SimClock duration is not an exact multiple of time resolution; remainder will be truncated"
                    );
                }
            }
        }
        Self {
            start_time,
            time_res,
            duration,
            current_step: 0,
            skip_feb29: false,
            dst_rule: DstRule::None,
            #[cfg(feature = "observe")]
            obs_civil_hour: Cell::new(None),
            #[cfg(feature = "observe")]
            obs_civil_ordinal: Cell::new(None),
            #[cfg(feature = "observe")]
            obs_fixed_offset_hour: Cell::new(None),
        }
    }

    /// Current timestep index.
    #[must_use]
    pub fn current_step(&self) -> u64 {
        self.current_step
    }

    /// Current local time at the active step index.
    ///
    /// With `skip_feb29` set, the mapping from the step index to time
    /// inserts one day for every skipped Feb 29 at or before the step's
    /// linear position: the step whose linear time would land on a Feb 29
    /// lands on Mar 1 00:00, no step is labelled Feb 29, and every later
    /// date reads its own calendar date.
    #[must_use]
    pub fn current_time(&self) -> DateTime<FixedOffset> {
        self.time_at_step(self.current_step)
    }

    /// The half-open end of a run's reads for `steps` steps from step 0: one
    /// time resolution past the last simulated step's mapped timestamp, or
    /// `start_time` when `steps` is zero (a run with no reads). This is the
    /// span a caller must check schedule coverage against, and it differs from
    /// `current_time()` at `current_step == total_steps()` when the
    /// typical-year skip maps that exhaustion position forward a day.
    #[must_use]
    pub(crate) fn mapped_end_for_steps(&self, steps: u64) -> DateTime<FixedOffset> {
        match steps.checked_sub(1) {
            None => self.start_time,
            Some(last_step) => self.time_at_step(last_step) + self.time_res,
        }
    }

    /// The mapped local time at an arbitrary step index, without mutating the
    /// clock.
    fn time_at_step(&self, step: u64) -> DateTime<FixedOffset> {
        let time_res_secs = self.time_res.num_seconds();
        let step_secs = i64::try_from(step).unwrap_or(i64::MAX);
        let linear = self.start_time + Duration::seconds(time_res_secs.saturating_mul(step_secs));
        if !self.skip_feb29 {
            return linear;
        }
        let skipped_days = skipped_feb29_days_from_start(self.start_time, linear);
        linear + Duration::days(i64::from(skipped_days))
    }

    /// DST-aware civil (wall-clock) time at the current step.
    ///
    /// The fixed-offset clock position read at the offset the clock's
    /// [`DstRule`] derives, so calendar fields (`.ordinal()`, `.hour()`,
    /// `.minute()`) reflect the civil wall clock instead of the standard-time
    /// digits. With [`DstRule::None`] the result equals [`Self::current_time`].
    ///
    /// Invariant: the conversion preserves the UTC instant, because the civil
    /// representation references the same instant at the shifted offset. The
    /// naive-local hour of the fixed-offset clock may differ from the civil
    /// hour during DST transitions.
    #[must_use]
    pub fn current_civil_time(&self) -> DateTime<FixedOffset> {
        let fixed = self.current_time();
        let civil = self.dst_rule.civil_time(fixed);

        #[cfg(feature = "observe")]
        {
            self.obs_civil_hour.set(Some(civil.hour()));
            self.obs_civil_ordinal.set(Some(civil.ordinal()));
            self.obs_fixed_offset_hour.set(Some(fixed.hour()));
        }

        civil
    }

    /// Total number of simulation steps.
    ///
    /// Uses integer floor division `duration / time_res`. With
    /// `skip_feb29` set, the count is the run's simulated step count: the
    /// calendar steps less every skipped Feb 29's steps inside the
    /// interval `[start, start + duration)`.
    #[must_use]
    pub fn total_steps(&self) -> u64 {
        let res = self.time_res.num_seconds();
        if res <= 0 {
            return 0;
        }
        let duration_secs = self.duration.num_seconds();
        if duration_secs <= 0 {
            return 0;
        }
        let calendar_steps = u64::try_from(duration_secs / res).unwrap_or(0);
        if !self.skip_feb29 {
            return calendar_steps;
        }
        let end = self.start_time + self.duration;
        let skipped_secs = skipped_feb29_seconds(self.start_time, end);
        let skipped_steps = u64::try_from(skipped_secs / res).unwrap_or(0);
        calendar_steps.saturating_sub(skipped_steps)
    }
}

/// The Feb 29 midnight of `year` at `offset`, when that year has one and
/// the offset resolves it unambiguously. The single date-construction the
/// skip helpers share.
fn feb29_midnight(offset: FixedOffset, year: i32) -> Option<DateTime<FixedOffset>> {
    use chrono::TimeZone;
    let feb29 = chrono::NaiveDate::from_ymd_opt(year, 2, 29)?;
    offset
        .from_local_datetime(&feb29.and_hms_opt(0, 0, 0).expect("midnight"))
        .single()
}

/// The skipped Feb 29 days (their count) from the run's start up to and
/// including the linear position `linear`: every Feb 29 midnight in
/// `[start, linear]`. The step whose linear time lands on a skipped day's
/// midnight lands on the day after it.
pub(crate) fn skipped_feb29_days_from_start(
    start: DateTime<FixedOffset>,
    linear: DateTime<FixedOffset>,
) -> u32 {
    let offset = *start.offset();
    let mut count = 0u32;
    for year in start.year()..=linear.year() {
        let Some(day_start) = feb29_midnight(offset, year) else {
            continue;
        };
        if day_start >= start && day_start <= linear {
            count += 1;
        }
    }
    count
}

/// The Feb 29 midnights in `[start, end]`, chronological, at the run's
/// fixed offset. A caller that maps many linear positions to the run's
/// calendar precomputes this once and advances a monotonic counter over
/// it, reproducing [`skipped_feb29_days_from_start`] without rescanning
/// the year range every step.
pub(crate) fn feb29_midnights(
    start: DateTime<FixedOffset>,
    end: DateTime<FixedOffset>,
) -> Vec<DateTime<FixedOffset>> {
    let offset = *start.offset();
    let mut midnights = Vec::new();
    for year in start.year()..=end.year() {
        let Some(day_start) = feb29_midnight(offset, year) else {
            continue;
        };
        if day_start >= start && day_start <= end {
            midnights.push(day_start);
        }
    }
    midnights
}

/// The seconds of skipped Feb 29 days inside the run's calendar interval
/// `[start, end)`: the overlap of every Feb 29 with the interval.
pub(crate) fn skipped_feb29_seconds(
    start: DateTime<FixedOffset>,
    end: DateTime<FixedOffset>,
) -> i64 {
    use chrono::TimeZone;
    let offset = *start.offset();
    let mut total = 0i64;
    for year in start.year()..=end.year() {
        let Some(feb29) = chrono::NaiveDate::from_ymd_opt(year, 2, 29) else {
            continue;
        };
        let Some(day_start) = offset
            .from_local_datetime(&feb29.and_hms_opt(0, 0, 0).expect("midnight"))
            .single()
        else {
            continue;
        };
        if day_start >= end {
            break;
        }
        let day_end = day_start + Duration::days(1);
        let from = day_start.max(start);
        let to = day_end.min(end);
        if to > from {
            total += (to - from).num_seconds();
        }
    }
    total
}

impl Iterator for SimClock {
    type Item = u64;

    fn next(&mut self) -> Option<Self::Item> {
        let step = self.current_step;
        if step >= self.total_steps() {
            return None;
        }
        self.current_step = self.current_step.saturating_add(1);
        Some(step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thirty_days_at_sixty_seconds_yields_43200_steps() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        let clock = SimClock::new(start, Duration::seconds(60), Duration::days(30));
        assert_eq!(clock.total_steps(), 43_200);
    }

    #[test]
    fn current_time_at_step_zero_equals_start_time() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        let clock = SimClock::new(start, Duration::minutes(5), Duration::hours(1));
        assert_eq!(clock.current_step(), 0);
        assert_eq!(clock.current_time(), start);
    }

    #[test]
    fn current_time_after_exhaustion_is_one_step_past_last_simulated_time() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        let mut clock = SimClock::new(start, Duration::minutes(15), Duration::hours(1));
        let produced: Vec<u64> = clock.by_ref().collect();
        assert_eq!(produced, vec![0, 1, 2, 3]);
        assert_eq!(clock.current_step(), clock.total_steps());
        assert_eq!(clock.current_time(), start + Duration::hours(1));
    }

    #[test]
    fn supports_arbitrary_duration_lengths() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        let clock = SimClock::new(start, Duration::minutes(30), Duration::weeks(2));
        assert_eq!(clock.total_steps(), 672);
    }

    #[test]
    fn total_steps_truncates_remainder_for_non_dividing_duration() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        // 86400s duration / 3300s resolution = 26.18... → 26 steps (600s truncated)
        let clock = SimClock::new(start, Duration::seconds(3300), Duration::days(1));
        assert_eq!(clock.total_steps(), 26);
    }

    #[test]
    fn total_steps_exact_for_evenly_dividing_duration() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        // 86400s duration / 3600s resolution = 24 steps exactly
        let clock = SimClock::new(start, Duration::hours(1), Duration::days(1));
        assert_eq!(clock.total_steps(), 24);
    }

    #[test]
    fn total_steps_zero_when_duration_shorter_than_resolution() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").expect("parse");
        let clock = SimClock::new(start, Duration::hours(1), Duration::minutes(30));
        assert_eq!(clock.total_steps(), 0);
    }

    #[test]
    fn mapped_end_for_steps_is_start_time_for_zero_steps() {
        let start = DateTime::parse_from_rfc3339("2024-02-28T00:00:00-07:00").expect("parse");
        let mut clock = SimClock::new(start, Duration::minutes(15), Duration::hours(48));
        clock.skip_feb29 = true;
        assert_eq!(clock.mapped_end_for_steps(0), start);
    }

    #[test]
    fn mapped_end_for_steps_stops_before_a_skipped_feb29() {
        let start = DateTime::parse_from_rfc3339("2024-02-28T00:00:00-07:00").expect("parse");
        let mut clock = SimClock::new(start, Duration::minutes(15), Duration::hours(48));
        clock.skip_feb29 = true;
        // Feb 29 is skipped, so the 96 steps cover Feb 28 only and the reads
        // end at Feb 29's midnight, one step past the last simulated step.
        assert_eq!(clock.total_steps(), 96);
        assert_eq!(
            clock.mapped_end_for_steps(clock.total_steps()),
            DateTime::parse_from_rfc3339("2024-02-29T00:00:00-07:00").expect("parse")
        );
        // Exhaustion's current_time() maps forward a day, past the actual reads.
        let mut exhausted = clock.clone();
        exhausted.current_step = exhausted.total_steps();
        assert_eq!(
            exhausted.current_time(),
            DateTime::parse_from_rfc3339("2024-03-01T00:00:00-07:00").expect("parse")
        );
    }

    #[test]
    fn mapped_end_for_steps_spans_past_a_skipped_feb29() {
        let start = DateTime::parse_from_rfc3339("2024-02-28T00:00:00-07:00").expect("parse");
        let mut clock = SimClock::new(start, Duration::minutes(15), Duration::hours(72));
        clock.skip_feb29 = true;
        // The 192 steps skip Feb 29 and cover Feb 28 and Mar 1.
        assert_eq!(clock.total_steps(), 192);
        assert_eq!(
            clock.mapped_end_for_steps(clock.total_steps()),
            DateTime::parse_from_rfc3339("2024-03-02T00:00:00-07:00").expect("parse")
        );
    }

    /// The precomputed Feb 29 midnight list is chronological and its prefix
    /// count at any position equals the scalar skip count, so a monotonic
    /// counter over it reproduces `skipped_feb29_days_from_start` exactly.
    #[test]
    fn feb29_midnights_prefix_counts_match_the_scalar_skip_count() {
        let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("parse");
        let end = DateTime::parse_from_rfc3339("2029-01-01T00:00:00-07:00").expect("parse");
        let midnights = feb29_midnights(start, end);
        assert_eq!(
            midnights,
            vec![
                DateTime::parse_from_rfc3339("2024-02-29T00:00:00-07:00").expect("parse"),
                DateTime::parse_from_rfc3339("2028-02-29T00:00:00-07:00").expect("parse"),
            ],
            "the list holds every Feb 29 in the interval, chronological"
        );
        for instant in [start, midnights[0], midnights[1], end] {
            let prefix = midnights
                .iter()
                .filter(|midnight| **midnight <= instant)
                .count();
            assert_eq!(
                prefix,
                skipped_feb29_days_from_start(start, instant) as usize,
                "prefix count at {instant} must match the scalar count"
            );
        }
    }
}
