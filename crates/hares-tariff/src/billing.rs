use std::collections::VecDeque;

use chrono::{DateTime, Datelike, Duration, TimeZone};
use chrono_tz::Tz;
use hares_types::{BillingCycle, HaresError, season_contains_month};

use crate::snapshot::{
    BillingPeriodSummarySnapshot, BillingStateSnapshot, DemandWindowSnapshot, LocalInstant,
    SnapshotError,
};
use crate::types::{RatchetConfig, TieredBlock};

struct DemandWindow {
    samples: Box<[f64]>,
    head: usize,
    count: usize,
    running_sum: f64,
    push_count: u64,
    #[cfg(feature = "observe")]
    partial_window_skips: u64,
}

impl DemandWindow {
    fn new(capacity: usize) -> Self {
        Self {
            samples: vec![0.0; capacity].into_boxed_slice(),
            head: 0,
            count: 0,
            running_sum: 0.0,
            push_count: 0,
            #[cfg(feature = "observe")]
            partial_window_skips: 0,
        }
    }

    /// Pushes one sample of the interval's net import power (W; the
    /// window's samples and averages are watts, the summary converts to
    /// kW once where it prices).
    fn push(&mut self, power_w: f64) {
        let cap = self.samples.len();
        if cap == 0 {
            return;
        }
        self.running_sum -= self.samples[self.head];
        self.samples[self.head] = power_w;
        self.running_sum += power_w;
        self.head = (self.head + 1) % cap;
        if self.count < cap {
            self.count += 1;
        }
        self.push_count += 1;
        if self.push_count.is_multiple_of(1000) {
            self.running_sum = self.samples.iter().sum();
        }
    }

    fn average_full(&mut self) -> Option<f64> {
        if self.count == self.samples.len() {
            Some(self.running_sum / self.count as f64)
        } else {
            #[cfg(feature = "observe")]
            {
                self.partial_window_skips += 1;
            }
            None
        }
    }

    fn reset(&mut self) {
        self.samples.fill(0.0);
        self.head = 0;
        self.count = 0;
        self.running_sum = 0.0;
        self.push_count = 0;
        #[cfg(feature = "observe")]
        {
            self.partial_window_skips = 0;
        }
    }

    /// The window's full mutable state, ring buffer contents included: the
    /// running sum's float history is not reproducible from the samples
    /// alone, so a resumed window pushes on exactly as the original did.
    pub(crate) fn snapshot(&self) -> DemandWindowSnapshot {
        DemandWindowSnapshot {
            samples: self.samples.to_vec(),
            head: self.head,
            count: self.count,
            running_sum: self.running_sum,
            push_count: self.push_count,
        }
    }

    /// Rebuilds a window from its snapshot. The rebuilt window is sized
    /// from the snapshot itself: the samples vector's length is the
    /// capacity the window's configuration computes, and the caller's
    /// snapshot must come from a window of that capacity. The samples, the
    /// ring position, the count, the running sum and the push count restore
    /// as they were.
    pub(crate) fn from_snapshot(snapshot: DemandWindowSnapshot) -> Self {
        let mut window = Self::new(snapshot.samples.len());
        window.samples.copy_from_slice(&snapshot.samples);
        window.head = snapshot.head;
        window.count = snapshot.count;
        window.running_sum = snapshot.running_sum;
        window.push_count = snapshot.push_count;
        window
    }
}

/// One per-step set of billing inputs, grouped to keep the
/// [`BillingState::update`] hot-path signature readable. All fields are
/// copied, so passing by value adds no allocation. The units are SI:
/// powers in watts, energies in joules, exactly as the field names say.
#[derive(Clone, Copy, Debug)]
pub struct BillingStep {
    /// Net metered power this step (W; export negative).
    pub net_power_w: f64,
    /// Step length (s).
    pub dt_seconds: f64,
    /// Import price this step [USD/kWh].
    pub import_price: f64,
    /// Export price this step [USD/kWh].
    pub export_price: f64,
    /// Time-of-use period index for energy/peak accounting.
    pub period_idx: u16,
    /// Demand-window TOU period index.
    pub demand_period_idx: u16,
    /// EV import energy this step (J), tracked separately for CPP events.
    pub ev_import_j: f64,
}

pub struct BillingState {
    pub(crate) period_start: DateTime<Tz>,
    pub(crate) period_end: DateTime<Tz>,
    /// The anniversary anchor: the first period's start day of month,
    /// carried unchanged across the closes, so every period end is the
    /// anchor day clamped to its month's length and a clamped boundary
    /// never drifts the chain. A mid-run attach keeps the run's own
    /// anchor: the containing-period walk starts from it.
    pub(crate) anchor_day: u32,
    /// When the tariff became active within the open period: the period
    /// start for a period opened at its own boundary, or the attach or
    /// switch instant for the containing period a tariff joins mid-way. A
    /// period whose `active_since` is later than its start bills its fixed
    /// and demand charges prorated to the active span.
    pub(crate) active_since: DateTime<Tz>,
    pub(crate) cumulative_import_j: f64,
    pub(crate) cumulative_export_j: f64,
    pub(crate) cumulative_energy_cost_usd: f64,
    pub(crate) cumulative_export_credit_usd: f64,
    pub(crate) peak_demand_w: f64,
    /// Per-period peak demand (indexed by period name table index from evaluator).
    pub(crate) period_peak_demand_w: Vec<f64>,
    pub(crate) prior_peaks_w: VecDeque<f64>,
    /// Per-period prior peak history for TOU demand ratchet.
    prior_period_peaks_w: Vec<VecDeque<f64>>,
    demand_window: DemandWindow,
    billing_cycle: BillingCycle,
    max_prior_periods: usize,
    /// Running count of CPP event hours triggered so far this annual cycle.
    /// Persists across billing period resets; only reset on annual boundary.
    pub(crate) running_cpp_event_hours: u32,
    /// Hour-of-year index of the last CPP event hour that was counted toward
    /// the limit. Used to avoid double-counting within the same hour for
    /// sub-hour timesteps.
    last_cpp_hour: Option<usize>,
    /// Cumulative EV kWh tracked for observer / billing transparency.
    pub(crate) cumulative_ev_j: f64,
    /// Steps folded into the open period since it opened. A period that has
    /// folded no step holds nothing billable: a tariff replacement over such
    /// a period closes nothing.
    pub(crate) steps_in_period: u64,
}

fn days_in_month(year: i32, month: u32) -> u32 {
    use chrono::NaiveDate;
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next =
        NaiveDate::from_ymd_opt(next_year, next_month, 1).expect("valid NaiveDate for day=1");
    let this = NaiveDate::from_ymd_opt(year, month, 1).expect("valid NaiveDate for day=1");
    (next - this).num_days() as u32
}

fn compute_period_end(
    start: DateTime<Tz>,
    cycle: BillingCycle,
) -> Result<DateTime<Tz>, HaresError> {
    period_end_from_anchor(start, start.day(), cycle)
}

/// The first instant at or after the wall-clock midnight of `year`,
/// `month`, `day` in `tz`. A zone that skips that midnight
/// (America/Santiago moves 00:00 to 01:00 on the first Sunday of
/// September; America/Havana and Asia/Beirut run the same
/// midnight-forward rule) resolves the boundary at the transition
/// instant itself. The probe advances the wall clock one minute at a
/// time: every post-1970 IANA transition lands on a whole-minute wall
/// clock, and the first valid wall clock at or after `m` is at most
/// m + 26 h (the zone's offset is bounded in [-12 h, +14 h], so at
/// u = m + 12 h UTC the zone's local clock already reads at or after
/// m), inside the 48 h bound. A wall clock no probe resolves cannot
/// come from the IANA database: the typed error names the zone and the
/// wall clock instead of an expect.
fn local_midnight_or_first_valid(
    tz: Tz,
    year: i32,
    month: u32,
    day: u32,
) -> Result<DateTime<Tz>, HaresError> {
    let midnight = chrono::NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .ok_or_else(|| {
            HaresError::Tariff(format!(
                "billing period boundary {year}-{month:02}-{day:02}T00:00:00 is not a \
                 calendar instant in '{}'",
                tz.name()
            ))
        })?;
    match tz.from_local_datetime(&midnight) {
        chrono::LocalResult::None => {
            for minutes in 1..=(48 * 60) {
                let candidate = midnight + Duration::minutes(i64::from(minutes));
                match tz.from_local_datetime(&candidate) {
                    chrono::LocalResult::Single(dt) => return Ok(dt),
                    chrono::LocalResult::Ambiguous(earlier, _) => return Ok(earlier),
                    chrono::LocalResult::None => {}
                }
            }
            Err(HaresError::Tariff(format!(
                "billing period boundary {midnight}: local midnight does not exist in \
                 '{}' and no valid instant follows it within 48 h",
                tz.name()
            )))
        }
        chrono::LocalResult::Ambiguous(earlier, _) => Ok(earlier),
        chrono::LocalResult::Single(dt) => Ok(dt),
    }
}

