//! Generate a ScheduleTimeSeries for an HPXML home when no schedule CSV is
//! available. Uses default schedule fraction profiles to produce time-varying
//! occupancy, power and water columns.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, FixedOffset, Timelike};
use hares_types::HaresError;

use crate::schedule::{
    ColumnAggregation, ScheduleColumn, ScheduleTimeSeries, ScheduleTimestampOrigin,
};
use crate::schedule_resolve::{DefaultProfiles, DefaultScheduleProfile};

/// Mapping from generated schedule column names to the OCHRE profile names used
/// in the Default Schedule Parameters.csv. The schedule-diversity transform
/// walks the same list's profiles, so a column added here joins the diversity
/// layer or its pin fails.
pub(crate) const COLUMN_TO_PROFILE: &[(&str, &str)] = &[
    ("occupants", "Occupancy"),
    ("plug_loads_other", "MELs"),
    ("plug_loads_tv", "MELs"),
    ("lighting_interior", "Indoor Lighting"),
    ("dishwasher", "Dishwasher"),
    ("clothes_washer", "Clothes Washer"),
    ("clothes_dryer", "Clothes Dryer"),
    ("cooking_range", "Cooking Range"),
    ("hot_water_dishwasher", "Dishwasher"),
    ("hot_water_clothes_washer", "Clothes Washer"),
    ("hot_water_fixtures", "Water Heating"),
];

/// Seconds in the generated table's 365-day calendar.
const GENERATED_YEAR_SECS: u64 = 365 * 86_400;

/// Extra table time past the run's end, covering the `+1 h` a fixed-date
/// daylight saving rule shifts the run's final civil step onto.
const DST_TAIL_SECS: u64 = 3_600;

/// Generate a complete schedule from the default profiles.
///
/// Columns are generated in the same order and with the same names as a standard
/// ResStock `in.schedules.csv`. Power, water, and occupancy columns use the
/// weekday/weekend fraction profiles from the defaults CSV (occupancy follows
/// the `Occupancy` profile; its provenance, the 301-2022 Addendum C default
/// fractions, the vendored file's hash and the citations, is the occupancy
/// provenance contract on `schedule_resolve::inject_occupancy_schedule`). A
/// missing profile is an error naming the profile
/// and the file, so a column is never a silent constant. No setpoint column
/// is generated: a schedule column would override the HVAC's own setpoints,
/// which come from the HPXML's hourly weekday and weekend profiles, or
/// OS-HPXML's default when the HPXML has none
/// (`schedule_resolve::inject_setpoint_schedules`).
///
/// The rows are addressed by calendar date, the CSV path's convention: the
/// environment maps a step's calendar time onto a row through the 365-day
/// ordinal (`hares_types::schedule_day_ordinal`), with row 0 at Jan 1. A
/// valid sub-hour interval dividing the hour generates the compact hourly
/// source rows at 3600 s; the environment's upsample factor supplies the
/// zero-order hold so every sub-step reads its hour's value. The table
/// therefore starts at Jan 1 of the start's year (the year's own weekday
/// pattern, Feb 29 skipped) and runs to the run's end: the start's ordinal
/// plus `duration`. A run starting mid-year reads the profile
/// generated for its own calendar dates, never a rotated copy anchored at
/// the run start. One extra hour past the run's end covers the `+1 h` a
/// fixed-date daylight saving rule shifts the run's final civil step onto,
/// so that step never wraps its final hour back to January; the tail is
/// capped at the generated calendar's 365-day end.
pub fn generate_default_schedule(
    start: DateTime<FixedOffset>,
    duration: Duration,
    interval: Duration,
    profiles: &DefaultProfiles,
) -> Result<ScheduleTimeSeries, HaresError> {
    generate_default_schedule_with_tail(
        start,
        duration,
        interval,
        profiles,
        Duration::seconds(DST_TAIL_SECS as i64),
    )
}