/// The period end for the period starting at `start` whose cycle's
/// anniversary anchor is `anchor_day`: the anchor day of the month after
/// `start`'s, clamped to that month's length, at midnight in the start's
/// zone. The anchor is the first period's start day, carried unchanged
/// across the closes, so a clamped boundary never drifts the chain: a
/// December 31 start closes January 31, February 29, March 31, April 30.
/// A custom cycle adds its days. A midnight the zone skips resolves to
/// the first valid instant after the gap.
///
/// # Errors
///
/// A boundary the zone cannot resolve (no valid instant follows the
/// skipped wall clock within the probe's 48 h bound, which no IANA zone
/// produces).
fn period_end_from_anchor(
    start: DateTime<Tz>,
    anchor_day: u32,
    cycle: BillingCycle,
) -> Result<DateTime<Tz>, HaresError> {
    match cycle {
        BillingCycle::Monthly => {
            let (year, month) = if start.month() == 12 {
                (start.year() + 1, 1u32)
            } else {
                (start.year(), start.month() + 1)
            };
            let max_day = days_in_month(year, month);
            let day = anchor_day.min(max_day);
            local_midnight_or_first_valid(start.timezone(), year, month, day)
        }
        BillingCycle::Custom(days) => Ok(start + Duration::days(days as i64)),
    }
}

/// The start of the billing period containing `t`, walking the cycle's
/// boundaries from `anchor`.
///
/// The walk follows the same anchored [`compute_period_end`] chain the
/// stepping evaluator closes on: for an attach strictly inside a period,
/// the period a mid-run tariff joins is the one a from-start run holds
/// open at `t`. At an exact boundary the walk opens the new period, and a
/// from-start run books the boundary step to that new period too: its
/// close fires on the fold whose end reaches the boundary, before the
/// boundary step's own fold. Both routes agree; every kWh is billed
/// exactly once.
///
/// # Errors
///
/// A boundary the zone cannot resolve (a skipped local midnight with no
/// valid instant within the probe bound).
pub(crate) fn containing_period_start(
    anchor: DateTime<Tz>,
    t: DateTime<Tz>,
    cycle: BillingCycle,
) -> Result<DateTime<Tz>, HaresError> {
    let anchor_day = anchor.day();
    let mut start = anchor;
    loop {
        let end = period_end_from_anchor(start, anchor_day, cycle)?;
        // A degenerate cycle whose period end does not advance would loop
        // forever; treat such a period as its own container.
        if end <= start || end > t {
            return Ok(start);
        }
        start = end;
    }
}

/// The closed period's (month, day-share) segments: a period that spans a
/// season boundary (a custom cycle's 90 days crossing the June edge)
/// prices each month's share of its days at that month's own season and
/// tier block, matching the per-step energy prices' months. The shares
/// are each segment's truncated day count over the period's total (the
/// same day arithmetic the fixed charge runs), so a period inside one
/// month is a single segment at share 1.0 and the monthly cycle's
/// charges are the single-month filter's, unchanged.
///
/// # Errors
///
/// A month boundary the zone cannot resolve.
pub(crate) fn period_month_segments(
    period_start: DateTime<Tz>,
    period_end: DateTime<Tz>,
) -> Result<Vec<(u8, f64)>, HaresError> {
    let mut days_per_month: Vec<(u8, u64)> = Vec::new();
    let mut total_days = 0u64;
    let mut cursor = period_start;
    while cursor < period_end {
        let (next_year, next_month) = if cursor.month() == 12 {
            (cursor.year() + 1, 1u32)
        } else {
            (cursor.year(), cursor.month() + 1)
        };
        let month_start =
            local_midnight_or_first_valid(cursor.timezone(), next_year, next_month, 1)?;
        let segment_end = month_start.min(period_end);
        let days = (segment_end - cursor).num_days().max(0) as u64;
        let month = cursor.month() as u8;
        match days_per_month.iter_mut().find(|(m, _)| *m == month) {
            Some((_, count)) => *count += days,
            None => days_per_month.push((month, days)),
        }
        total_days += days;
        cursor = segment_end;
    }
    let total = total_days as f64;
    Ok(days_per_month
        .into_iter()
        .map(|(month, days)| (month, days as f64 / total))
        .collect())
}

/// The number of samples in a demand window at this simulation interval.
pub(crate) fn demand_window_capacity(demand_window_minutes: u32, interval_seconds: u32) -> usize {
    let capacity = if interval_seconds > 0 {
        (demand_window_minutes as usize * 60) / interval_seconds as usize
    } else {
        1
    };
    capacity.max(1)
}

/// The number of closed periods a ratchet lookback spans under `billing_cycle`.
pub(crate) fn prior_period_capacity(
    billing_cycle: BillingCycle,
    max_lookback_months: u32,
) -> usize {
    if max_lookback_months == 0 {
        0
    } else {
        match billing_cycle {
            BillingCycle::Custom(days) if days > 0 => {
                (max_lookback_months as usize * 31).div_ceil(days as usize)
            }
            _ => max_lookback_months as usize,
        }
    }
}

impl BillingState {
    pub fn new(
        period_start: DateTime<Tz>,
        billing_cycle: BillingCycle,
        demand_window_minutes: u32,
        interval_seconds: u32,
        max_lookback_months: u32,
        num_tou_periods: usize,
    ) -> Result<Self, HaresError> {
        let capacity = demand_window_capacity(demand_window_minutes, interval_seconds);
        let anchor_day = period_start.day();
        let period_end = compute_period_end(period_start, billing_cycle)?;
        let max_prior_periods = prior_period_capacity(billing_cycle, max_lookback_months);
        Ok(Self {
            period_start,
            period_end,
            anchor_day,
            active_since: period_start,
            cumulative_import_j: 0.0,
            cumulative_export_j: 0.0,
            cumulative_energy_cost_usd: 0.0,
            cumulative_export_credit_usd: 0.0,
            peak_demand_w: 0.0,
            period_peak_demand_w: vec![0.0; num_tou_periods],
            prior_peaks_w: VecDeque::with_capacity(max_prior_periods),
            prior_period_peaks_w: (0..num_tou_periods)
                .map(|_| VecDeque::with_capacity(max_prior_periods))
                .collect(),
            demand_window: DemandWindow::new(capacity),
            billing_cycle,
            max_prior_periods,
            running_cpp_event_hours: 0,
            last_cpp_hour: None,
            cumulative_ev_j: 0.0,
            steps_in_period: 0,
        })
    }
    /// One per-step set of billing inputs for [`BillingState::update`],
    /// grouped so the hot-path signature stays readable. `Copy`, so passing
    /// by value adds no allocation in the ~525k-call/year simulation loop.
    pub fn update(&mut self, step: BillingStep) {
        let BillingStep {
            net_power_w,
            dt_seconds,
            import_price,
            export_price,
            period_idx,
            demand_period_idx,
            ev_import_j,
        } = step;
        use uom::si::energy::joule;
        use uom::si::energy::kilowatt_hour;
        use uom::si::f64::Energy;
        // The state accumulates joules; the price converts once here (the
        // tariff's rates are per kWh, external data).
        let import_j = net_power_w.max(0.0) * dt_seconds;
        let export_j = (-net_power_w).max(0.0) * dt_seconds;
        self.cumulative_import_j += import_j;
        self.cumulative_export_j += export_j;
        let import_kwh = Energy::new::<joule>(import_j).get::<kilowatt_hour>();
        let export_kwh = Energy::new::<joule>(export_j).get::<kilowatt_hour>();
        self.cumulative_energy_cost_usd += import_kwh * import_price;
        self.cumulative_export_credit_usd += export_kwh * export_price;
        self.cumulative_ev_j += ev_import_j;
        self.steps_in_period += 1;
        self.demand_window.push(net_power_w.max(0.0));
        if let Some(avg) = self.demand_window.average_full() {
            self.peak_demand_w = self.peak_demand_w.max(avg);
            if let Some(slot) = self.period_peak_demand_w.get_mut(period_idx as usize) {
                *slot = slot.max(avg);
            }
            if demand_period_idx != period_idx
                && let Some(slot) = self
                    .period_peak_demand_w
                    .get_mut(demand_period_idx as usize)
            {
                *slot = slot.max(avg);
            }
        } else {
            tracing::debug!(
                target: "billing",
                push_count = self.demand_window.push_count,
                "skipping peak demand update: demand window not yet full"
            );
        }
        #[cfg(debug_assertions)]
        {
            debug_assert!(
                self.demand_window.count <= self.demand_window.samples.len(),
                "demand window count {} exceeds capacity {}",
                self.demand_window.count,
                self.demand_window.samples.len()
            );
            debug_assert!(
                self.period_peak_demand_w.len() == self.prior_period_peaks_w.len(),
                "period_peak_demand_w len {} != prior_period_peaks_w len {}",
                self.period_peak_demand_w.len(),
                self.prior_period_peaks_w.len()
            );
        }
    }

    pub fn period_start(&self) -> DateTime<Tz> {
        self.period_start
    }

    pub fn period_end(&self) -> DateTime<Tz> {
        self.period_end
    }

    pub fn cumulative_import_j(&self) -> f64 {
        self.cumulative_import_j
    }

    pub fn cumulative_export_j(&self) -> f64 {
        self.cumulative_export_j
    }

    pub fn peak_demand_w(&self) -> f64 {
        self.peak_demand_w
    }

    pub fn cumulative_energy_cost_usd(&self) -> f64 {
        self.cumulative_energy_cost_usd
    }

    pub fn cumulative_export_credit_usd(&self) -> f64 {
        self.cumulative_export_credit_usd
    }

    pub fn cumulative_ev_j(&self) -> f64 {
        self.cumulative_ev_j
    }

    pub fn running_cpp_event_hours(&self) -> u32 {
        self.running_cpp_event_hours
    }

    /// Attempt to trigger a CPP event for the given hour-of-year.
    /// Returns `true` if the event is within the annual limit and should
    /// use the CPP event rate. The event is only counted once per hour
    /// (first sub-hour timestep) to avoid double-counting.
    ///
    /// `is_event_hour` should be `true` when `event_schedule[hour_of_year] != 0`.
    /// `event_count_limit` is the annual limit from the tariff's `CppConfig`.
    pub fn try_cpp_event(
        &mut self,
        hour_of_year: usize,
        is_event_hour: bool,
        event_count_limit: u32,
    ) -> bool {
        if !is_event_hour {
            return false;
        }
        // Only count the event hour once (first timestep within the hour).
        if self.last_cpp_hour == Some(hour_of_year) {
            // Already counted this hour; still active if we haven't exceeded limit.
            return self.running_cpp_event_hours <= event_count_limit;
        }
        self.last_cpp_hour = Some(hour_of_year);
        if self.running_cpp_event_hours < event_count_limit {
            self.running_cpp_event_hours += 1;
            true
        } else {
            false
        }
    }

    /// Coincident peak with a caller-supplied ratchet (used per demand rate).
    pub fn effective_peak_with_ratchet(&self, ratchet: &Option<RatchetConfig>) -> f64 {
        apply_ratchet(self.peak_demand_w, &self.prior_peaks_w, ratchet)
    }

    pub fn peak_for_period(&self, period_idx: u16) -> f64 {
        self.period_peak_demand_w
            .get(period_idx as usize)
            .copied()
            .unwrap_or(0.0)
    }

    pub fn effective_peak_for_period(
        &self,
        period_idx: u16,
        ratchet: &Option<RatchetConfig>,
    ) -> f64 {
        let current = self.peak_for_period(period_idx);
        let priors = self
            .prior_period_peaks_w
            .get(period_idx as usize)
            .map(|d| d as &VecDeque<f64>);
        match priors {
            Some(p) => apply_ratchet(current, p, ratchet),
            None => current,
        }
    }

    pub fn reset(&mut self, new_period_start: DateTime<Tz>) -> Result<(), HaresError> {
        self.prior_peaks_w.push_back(self.peak_demand_w);
        if self.prior_peaks_w.len() > self.max_prior_periods {
            self.prior_peaks_w.pop_front();
        }
        for (i, peak) in self.period_peak_demand_w.iter().enumerate() {
            if let Some(deque) = self.prior_period_peaks_w.get_mut(i) {
                deque.push_back(*peak);
                if deque.len() > self.max_prior_periods {
                    deque.pop_front();
                }
            }
        }
        self.period_start = new_period_start;
        self.period_end =
            period_end_from_anchor(new_period_start, self.anchor_day, self.billing_cycle)?;
        self.active_since = new_period_start;
        self.cumulative_import_j = 0.0;
        self.cumulative_export_j = 0.0;
        self.cumulative_energy_cost_usd = 0.0;
        self.cumulative_export_credit_usd = 0.0;
        self.peak_demand_w = 0.0;
        self.period_peak_demand_w.fill(0.0);
        self.demand_window.reset();
        self.cumulative_ev_j = 0.0;
        self.steps_in_period = 0;
        Ok(())
    }

    /// The state's full mutable contents as a serializable snapshot; the
    /// counterpart of [`BillingState::from_snapshot`].
    pub(crate) fn snapshot(&self) -> BillingStateSnapshot {
        BillingStateSnapshot {
            period_start: LocalInstant::new(&self.period_start),
            period_end: LocalInstant::new(&self.period_end),
            anchor_day: self.anchor_day,
            active_since: LocalInstant::new(&self.active_since),
            cumulative_import_j: self.cumulative_import_j,
            cumulative_export_j: self.cumulative_export_j,
            cumulative_energy_cost_usd: self.cumulative_energy_cost_usd,
            cumulative_export_credit_usd: self.cumulative_export_credit_usd,
            peak_demand_w: self.peak_demand_w,
            period_peak_demand_w: self.period_peak_demand_w.clone(),
            prior_peaks_w: self.prior_peaks_w.iter().copied().collect(),
            prior_period_peaks_w: self
                .prior_period_peaks_w
                .iter()
                .map(|peaks| peaks.iter().copied().collect())
                .collect(),
            demand_window: self.demand_window.snapshot(),
            billing_cycle: self.billing_cycle,
            max_prior_periods: self.max_prior_periods,
            running_cpp_event_hours: self.running_cpp_event_hours,
            last_cpp_hour: self.last_cpp_hour,
            cumulative_ev_j: self.cumulative_ev_j,
            steps_in_period: self.steps_in_period,
        }
    }