/// Generate a default schedule with `tail` seconds beyond the run's end.
///
/// The ordinary entry point supplies the one-hour fixed-date DST tail. A
/// caller with a resolved IANA rule can supply the larger positive offset its
/// final civil-time reads need; the tail remains capped at the 365-day
/// calendar's end.
///
/// # Errors
///
/// Returns an error when the interval or duration is invalid, a profile is
/// missing, or the requested tail is negative.
pub fn generate_default_schedule_with_tail(
    start: DateTime<FixedOffset>,
    duration: Duration,
    interval: Duration,
    profiles: &DefaultProfiles,
    tail: Duration,
) -> Result<ScheduleTimeSeries, HaresError> {
    let requested_step_secs = u64::try_from(interval.num_seconds()).map_err(|_| {
        HaresError::Io(format!(
            "the generated schedule's interval must be a positive number of seconds, \
             got {}s",
            interval.num_seconds()
        ))
    })?;
    if requested_step_secs == 0 {
        return Err(HaresError::Io(
            "the generated schedule's interval must be at least one second".to_string(),
        ));
    }
    // A sub-hour step whose interval divides the hour is a zero-order hold of
    // the hourly profile: generating the table at 3600 s keeps the source rows
    // compact and the environment's upsample factor supplies every sub-step
    // bitwise. The value a sub-step reads is the hour's own value.
    let step_secs = if requested_step_secs < 3600 && 3600u64.is_multiple_of(requested_step_secs) {
        3600
    } else {
        requested_step_secs
    };
    // The run's first step's position on the 365-day calendar the rows are
    // addressed by: the start date's ordinal times the day length plus the
    // start's time of day.
    let start_offset_secs = (u64::from(hares_types::schedule_day_ordinal(&start.date_naive())) - 1)
        * 86_400
        + u64::from(start.num_seconds_from_midnight());
    let duration_secs = u64::try_from(duration.num_seconds()).map_err(|_| {
        HaresError::Io(format!(
            "the generated schedule's duration must be a non-negative number of \
             seconds, got {}s",
            duration.num_seconds()
        ))
    })?;
    // One extra hour past the run's end, so a civil-time read at the run's
    // final step (a fixed-date daylight saving rule's `+1 h`) addresses a row
    // inside the table instead of wrapping to January. A run that already
    // reaches the 365-day calendar's end has no room, so the tail shrinks to
    // zero there and a run longer than a year keeps its own span.
    let run_end_secs = start_offset_secs + duration_secs;
    let requested_tail_secs = u64::try_from(tail.num_seconds()).map_err(|_| {
        HaresError::Io(format!(
            "the generated schedule's tail must be non-negative, got {}s",
            tail.num_seconds()
        ))
    })?;
    let tail_secs = requested_tail_secs.min(GENERATED_YEAR_SECS.saturating_sub(run_end_secs));
    let n_steps = (run_end_secs + tail_secs).div_ceil(step_secs).max(1);

    // One real date per 365-day-calendar day of the table: Jan 1 of the
    // start's year on, any Feb 29 skipped, so a row's date is the calendar
    // date the ordinal addressing reads it at (Feb 29 itself maps to the
    // Mar 1 slot, the shared convention).
    let n_days = usize::try_from(n_steps * step_secs / 86_400 + 1).map_err(|_| {
        HaresError::Io("the generated schedule's span overflows the addressable days".to_string())
    })?;
    let offset = *start.offset();
    let mut dates = Vec::with_capacity(n_days);
    let mut day = chrono::NaiveDate::from_ymd_opt(start.year(), 1, 1)
        .ok_or_else(|| HaresError::Io(format!("the start year {} has no Jan 1", start.year())))?;
    for _ in 0..n_days {
        dates.push(day);
        let next = day.succ_opt().ok_or_else(|| {
            HaresError::Io("the generated schedule's calendar overflowed its dates".to_string())
        })?;
        day = if next.month() == 2 && next.day() == 29 {
            next.succ_opt().ok_or_else(|| {
                HaresError::Io("the generated schedule's calendar overflowed its dates".to_string())
            })?
        } else {
            next
        };
    }

    let timestamps: Vec<DateTime<FixedOffset>> = (0..n_steps)
        .map(|i| {
            let secs = i * step_secs;
            let naive = dates[(secs / 86_400) as usize]
                .and_hms_opt(
                    (secs % 86_400 / 3600) as u32,
                    (secs % 3600 / 60) as u32,
                    (secs % 60) as u32,
                )
                .expect("a valid time of day");
            DateTime::from_naive_utc_and_offset(naive - offset, offset)
        })
        .collect();
    let n_steps = usize::try_from(n_steps).map_err(|_| {
        HaresError::Io("the generated schedule's row count exceeds usize".to_string())
    })?;

    // Columns, names, and aggregations are pushed together, one per column,
    // so their lengths cannot differ.
    let mut generated: Vec<(&str, Vec<f64>, ColumnAggregation)> = Vec::new();

    for (col_name, profile_name) in COLUMN_TO_PROFILE {
        let profile = profiles.get(profile_name)?;
        let values = generate_profile_column(n_steps, &timestamps, profile);
        generated.push((col_name, values, ColumnAggregation::Mean));
    }

    let column_names: Vec<String> = generated
        .iter()
        .map(|(name, _, _)| (*name).to_string())
        .collect();
    let column_aggregations: Vec<ColumnAggregation> =
        generated.iter().map(|(_, _, agg)| *agg).collect();
    let columns: Vec<ScheduleColumn> = generated
        .into_iter()
        .map(|(_, values, _)| ScheduleColumn::from_values(values))
        .collect();

    let column_index: HashMap<String, usize> = column_names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), i))
        .collect();

    Ok(ScheduleTimeSeries {
        timestamps: Arc::new(timestamps),
        column_names,
        columns,
        column_index,
        source_step_secs: u32::try_from(step_secs).unwrap_or(u32::MAX),
        column_aggregations,
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    })
}

fn generate_profile_column(
    n_steps: usize,
    timestamps: &[DateTime<FixedOffset>],
    profile: &DefaultScheduleProfile,
) -> Vec<f64> {
    let mut values = Vec::with_capacity(n_steps);
    for ts in timestamps {
        let hour = ts.hour() as usize;
        let month = ts.month0() as usize;
        let is_weekend = ts.weekday().num_days_from_monday() >= 5;
        let frac = if is_weekend {
            profile.weekend_fractions[hour]
        } else {
            profile.weekday_fractions[hour]
        };
        values.push(frac * profile.month_multipliers[month]);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn shipped_profiles() -> DefaultProfiles {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        crate::load_default_profiles(&dir).expect("the shipped defaults CSV loads")
    }

    fn utc() -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(0).expect("offset")
    }

    fn at(year: i32, month: u32, day: u32, hour: u32) -> DateTime<FixedOffset> {
        utc()
            .with_ymd_and_hms(year, month, day, hour, 0, 0)
            .single()
            .expect("a real calendar time")
    }

    /// The generated table starts at Jan 1 of the start's year and runs to
    /// the run's end: the start's ordinal plus the duration, at the step
    /// resolution. A Jul 1 2023 start's first step reads the row whose
    /// timestamp is Jul 1, not row 0.
    #[test]
    fn generated_schedule_is_anchored_at_jan1_of_the_start_year() {
        let start = at(2023, 7, 1, 0);
        let schedule = generate_default_schedule(
            start,
            Duration::hours(24 * 7),
            Duration::seconds(900),
            &shipped_profiles(),
        )
        .expect("the shipped profiles generate the schedule");

        // Jan 1 00:00 through the run's last step plus the one-hour DST
        // tail: the start's ordinal is 181 days past Jan 1 plus 7 days of
        // duration and 1 h of tail, compact hourly rows.
        assert_eq!(schedule.timestamps.len(), (181 + 7) * 24 + 1);
        assert_eq!(schedule.timestamps[0], at(2023, 1, 1, 0));
        assert_eq!(schedule.timestamps[181 * 24], start);
        assert_eq!(
            schedule.timestamps[schedule.timestamps.len() - 1],
            utc()
                .with_ymd_and_hms(2023, 7, 8, 0, 0, 0)
                .single()
                .expect("time")
        );
        assert_eq!(schedule.source_step_secs, 3600);
        assert_eq!(
            schedule.timestamp_origin,
            ScheduleTimestampOrigin::SyntheticAnnual
        );
    }

    /// The generated calendar is a 365-day one: a leap start year's
    /// Feb 29 is skipped, so the row the environment addresses at March 1
    /// carries March 1's own date, and no row lands on Feb 29.
    #[test]
    fn generated_schedule_skips_feb29_of_the_start_year() {
        let start = at(2024, 1, 1, 0);
        let schedule = generate_default_schedule(
            start,
            Duration::hours(24 * 70),
            Duration::seconds(3600),
            &shipped_profiles(),
        )
        .expect("the shipped profiles generate the schedule");

        for ts in schedule.timestamps.iter() {
            assert!(
                !(ts.month() == 2 && ts.day() == 29),
                "the generated calendar must not contain Feb 29, got {ts}"
            );
        }
        // Day 59 of the 365-day calendar is Mar 1 (Feb 29 skipped); the
        // environment addresses that row at Mar 1 (and Feb 29 shares it).
        // Hourly steps: the day's first row is the day index times 24.
        assert_eq!(schedule.timestamps[59 * 24], at(2024, 3, 1, 0));
        assert_eq!(schedule.timestamps[60 * 24], at(2024, 3, 2, 0));
    }

    /// A run spanning Dec 31 into Jan 1 is covered: the rows continue past
    /// the anchor year's Dec 31 into the next calendar year, and the step
    /// at Jan 1 00:00 addresses the schedule's Jan 1 row (the wrap to row
    /// 0 of the calendar, not the run's own first row).
    #[test]
    fn generated_schedule_covers_the_dec31_to_jan1_wrap() {
        let start = at(2023, 12, 31, 0);
        let schedule = generate_default_schedule(
            start,
            Duration::hours(48),
            Duration::seconds(900),
            &shipped_profiles(),
        )
        .expect("the shipped profiles generate the schedule");

        // doy0(Dec 31) is 364 days past Jan 1, plus 2 days of duration. The
        // run already reaches past the 365-day calendar's end, so the DST
        // tail adds nothing.
        assert_eq!(schedule.timestamps.len(), (364 + 2) * 24);
        assert_eq!(schedule.timestamps[364 * 24], at(2023, 12, 31, 0));
        assert_eq!(schedule.timestamps[365 * 24], at(2024, 1, 1, 0));
        assert_eq!(
            schedule.timestamps[schedule.timestamps.len() - 1],
            utc()
                .with_ymd_and_hms(2024, 1, 1, 23, 0, 0)
                .single()
                .expect("time")
        );
    }

    /// A partial-year run's table carries one extra hour past the run's end,
    /// so a fixed-date daylight saving rule's `+1 h` shift of the run's final
    /// civil step still lands on a row of the table instead of wrapping to
    /// January.
    #[test]
    fn generated_schedule_adds_a_one_hour_tail_to_a_partial_year_run() {
        let start = at(2023, 6, 1, 0);
        let schedule = generate_default_schedule(
            start,
            Duration::hours(24 * 30),
            Duration::seconds(3600),
            &shipped_profiles(),
        )
        .expect("the shipped profiles generate the schedule");

        // June 1 is 151 days past Jan 1; the 30-day run ends July 1 00:00, and
        // the tail's hour is the final row's interval [00:00, 01:00).
        assert_eq!(schedule.timestamps.len(), 181 * 24 + 1);
        assert_eq!(
            schedule.timestamps[schedule.timestamps.len() - 1],
            at(2023, 7, 1, 0)
        );
    }

    /// A full-year run already ends at the generated calendar's 365-day end,
    /// so the DST tail adds nothing and the table stays 365 days long.
    #[test]
    fn generated_schedule_full_year_is_capped_at_365_days() {
        let start = at(2023, 1, 1, 0);
        let schedule = generate_default_schedule(
            start,
            Duration::hours(24 * 365),
            Duration::seconds(3600),
            &shipped_profiles(),
        )
        .expect("the shipped profiles generate the schedule");

        assert_eq!(schedule.timestamps.len(), 365 * 24);
        assert_eq!(
            schedule.timestamps[schedule.timestamps.len() - 1],
            at(2023, 12, 31, 23)
        );
    }

    /// A valid sub-hour step whose interval divides the hour generates the
    /// compact hourly table: the source step is 3600 s and the environment's
    /// upsample factor supplies the zero-order hold, preserving every value
    /// the per-step generation produced.
    #[test]
    fn generated_schedule_is_compact_hourly_for_a_sub_hour_step() {
        let start = at(2023, 6, 1, 0);
        let profiles = shipped_profiles();
        let hourly = generate_default_schedule(
            start,
            Duration::hours(24),
            Duration::seconds(3600),
            &profiles,
        )
        .expect("the hourly schedule generates");
        let quarter_hour = generate_default_schedule(
            start,
            Duration::hours(24),
            Duration::seconds(900),
            &profiles,
        )
        .expect("the sub-hour schedule generates");
        assert_eq!(quarter_hour.source_step_secs, 3600);
        assert_eq!(quarter_hour.timestamps, hourly.timestamps);
        assert_eq!(quarter_hour.columns, hourly.columns);
        for ts in quarter_hour.timestamps.iter() {
            assert_eq!(ts.minute(), 0);
            assert_eq!(ts.second(), 0);
        }
    }
}