    /// Rebuilds a billing state from its snapshot. `tz` is the evaluator's
    /// time zone; the snapshot's bounds resolve in it as local instants.
    /// `num_tou_periods` is the live period name table's length: the
    /// per-period peak vectors must match it, or the snapshot was written
    /// against a different tariff and is rejected. The expected demand-window
    /// capacity is derived from the same tariff and interval as the live
    /// evaluator, so a snapshot cannot replace that configuration's ring.
    pub(crate) fn from_snapshot(
        snapshot: BillingStateSnapshot,
        tz: Tz,
        num_tou_periods: usize,
        expected_demand_window_capacity: usize,
    ) -> Result<Self, HaresError> {
        let period_start = snapshot.period_start.resolve(tz)?;
        let period_end = snapshot.period_end.resolve(tz)?;
        let active_since = snapshot.active_since.resolve(tz)?;
        if snapshot.period_peak_demand_w.len() != num_tou_periods
            || snapshot.prior_period_peaks_w.len() != num_tou_periods
        {
            return Err(HaresError::Tariff(format!(
                "tariff snapshot peak vectors ({} per-period peaks, {} ratchet histories) \
                 do not match the tariff's {} TOU periods",
                snapshot.period_peak_demand_w.len(),
                snapshot.prior_period_peaks_w.len(),
                num_tou_periods
            )));
        }
        let check_finite = |field: &str, value: f64| -> Result<(), HaresError> {
            if value.is_finite() {
                Ok(())
            } else {
                Err(HaresError::Tariff(format!(
                    "tariff snapshot {field} is non-finite ({value})"
                )))
            }
        };
        for (field, value) in [
            ("cumulative_import_j", snapshot.cumulative_import_j),
            ("cumulative_export_j", snapshot.cumulative_export_j),
            (
                "cumulative_energy_cost_usd",
                snapshot.cumulative_energy_cost_usd,
            ),
            (
                "cumulative_export_credit_usd",
                snapshot.cumulative_export_credit_usd,
            ),
            ("peak_demand_w", snapshot.peak_demand_w),
            ("cumulative_ev_j", snapshot.cumulative_ev_j),
            (
                "demand_window.running_sum",
                snapshot.demand_window.running_sum,
            ),
        ] {
            check_finite(field, value)?;
        }
        let check_indexed_finite =
            |field: &str, index: usize, value: f64| -> Result<(), HaresError> {
                if value.is_finite() {
                    Ok(())
                } else {
                    Err(HaresError::Tariff(format!(
                        "tariff snapshot {field}[{index}] is non-finite ({value})"
                    )))
                }
            };
        for (field, values) in [
            ("period_peak_demand_w", &snapshot.period_peak_demand_w),
            ("prior_peaks_w", &snapshot.prior_peaks_w),
            ("demand_window.samples", &snapshot.demand_window.samples),
        ] {
            for (index, &value) in values.iter().enumerate() {
                check_indexed_finite(field, index, value)?;
            }
        }
        for (period, values) in snapshot.prior_period_peaks_w.iter().enumerate() {
            for (index, &value) in values.iter().enumerate() {
                if !value.is_finite() {
                    return Err(HaresError::Tariff(format!(
                        "tariff snapshot prior_period_peaks_w[{period}][{index}] is \
                         non-finite ({value})"
                    )));
                }
            }
        }
        let window = &snapshot.demand_window;
        if window.samples.len() != expected_demand_window_capacity {
            return Err(HaresError::Tariff(format!(
                "tariff snapshot demand_window.samples has capacity {}, expected \
                 {expected_demand_window_capacity}",
                window.samples.len()
            )));
        }
        if window.head >= window.samples.len().max(1) {
            return Err(HaresError::Tariff(format!(
                "tariff snapshot demand_window.head {} is out of bounds for {} samples",
                window.head,
                window.samples.len()
            )));
        }
        if window.count > window.samples.len() {
            return Err(HaresError::Tariff(format!(
                "tariff snapshot demand_window.count {} exceeds {} samples",
                window.count,
                window.samples.len()
            )));
        }
        if snapshot.prior_peaks_w.len() > snapshot.max_prior_periods
            || snapshot
                .prior_period_peaks_w
                .iter()
                .any(|peaks| peaks.len() > snapshot.max_prior_periods)
        {
            return Err(HaresError::Tariff(format!(
                "tariff snapshot prior_peaks_w/prior_period_peaks_w history exceeds the \
                 {}-period bound",
                snapshot.max_prior_periods
            )));
        }
        Ok(Self {
            period_start,
            period_end,
            anchor_day: snapshot.anchor_day,
            active_since,
            cumulative_import_j: snapshot.cumulative_import_j,
            cumulative_export_j: snapshot.cumulative_export_j,
            cumulative_energy_cost_usd: snapshot.cumulative_energy_cost_usd,
            cumulative_export_credit_usd: snapshot.cumulative_export_credit_usd,
            peak_demand_w: snapshot.peak_demand_w,
            period_peak_demand_w: snapshot.period_peak_demand_w,
            prior_peaks_w: snapshot.prior_peaks_w.into_iter().collect(),
            prior_period_peaks_w: snapshot
                .prior_period_peaks_w
                .into_iter()
                .map(|peaks| peaks.into_iter().collect())
                .collect(),
            demand_window: DemandWindow::from_snapshot(snapshot.demand_window),
            billing_cycle: snapshot.billing_cycle,
            max_prior_periods: snapshot.max_prior_periods,
            running_cpp_event_hours: snapshot.running_cpp_event_hours,
            last_cpp_hour: snapshot.last_cpp_hour,
            cumulative_ev_j: snapshot.cumulative_ev_j,
            steps_in_period: snapshot.steps_in_period,
        })
    }
}

/// Compute the total energy cost for a billing period using tiered block rates.
///
/// Walks the `TieredBlock` entries, selecting the first block whose season matches
/// `month`. Usage in each tier band is charged at that band's rate, producing a
/// correctly blended cost.
///
/// `seasonal_split` optionally defines the summer/winter boundary. When `None`,
/// the hardcoded June–September default applies.
///
/// If no tiered block matches the month, returns `fallback_flat_cost` (the
/// step-accumulated energy cost from the billing state).
pub fn compute_tiered_energy_cost(
    import_kwh: f64,
    blocks: &[TieredBlock],
    month: u8,
    seasonal_split: Option<&hares_types::SeasonalSplit>,
    fallback_flat_cost: f64,
) -> f64 {
    let block = blocks
        .iter()
        .find(|b| season_contains_month(b.season, seasonal_split, month));
    let block = match block {
        Some(b) => b,
        None => return fallback_flat_cost,
    };

    let mut cost = 0.0;
    let mut remaining = import_kwh;
    let mut prev_threshold = 0.0;

    for (i, threshold) in block.thresholds_kwh.iter().enumerate() {
        let band_width = threshold - prev_threshold;
        let usage_in_band = remaining.min(band_width);
        cost += usage_in_band * block.rates_per_kwh[i];
        remaining -= usage_in_band;
        prev_threshold = *threshold;
        if remaining <= 0.0 {
            return cost;
        }
    }

    // All remaining usage is in the final (unbounded) tier.
    cost += remaining * block.rates_per_kwh[block.thresholds_kwh.len()];
    cost
}

/// The charge and metering inputs to [`BillingPeriodSummary::new`]; the
/// net bill is derived from these.
#[derive(Clone, Copy, Debug)]
pub struct BillingPeriodCharges {
    pub energy_charge_usd: f64,
    pub demand_charge_usd: f64,
    pub fixed_charge_usd: f64,
    pub export_credit_usd: f64,
    /// Minimum monthly charge, when the tariff defines one.
    pub minimum_charge: Option<f64>,
    /// Whether `minimum_charge` floors the metered charges before export
    /// credit (`true`) or the net bill after credit (`false`).
    pub minimum_charge_excludes_export: bool,
    pub peak_demand_kw: f64,
    pub total_import_kwh: f64,
    pub total_export_kwh: f64,
}

#[derive(Clone, Debug)]
pub struct BillingPeriodSummary {
    pub period_start: DateTime<Tz>,
    pub period_end: DateTime<Tz>,
    pub energy_charge_usd: f64,
    pub demand_charge_usd: f64,
    pub fixed_charge_usd: f64,
    pub export_credit_usd: f64,
    pub net_bill_usd: f64,
    pub peak_demand_kw: f64,
    pub total_import_kwh: f64,
    pub total_export_kwh: f64,
}

impl BillingPeriodSummary {
    pub fn new(
        period_start: DateTime<Tz>,
        period_end: DateTime<Tz>,
        charges: BillingPeriodCharges,
    ) -> Self {
        let BillingPeriodCharges {
            energy_charge_usd,
            demand_charge_usd,
            fixed_charge_usd,
            export_credit_usd,
            minimum_charge,
            minimum_charge_excludes_export,
            peak_demand_kw,
            total_import_kwh,
            total_export_kwh,
        } = charges;
        let metered = energy_charge_usd + demand_charge_usd + fixed_charge_usd;
        let net_bill_usd = match minimum_charge {
            Some(min) if minimum_charge_excludes_export => {
                // Floor metered charges, then subtract export credit.
                metered.max(min) - export_credit_usd
            }
            Some(min) => {
                // Floor the net bill (after export credit).
                (metered - export_credit_usd).max(min)
            }
            None => metered - export_credit_usd,
        };
        Self {
            period_start,
            period_end,
            energy_charge_usd,
            demand_charge_usd,
            fixed_charge_usd,
            export_credit_usd,
            net_bill_usd,
            peak_demand_kw,
            total_import_kwh,
            total_export_kwh,
        }
    }

    /// The closed period's summary as a checkpoint section; the
    /// counterpart of [`BillingPeriodSummary::from_snapshot`].
    #[must_use]
    pub fn snapshot(&self) -> BillingPeriodSummarySnapshot {
        BillingPeriodSummarySnapshot {
            zone: self.period_start.timezone().name().to_string(),
            period_start: LocalInstant::new(&self.period_start),
            period_end: LocalInstant::new(&self.period_end),
            energy_charge_usd: self.energy_charge_usd,
            demand_charge_usd: self.demand_charge_usd,
            fixed_charge_usd: self.fixed_charge_usd,
            export_credit_usd: self.export_credit_usd,
            net_bill_usd: self.net_bill_usd,
            peak_demand_kw: self.peak_demand_kw,
            total_import_kwh: self.total_import_kwh,
            total_export_kwh: self.total_export_kwh,
        }
    }

    /// Rebuilds a closed period's summary from its checkpoint section.
    ///
    /// The snapshot's zone must be `tz`, the zone of the evaluator the
    /// summary restores beside: a summary written in another zone is
    /// [`SnapshotError::ZoneMismatch`], a zone name that parses to no IANA
    /// zone [`SnapshotError::UnknownZone`], and a bound whose wall clock
    /// the zone skips [`SnapshotError::UnresolvedLocalInstant`].
    ///
    /// # Errors
    ///
    /// The three snapshot errors above.
    pub fn from_snapshot(
        snapshot: BillingPeriodSummarySnapshot,
        tz: Tz,
    ) -> Result<Self, SnapshotError> {
        let zone: Tz = snapshot
            .zone
            .parse()
            .map_err(|_| SnapshotError::UnknownZone(snapshot.zone.clone()))?;
        if zone.name() != tz.name() {
            return Err(SnapshotError::ZoneMismatch {
                snapshot_zone: zone.name().to_string(),
                live_zone: tz.name().to_string(),
            });
        }
        Ok(Self {
            period_start: snapshot.period_start.resolve(tz)?,
            period_end: snapshot.period_end.resolve(tz)?,
            energy_charge_usd: snapshot.energy_charge_usd,
            demand_charge_usd: snapshot.demand_charge_usd,
            fixed_charge_usd: snapshot.fixed_charge_usd,
            export_credit_usd: snapshot.export_credit_usd,
            net_bill_usd: snapshot.net_bill_usd,
            peak_demand_kw: snapshot.peak_demand_kw,
            total_import_kwh: snapshot.total_import_kwh,
            total_export_kwh: snapshot.total_export_kwh,
        })
    }
}

fn apply_ratchet(
    current_peak: f64,
    prior_peaks: &VecDeque<f64>,
    ratchet: &Option<RatchetConfig>,
) -> f64 {
    match ratchet {
        Some(rc) if !prior_peaks.is_empty() => {
            let lookback = prior_peaks.iter().rev().take(rc.lookback_months as usize);
            let max_prior = lookback.copied().fold(0.0_f64, f64::max);
            current_peak.max(rc.minimum_fraction * max_prior)
        }
        _ => current_peak,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use chrono_tz::America::New_York;
    use hares_types::SeasonFilter;

    fn make_dt(year: i32, month: u32, day: u32) -> DateTime<Tz> {
        New_York
            .with_ymd_and_hms(year, month, day, 0, 0, 0)
            .unwrap()
    }

    /// A `BillingStep` on TOU period 0 with no EV import; the common test case.
    fn step(
        net_power_w: f64,
        dt_seconds: f64,
        import_price: f64,
        export_price: f64,
    ) -> BillingStep {
        BillingStep {
            net_power_w,
            dt_seconds,
            import_price,
            export_price,
            period_idx: 0,
            demand_period_idx: 0,
            ev_import_j: 0.0,
        }
    }

    #[test]
    fn demand_window_rolling_average() {
        let mut w = DemandWindow::new(3);
        w.push(6.0);
        w.push(3.0);
        w.push(9.0);
        assert!(
            (w.average_full().unwrap() - 6.0).abs() < 1e-10,
            "first full window average should be 6.0"
        );
        w.push(12.0);
        // Ring buffer evicted oldest (6.0): samples = [12.0, 3.0, 9.0], avg = 8.0
        assert!(
            (w.average_full().unwrap() - 8.0).abs() < 1e-10,
            "rolling average after eviction should be 8.0"
        );
    }

    #[test]
    fn demand_window_peak_tracking() {
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 300, 0, 0)
                .expect("the billing state constructs");
        // 15-min window with 5-min interval = 3 samples
        // Push sequence: 2000, 4000, 6000 -> avg 4000, then 8000, 10000,
        // 12000 -> avg 10000 (the window's samples are W).
        for &w in &[2000.0, 4000.0, 6000.0, 8000.0, 10_000.0, 12_000.0] {
            state.update(step(w, 300.0, 0.0, 0.0));
        }
        assert!((state.peak_demand_w - 10_000.0).abs() < 1e-10);
    }

    #[test]
    fn billing_state_energy_accumulation() {
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 3600, 0, 0)
                .expect("the billing state constructs");
        // Constant 1 kW for 1 hour (one step of 3600s): 3.6e6 J, 0.10 $/kWh.
        state.update(step(1000.0, 3600.0, 0.10, 0.0));
        assert!((state.cumulative_import_j - 3.6e6).abs() < 1e-6);
        assert!((state.cumulative_export_j).abs() < 1e-10);
        assert!((state.cumulative_energy_cost_usd - 0.10).abs() < 1e-10);
    }

    // The BillingStep fields are SI, as their names say (W and J): a
    // 1000 W step over 3600 s accumulates 3.6e6 J (hand-computed:
    // 1000 W x 3600 s = 3.6e6 J = 1 kWh at $0.10/kWh = $0.10), the EV
    // import accumulates in joules, and the full window's peak average
    // is watts. A caller following a kW/kWh doc would bill 1000x off;
    // this pin fails with the doc if the units ever move.
    #[test]
    fn billing_step_fields_are_si_watts_and_joules() {
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 3600, 0, 0)
                .expect("the billing state constructs");
        // The window's capacity is 15 min x 60 / 3600 s = 4 samples;
        // four steps fill it.
        for _ in 0..4 {
            state.update(BillingStep {
                net_power_w: 1000.0,
                dt_seconds: 3600.0,
                import_price: 0.10,
                export_price: 0.0,
                period_idx: 0,
                demand_period_idx: 0,
                ev_import_j: 3.6e6,
            });
        }
        assert!(
            (state.cumulative_energy_cost_usd - 4.0 * 0.10).abs() < 1e-10,
            "four 1 kWh steps at $0.10/kWh: got {}",
            state.cumulative_energy_cost_usd
        );
        assert!((state.cumulative_ev_j - 4.0 * 3.6e6).abs() < 1e-6);
        assert!(
            (state.peak_demand_w - 1000.0).abs() < 1e-10,
            "the demand window's average is watts: got {}",
            state.peak_demand_w
        );
    }

    #[test]
    fn billing_state_export_accumulation() {
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 3600, 0, 0)
                .expect("the billing state constructs");
        // Constant -2 kW for 1 hour: 7.2e6 J exported.
        state.update(step(-2000.0, 3600.0, 0.10, 0.05));
        assert!((state.cumulative_import_j).abs() < 1e-10);
        assert!((state.cumulative_export_j - 7.2e6).abs() < 1e-6);
        assert!((state.cumulative_export_credit_usd - 0.10).abs() < 1e-10);
    }

    #[test]
    fn billing_period_closes_at_month_end() {
        let start = make_dt(2025, 1, 1);
        let state = BillingState::new(start, BillingCycle::Monthly, 15, 3600, 0, 0)
            .expect("the billing state constructs");
        let expected_end = make_dt(2025, 2, 1);
        assert_eq!(state.period_end, expected_end);
    }

    #[test]
    fn billing_period_resets_on_close() {
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            3600,
            1, // need at least 1 month lookback to retain prior peak
            0,
        )
        .expect("the billing state constructs");
        state.update(step(5.0, 3600.0, 0.10, 0.0));
        assert!(state.cumulative_import_j > 0.0);
        assert!(state.peak_demand_w > 0.0);

        state.reset(make_dt(2025, 2, 1)).expect("the period resets");
        assert!((state.cumulative_import_j).abs() < 1e-10);
        assert!((state.cumulative_export_j).abs() < 1e-10);
        assert!((state.cumulative_energy_cost_usd).abs() < 1e-10);
        assert!((state.peak_demand_w).abs() < 1e-10);
        assert_eq!(state.period_start, make_dt(2025, 2, 1));
        assert_eq!(state.period_end, make_dt(2025, 3, 1));
        assert_eq!(state.prior_peaks_w.len(), 1);
    }

    #[test]
    fn billing_ratchet_applies() {
        let ratchet = RatchetConfig {
            lookback_months: 11,
            minimum_fraction: 0.85,
        };
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            3600,
            ratchet.lookback_months.into(),
            0,
        )
        .expect("the billing state constructs");
        // Simulate a high prior peak
        state.prior_peaks_w.push_back(10.0);
        // Current peak is only 2 kW
        state.update(step(2.0, 3600.0, 0.0, 0.0));
        let effective = state.effective_peak_with_ratchet(&Some(ratchet));
        // 0.85 * 10.0 = 8.5 > 2.0, so ratchet applies
        assert!((effective - 8.5).abs() < 1e-10);
    }

    #[test]
    fn billing_ratchet_not_applied_when_current_higher() {
        let ratchet = RatchetConfig {
            lookback_months: 11,
            minimum_fraction: 0.85,
        };
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            300,
            ratchet.lookback_months.into(),
            0,
        )
        .expect("the billing state constructs");
        state.prior_peaks_w.push_back(5.0);
        for _ in 0..3 {
            state.update(step(10.0, 300.0, 0.0, 0.0));
        }
        let effective = state.effective_peak_with_ratchet(&Some(ratchet));
        // 0.85 * 5.0 = 4.25 < 10.0, so current peak wins
        assert!((effective - 10.0).abs() < 1e-10);
    }

    #[test]
    fn billing_prior_peaks_bounded() {
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            3600,
            12, // 12-month lookback
            0,
        )
        .expect("the billing state constructs");
        for month in 1..=13u32 {
            state.peak_demand_w = month as f64;
            let next_start = if month <= 11 {
                make_dt(2025, month + 1, 1)
            } else {
                make_dt(2026, month - 11, 1)
            };
            state.reset(next_start).expect("the period resets");
        }
        assert_eq!(state.prior_peaks_w.len(), 12);
        // Oldest (1.0) should have been evicted; front should be 2.0
        assert!((state.prior_peaks_w[0] - 2.0).abs() < 1e-10);
    }

    #[test]
    fn billing_ratchet_lookback_truncation() {
        let ratchet = RatchetConfig {
            lookback_months: 3,
            minimum_fraction: 0.85,
        };
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            3600,
            ratchet.lookback_months.into(),
            0,
        )
        .expect("the billing state constructs");
        // Add 6 months of peaks: [5, 10, 15, 20, 25, 30]
        for peak in [5.0, 10.0, 15.0, 20.0, 25.0, 30.0] {
            state.prior_peaks_w.push_back(peak);
        }
        // Lookback 3 → considers [20.0, 25.0, 30.0], max = 30.0
        // Effective = max(2.0, 0.85 * 30.0) = 25.5
        state.update(step(2.0, 3600.0, 0.0, 0.0));
        let effective = state.effective_peak_with_ratchet(&Some(ratchet));
        assert!((effective - 25.5).abs() < 1e-10);
    }

    #[test]
    fn compute_period_end_jan31_to_feb28() {
        let start = make_dt(2025, 1, 31);
        let end =
            compute_period_end(start, BillingCycle::Monthly).expect("the period end resolves");
        // Feb 2025 has 28 days; day clamped to 28.
        assert_eq!(end.month(), 2);
        assert_eq!(end.day(), 28);
    }

    #[test]
    fn compute_period_end_jan29_leap_year() {
        let start = New_York.with_ymd_and_hms(2024, 1, 29, 0, 0, 0).unwrap();
        let end =
            compute_period_end(start, BillingCycle::Monthly).expect("the period end resolves");
        // Feb 2024 has 29 days (leap year); day 29 fits.
        assert_eq!(end.month(), 2);
        assert_eq!(end.day(), 29);
    }

    #[test]
    fn compute_period_end_dec_to_jan() {
        let start = make_dt(2025, 12, 15);
        let end =
            compute_period_end(start, BillingCycle::Monthly).expect("the period end resolves");
        assert_eq!(end.year(), 2026);
        assert_eq!(end.month(), 1);
        assert_eq!(end.day(), 15);
    }

    #[test]
    fn billing_custom_cycle_period_end() {
        let start = make_dt(2025, 1, 1);
        let state = BillingState::new(start, BillingCycle::Custom(14), 15, 3600, 0, 0)
            .expect("the billing state constructs");
        let expected_end = make_dt(2025, 1, 15);
        assert_eq!(state.period_end, expected_end);
    }

    #[test]
    fn compute_period_end_feb29_to_mar() {
        let start = New_York.with_ymd_and_hms(2024, 2, 29, 0, 0, 0).unwrap();
        let end =
            compute_period_end(start, BillingCycle::Monthly).expect("the period end resolves");
        assert_eq!(end.month(), 3);
        assert_eq!(end.day(), 29);
    }

    // The anniversary anchor does not drift: each period end is the anchor
    // day clamped to the month's length, carried across the closes, so a
    // leap year whose billing starts on the 29th, 30th or 31st keeps its
    // anchor after every clamped boundary.
    #[test]
    fn period_ends_keep_the_anchor_day_across_the_leap_year() {
        for (start_day, expected) in [
            (
                29u32,
                [
                    (2024, 1u32, 29u32),
                    (2024, 2, 29),
                    (2024, 3, 29),
                    (2024, 4, 29),
                ],
            ),
            (
                30,
                [(2024, 1, 30), (2024, 2, 29), (2024, 3, 30), (2024, 4, 30)],
            ),
            (
                31,
                [(2024, 1, 31), (2024, 2, 29), (2024, 3, 31), (2024, 4, 30)],
            ),
        ] {
            let mut state = BillingState::new(
                New_York
                    .with_ymd_and_hms(2023, 12, start_day, 0, 0, 0)
                    .unwrap(),
                BillingCycle::Monthly,
                15,
                3600,
                0,
                0,
            )
            .expect("the billing state constructs");
            for (year, month, day) in expected {
                let expected_end = New_York
                    .with_ymd_and_hms(year, month, day, 0, 0, 0)
                    .unwrap();
                assert_eq!(
                    state.period_end, expected_end,
                    "a December {start_day} start's chain closes on the anchor day clamped \
                     to the month's length: expected {expected_end}, got {}",
                    state.period_end
                );
                state.reset(state.period_end).expect("the period resets");
            }
        }
    }

    // The containing-period walk follows the anchored chain the closes
    // follow: the anchor day is carried through the clamped boundaries, so
    // a mid-run tariff joins the period a from-start run holds open.
    #[test]
    fn containing_period_walk_keeps_the_anchor_day() {
        let anchor = New_York.with_ymd_and_hms(2023, 12, 31, 0, 0, 0).unwrap();
        // Inside the second period, whose start is the clamped boundary.
        assert_eq!(
            containing_period_start(
                anchor,
                New_York.with_ymd_and_hms(2024, 3, 15, 0, 0, 0).unwrap(),
                BillingCycle::Monthly
            )
            .expect("the containing period resolves"),
            New_York.with_ymd_and_hms(2024, 2, 29, 0, 0, 0).unwrap()
        );
        // Inside the third: the anchor returned to the 31st after February.
        assert_eq!(
            containing_period_start(
                anchor,
                New_York.with_ymd_and_hms(2024, 4, 15, 0, 0, 0).unwrap(),
                BillingCycle::Monthly
            )
            .expect("the containing period resolves"),
            New_York.with_ymd_and_hms(2024, 3, 31, 0, 0, 0).unwrap()
        );
    }

    // The anchor travels the checkpoint: a state standing on a clamped
    // boundary restores with its anchor day, and its next close keeps the
    // anchor instead of restarting from the clamped start's day.
    #[test]
    fn billing_state_snapshot_carries_the_anchor_day() {
        let mut state =
            BillingState::new(make_dt(2025, 1, 31), BillingCycle::Monthly, 15, 3600, 0, 0)
                .expect("the billing state constructs");
        assert_eq!(state.period_end, make_dt(2025, 2, 28));
        state.reset(state.period_end).expect("the period resets");

        let snapshot = state.snapshot();
        let mut restored = BillingState::from_snapshot(snapshot, New_York, 0, 1)
            .expect("the billing state restores");
        assert_eq!(restored.period_end, make_dt(2025, 3, 31));
        restored
            .reset(restored.period_end)
            .expect("the period resets");
        assert_eq!(restored.period_end, make_dt(2025, 4, 30));
    }

    // The containing-period walk follows the same boundary chain the closes
    // follow: a mid-run tariff joins exactly the period a from-start run
    // holds open at the attach instant.
    // America/Santiago moves 00:00 to 01:00 local on the first Sunday of
    // September (2025: the 7th): a monthly period starting August 7 ends
    // at a local midnight the zone skips. The boundary resolves to the
    // transition instant, 01:00 local, and the chain continues from it;
    // it never panics.
    #[test]
    fn period_end_resolves_a_skipped_local_midnight_to_the_transition() {
        let start = chrono_tz::America::Santiago
            .with_ymd_and_hms(2025, 8, 7, 0, 0, 0)
            .unwrap();
        let mut state = BillingState::new(start, BillingCycle::Monthly, 15, 3600, 0, 0)
            .expect("the billing state constructs");
        let expected_end = chrono_tz::America::Santiago
            .with_ymd_and_hms(2025, 9, 7, 1, 0, 0)
            .unwrap();
        assert_eq!(state.period_end, expected_end);
        // The next boundary is the anchor day of October at midnight,
        // which exists: the chain carries on from the resolved instant.
        state.reset(state.period_end).expect("the period resets");
        assert_eq!(
            state.period_end,
            chrono_tz::America::Santiago
                .with_ymd_and_hms(2025, 10, 7, 0, 0, 0)
                .unwrap()
        );
    }

    // A mid-run attach whose containing period ends on the skipped
    // midnight walks the same resolved chain: the attach on September 7
    // at 12:00 joins the period that opened at the transition instant.
    #[test]
    fn containing_period_walk_resolves_a_skipped_local_midnight() {
        let anchor = chrono_tz::America::Santiago
            .with_ymd_and_hms(2025, 8, 7, 0, 0, 0)
            .unwrap();
        let attach = chrono_tz::America::Santiago
            .with_ymd_and_hms(2025, 9, 7, 12, 0, 0)
            .unwrap();
        assert_eq!(
            containing_period_start(anchor, attach, BillingCycle::Monthly)
                .expect("the containing period resolves"),
            chrono_tz::America::Santiago
                .with_ymd_and_hms(2025, 9, 7, 1, 0, 0)
                .unwrap()
        );
    }

    #[test]
    fn containing_period_walks_the_boundary_chain() {
        let anchor = make_dt(2025, 1, 25);
        // Inside the first period.
        assert_eq!(
            containing_period_start(anchor, make_dt(2025, 1, 30), BillingCycle::Monthly)
                .expect("the containing period resolves"),
            anchor
        );
        // Inside the second.
        assert_eq!(
            containing_period_start(anchor, make_dt(2025, 2, 26), BillingCycle::Monthly)
                .expect("the containing period resolves"),
            make_dt(2025, 2, 25)
        );
        // Exactly at a boundary opens the new period, not the old one.
        assert_eq!(
            containing_period_start(anchor, make_dt(2025, 2, 25), BillingCycle::Monthly)
                .expect("the containing period resolves"),
            make_dt(2025, 2, 25)
        );
        // The anchor instant sits in the first period.
        assert_eq!(
            containing_period_start(anchor, anchor, BillingCycle::Monthly)
                .expect("the containing period resolves"),
            anchor
        );
        // A custom cycle walks its own boundaries.
        let custom_anchor = make_dt(2025, 1, 1);
        assert_eq!(
            containing_period_start(
                custom_anchor,
                make_dt(2025, 1, 21),
                BillingCycle::Custom(14)
            )
            .expect("the containing period resolves"),
            make_dt(2025, 1, 15)
        );
    }

    // H1: Per-period ratchet with populated prior_period_peaks_w applies correctly.
    #[test]
    fn billing_per_period_ratchet_applied() {
        let ratchet = RatchetConfig {
            lookback_months: 3,
            minimum_fraction: 0.85,
        };
        // 3 TOU periods; we exercise period index 1.
        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Monthly,
            15,
            3600,
            ratchet.lookback_months.into(),
            3,
        )
        .expect("the billing state constructs");

        // Push three billing periods of history for period 1 via reset().
        // Period 1 peaks: 10.0, 15.0, 20.0 → max of last 3 = 20.0.
        for peak in [10.0_f64, 15.0, 20.0] {
            state.period_peak_demand_w[1] = peak;
            let next = state.period_end;
            state.reset(next).expect("the period resets");
        }

        // Current period: push a single 5 kW reading (instant window, 1-sample average = 5.0).
        state.update(BillingStep {
            net_power_w: 5.0,
            dt_seconds: 3600.0,
            import_price: 0.0,
            export_price: 0.0,
            period_idx: 1,
            demand_period_idx: 1,
            ev_import_j: 0.0,
        });
        assert!((state.period_peak_demand_w[1] - 5.0).abs() < 1e-10);

        // effective_peak_for_period(1) = max(5.0, 0.85 * 20.0) = max(5.0, 17.0) = 17.0
        let effective = state.effective_peak_for_period(1, &Some(ratchet));
        assert!(
            (effective - 17.0).abs() < 1e-10,
            "expected 17.0 (ratchet floor), got {effective}"
        );
    }

    // M4: BillingState with Custom(14) and lookback_months=11 caps prior_peaks_w correctly.
    #[test]
    fn billing_custom_cycle_ratchet_max_prior_periods() {
        let ratchet = RatchetConfig {
            lookback_months: 11,
            minimum_fraction: 0.85,
        };
        // Custom(14)-day cycle with 11-month lookback.
        // max_prior_periods = ceil(11 * 31 / 14) = ceil(341 / 14) = ceil(24.36) = 25.
        let expected_cap: usize = (11usize * 31).div_ceil(14);

        let mut state = BillingState::new(
            make_dt(2025, 1, 1),
            BillingCycle::Custom(14),
            15,
            3600,
            ratchet.lookback_months.into(),
            0,
        )
        .expect("the billing state constructs");

        // Simulate 30 billing periods; prior_peaks_w must not exceed the cap.
        for _ in 0..30 {
            state.peak_demand_w = 5.0;
            let next = state.period_end;
            state.reset(next).expect("the period resets");
        }

        assert_eq!(
            state.prior_peaks_w.len(),
            expected_cap,
            "prior_peaks_w should be capped at {expected_cap}, got {}",
            state.prior_peaks_w.len()
        );
    }

    /// A `BillingPeriodCharges` with the given charge components; metering
    /// totals are fixed test values.
    fn charges(
        energy_charge_usd: f64,
        demand_charge_usd: f64,
        fixed_charge_usd: f64,
        export_credit_usd: f64,
        minimum_charge: Option<f64>,
        minimum_charge_excludes_export: bool,
    ) -> BillingPeriodCharges {
        BillingPeriodCharges {
            energy_charge_usd,
            demand_charge_usd,
            fixed_charge_usd,
            export_credit_usd,
            minimum_charge,
            minimum_charge_excludes_export,
            peak_demand_kw: 5.0,
            total_import_kwh: 500.0,
            total_export_kwh: 400.0,
        }
    }

    #[test]
    fn billing_period_summary_net_bill() {
        let summary = BillingPeriodSummary::new(
            make_dt(2025, 1, 1),
            make_dt(2025, 2, 1),
            BillingPeriodCharges {
                peak_demand_kw: 8.0,
                total_export_kwh: 100.0,
                ..charges(50.0, 25.0, 12.50, 5.0, None, true)
            },
        );
        let expected_net =
            summary.energy_charge_usd + summary.demand_charge_usd + summary.fixed_charge_usd
                - summary.export_credit_usd;
        assert!((summary.net_bill_usd - expected_net).abs() < 1e-10);
        assert!((summary.net_bill_usd - 82.5).abs() < 1e-10);
    }

    #[test]
    fn compute_tiered_energy_cost_blended_across_boundary() {
        // Two tiers: 0-500 kWh at $0.10, 500+ kWh at $0.20
        let blocks = vec![TieredBlock {
            season: SeasonFilter::Summer,
            thresholds_kwh: vec![500.0],
            rates_per_kwh: vec![0.10, 0.20],
        }];

        // 750 kWh in July (summer, month 7):
        //   500 * 0.10 = $50.00
        //   250 * 0.20 = $50.00
        //   total = $100.00
        let cost = compute_tiered_energy_cost(750.0, &blocks, 7, None, 999.0);
        assert!((cost - 100.0).abs() < 1e-10, "expected $100.00, got {cost}");
    }

    #[test]
    fn compute_tiered_energy_cost_three_tiers() {
        // Three tiers: 0-300 at $0.08, 300-800 at $0.12, 800+ at $0.25
        let blocks = vec![TieredBlock {
            season: SeasonFilter::All,
            thresholds_kwh: vec![300.0, 800.0],
            rates_per_kwh: vec![0.08, 0.12, 0.25],
        }];

        // 1000 kWh:
        //   300 * 0.08 = $24.00
        //   500 * 0.12 = $60.00
        //   200 * 0.25 = $50.00
        //   total = $134.00
        let cost = compute_tiered_energy_cost(1000.0, &blocks, 1, None, 999.0);
        assert!((cost - 134.0).abs() < 1e-10, "expected $134.00, got {cost}");
    }

    #[test]
    fn compute_tiered_energy_cost_within_first_tier() {
        let blocks = vec![TieredBlock {
            season: SeasonFilter::All,
            thresholds_kwh: vec![500.0],
            rates_per_kwh: vec![0.10, 0.20],
        }];

        // 200 kWh: entirely in first tier = 200 * 0.10 = $20.00
        let cost = compute_tiered_energy_cost(200.0, &blocks, 1, None, 999.0);
        assert!((cost - 20.0).abs() < 1e-10, "expected $20.00, got {cost}");
    }

    #[test]
    fn compute_tiered_energy_cost_no_matching_season_returns_fallback() {
        // Summer-only block, but month is January (winter).
        let blocks = vec![TieredBlock {
            season: SeasonFilter::Summer,
            thresholds_kwh: vec![500.0],
            rates_per_kwh: vec![0.10, 0.20],
        }];

        let cost = compute_tiered_energy_cost(750.0, &blocks, 1, None, 42.0);
        assert!(
            (cost - 42.0).abs() < 1e-10,
            "expected fallback $42.00, got {cost}"
        );
    }

    #[test]
    fn minimum_charge_excludes_export_true() {
        // metered = 20 + 5 + 10 = $35; min = $50; export = $30
        // excludes_export=true: net = max(35, 50) - 30 = 50 - 30 = $20
        let summary = BillingPeriodSummary::new(
            make_dt(2025, 1, 1),
            make_dt(2025, 2, 1),
            // excludes_export=true: net = max(35, 50) - 30 = 50 - 30 = $20
            charges(20.0, 5.0, 10.0, 30.0, Some(50.0), true),
        );
        assert!(
            (summary.net_bill_usd - 20.0).abs() < 1e-10,
            "expected $20.00 (floor metered then subtract export), got {}",
            summary.net_bill_usd
        );
    }

    #[test]
    fn minimum_charge_excludes_export_false() {
        // metered = 20 + 5 + 10 = $35; export = $30; raw_net = 35 - 30 = $5; min = $50
        // excludes_export=false: net = max(5, 50) = $50
        let summary = BillingPeriodSummary::new(
            make_dt(2025, 1, 1),
            make_dt(2025, 2, 1),
            // excludes_export=false: net = max(35 - 30, 50) = $50
            charges(20.0, 5.0, 10.0, 30.0, Some(50.0), false),
        );
        assert!(
            (summary.net_bill_usd - 50.0).abs() < 1e-10,
            "expected $50.00 (floor applied to net bill), got {}",
            summary.net_bill_usd
        );
    }

    #[test]
    fn demand_window_average_full_returns_none_when_partial() {
        let mut w = DemandWindow::new(3);
        assert!(w.average_full().is_none(), "empty window: count=0, cap=3");
        w.push(10.0);
        assert!(w.average_full().is_none(), "count=1 < cap=3");
        w.push(10.0);
        assert!(w.average_full().is_none(), "count=2 < cap=3");
        w.push(10.0);
        let avg = w.average_full().expect("full window should return Some");
        assert!((avg - 10.0).abs() < 1e-10, "expected 10.0, got {avg}");
    }

    #[test]
    fn demand_window_average_full_after_reset_requires_refill() {
        let mut w = DemandWindow::new(3);
        // Fill the window.
        for _ in 0..3 {
            w.push(5.0);
        }
        assert!(w.average_full().is_some(), "window should be full");
        // Reset clears all state.
        w.reset();
        assert!(
            w.average_full().is_none(),
            "after reset, window should be empty"
        );
        // Push one sample — still not full.
        w.push(8.0);
        assert!(w.average_full().is_none(), "count=1 < cap=3 after reset");
        // Fill to capacity.
        w.push(8.0);
        w.push(8.0);
        let avg = w.average_full().expect("window should be full");
        assert!((avg - 8.0).abs() < 1e-10);
    }

    #[test]
    fn billing_state_post_reset_spike_does_not_set_peak_demand() {
        // 15-minute demand window with 5-minute intervals → capacity = 3
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 300, 0, 0)
                .expect("the billing state constructs");
        // Push a spike in the first post-reset step (count=1, window not full).
        state.update(step(100.0, 300.0, 0.0, 0.0));
        assert!(
            state.peak_demand_w.abs() < 1e-10,
            "spike in partial window should not set peak; got {}",
            state.peak_demand_w
        );
        // Push two more normal readings to fill the window.
        state.update(step(1.0, 300.0, 0.0, 0.0));
        state.update(step(1.0, 300.0, 0.0, 0.0));
        // Window now contains [100, 1, 1] → avg = 34.0. The spike is part of the
        // full-window average, so peak reflects the 15-min sliding window average.
        // Window [100, 1, 1] → (100 + 1 + 1) / 3 = 34.0.
        let peak = state.peak_demand_w;
        assert!(
            (peak - 34.0).abs() < 1e-10,
            "after window fills, peak should be 34.0; got {peak}"
        );
    }

    #[test]
    fn billing_state_sustained_peak_across_full_window_is_captured() {
        // 15-minute demand window with 5-minute intervals → capacity = 3
        let mut state =
            BillingState::new(make_dt(2025, 1, 1), BillingCycle::Monthly, 15, 300, 0, 0)
                .expect("the billing state constructs");
        // Push three reads of 10 kW → window fills, avg = 10, peak = 10.
        for _ in 0..3 {
            state.update(step(10.0, 300.0, 0.0, 0.0));
        }
        assert!(
            (state.peak_demand_w - 10.0).abs() < 1e-10,
            "expected peak 10.0, got {}",
            state.peak_demand_w
        );
        // Push three more reads of 20 kW → window fills with [20,20,20], peak = 20.
        for _ in 0..3 {
            state.update(step(20.0, 300.0, 0.0, 0.0));
        }
        assert!(
            (state.peak_demand_w - 20.0).abs() < 1e-10,
            "expected peak 20.0, got {}",
            state.peak_demand_w
        );
    }
}
