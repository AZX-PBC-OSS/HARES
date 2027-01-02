//! Calendar time-grid and fold-alignment helpers for the fleet's homes.

use chrono::{FixedOffset, TimeZone, Timelike};

use hares_core::DwellingConfig;
use hares_input::Frequency;
use hares_output::reduce::PeriodCalendar;

use crate::fold::{Alignment, FoldRows, HomeFoldAlignment};

use super::batch::FleetEntry;
use super::{FleetError, Result};

/// The distinct site offsets in entry order, over the homes the pre-pass
/// resolved.
fn distinct_offsets(offsets: &[Option<FixedOffset>]) -> Vec<i32> {
    let mut distinct: Vec<i32> = Vec::new();
    for offset in offsets.iter().flatten() {
        let secs = offset.local_minus_utc();
        if !distinct.contains(&secs) {
            distinct.push(secs);
        }
    }
    distinct
}

/// The reference offsets' decision the undeclared fleet makes: the homes'
/// own local calendars and today's instant keys, labelled in the homes'
/// local wall clock (the shared site offset's), B-12's local labels. A
/// fleet whose homes span more than one UTC offset fails here instead:
/// [`FleetError::AlignmentRequired`] naming the distinct offsets, before
/// any home runs.
pub(super) fn decide_fold_rows(
    offsets: &[Option<FixedOffset>],
    alignment: Option<Alignment>,
) -> Result<FoldRows> {
    match alignment {
        Some(Alignment::Instant(offset)) => Ok(FoldRows::Instant(offset)),
        Some(Alignment::LocalClock) => Ok(FoldRows::LocalClock),
        None => match distinct_offsets(offsets).as_slice() {
            // No home resolved an offset: every run fails for its own
            // cause, and the emptied tables still need a label offset.
            [] => Ok(FoldRows::Instant(
                FixedOffset::east_opt(0).expect("a zero offset is representable"),
            )),
            // The single-offset fleet labels in the homes' own local
            // wall clock: the shared site offset.
            [offset_s] => Ok(FoldRows::Instant(
                FixedOffset::east_opt(*offset_s).expect("the pre-pass offsets are representable"),
            )),
            _ => Err(FleetError::AlignmentRequired {
                offsets_s: distinct_offsets(offsets),
            }),
        },
    }
}

/// One home's fold alignment: the calendar its reducer buckets onto, the
/// key its period rows align by and the partial-period rule's inputs.
/// Under a declared `Instant` alignment the calendar is the declared
/// offset's (the home's steps reduce on the reference boundaries); under
/// `LocalClock`, and for the undeclared single-offset fleet, the home's
/// own local calendar. A home whose pre-pass offset is missing fails its
/// run and folds nothing; its calendar is the home default.
pub(super) fn home_fold_alignment(
    config: &DwellingConfig,
    report_frequency: Frequency,
    alignment: Option<Alignment>,
    home_offset: Option<FixedOffset>,
) -> HomeFoldAlignment {
    let step_ms = config.settings.sim_config.time_res.num_milliseconds();
    let home_offset_s = home_offset.map_or(0, |offset| offset.local_minus_utc());
    match alignment {
        Some(Alignment::Instant(origin)) => {
            let calendar = match home_offset {
                Some(home) => PeriodCalendar::instant(origin, home.local_minus_utc()),
                None => PeriodCalendar::home(),
            };
            HomeFoldAlignment {
                frequency: report_frequency,
                step_ms,
                calendar,
                key_offset_s: origin.local_minus_utc(),
                instant_aligned: true,
            }
        }
        Some(Alignment::LocalClock) => HomeFoldAlignment {
            frequency: report_frequency,
            step_ms,
            calendar: PeriodCalendar::home(),
            key_offset_s: 0,
            instant_aligned: false,
        },
        None => HomeFoldAlignment {
            frequency: report_frequency,
            step_ms,
            calendar: PeriodCalendar::home(),
            key_offset_s: home_offset_s,
            instant_aligned: false,
        },
    }
}

/// The pre-pass's time-grid check, run before any home runs, by
/// alignment. Under `LocalClock`, and for a single-offset fleet with no
/// declared alignment, the homes share the naive local start, the
/// duration and the resolution. Under an `Instant` alignment the naive
/// starts are not compared: the start instants, the duration and the
/// resolution are, and every start instant falls on a step boundary of the
/// declared offset's calendar. At non-`RunPeriod` frequencies the
/// fleet-wide common window across all resolved homes must then contain at
/// least one whole reference period; failure names the fleet's first
/// resolved reference home (the same anchor as coordinator merge), even
/// though that home need not be the one that narrowed the window. A
/// duration/resolution or step-grid break names the offending home. At
/// `RunPeriod`, each home must match the reference home's whole run window,
/// naming the offending home on mismatch.
///
/// A home whose pre-pass offset is missing takes no part in the check;
/// its run fails for the same cause.
pub(super) fn check_time_grid(
    entries: &[FleetEntry],
    offsets: &[Option<FixedOffset>],
    alignment: Option<Alignment>,
    frequency: Frequency,
) -> Result<()> {
    let reference = entries
        .iter()
        .zip(offsets)
        .find(|(_, offset)| offset.is_some());
    let Some((reference_entry, reference_offset)) = reference else {
        // No home resolved an offset; every run fails for its own cause.
        return Ok(());
    };
    let reference_bldg_id = reference_entry.config.settings.bldg_id;
    let instant_alignment = match alignment {
        Some(Alignment::Instant(offset)) => Some(offset),
        Some(Alignment::LocalClock) | None => None,
    };
    let mut instant_starts = Vec::new();
    for (entry, offset) in entries.iter().zip(offsets) {
        let Some(offset) = offset else {
            continue;
        };
        let sim = &entry.config.settings.sim_config;
        if sim.duration != reference_entry.config.settings.sim_config.duration
            || sim.time_res != reference_entry.config.settings.sim_config.time_res
        {
            return Err(FleetError::HeterogeneousTimeGrid {
                bldg_id: entry.config.settings.bldg_id,
            });
        }
        match instant_alignment {
            None => {
                if sim.start_time.naive_local()
                    != reference_entry
                        .config
                        .settings
                        .sim_config
                        .start_time
                        .naive_local()
                {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                }
            }
            Some(origin) => {
                // The start instant, in the declared offset's wall clock:
                // the naive start reinterpreted at the home's site offset,
                // re-expressed at the declared offset. It must fall on a
                // step boundary of the declared offset's calendar (a whole
                // number of steps from that offset's midnight), so every
                // step lands in one reference period.
                let home_offset_s = offset.local_minus_utc();
                let Some(home_offset) = FixedOffset::east_opt(home_offset_s) else {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                };
                let Some(start_instant) =
                    sim.start_time.naive_local().checked_sub_offset(home_offset)
                else {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                };
                let wall_start = origin.from_utc_datetime(&start_instant);
                let step_s = sim.time_res.num_seconds();
                if wall_start.date_naive().and_hms_opt(0, 0, 0).is_none() {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                }
                let time = wall_start.time();
                let from_midnight = i64::from(time.hour()) * 3600
                    + i64::from(time.minute()) * 60
                    + i64::from(time.second());
                if step_s <= 0 || from_midnight % step_s != 0 {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                }
                if matches!(frequency, Frequency::RunPeriod) {
                    // One period per run: every home must match the
                    // reference home's whole run window.
                    let reference_sim = &reference_entry.config.settings.sim_config;
                    let reference_offset_s =
                        reference_offset.map_or(0, |offset| offset.local_minus_utc());
                    let Some(reference_offset) = FixedOffset::east_opt(reference_offset_s) else {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: reference_bldg_id,
                        });
                    };
                    let Some(reference_start) = reference_sim
                        .start_time
                        .naive_local()
                        .checked_sub_offset(reference_offset)
                    else {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: reference_bldg_id,
                        });
                    };
                    let Some(entry_end) = start_instant.checked_add_signed(sim.duration) else {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: entry.config.settings.bldg_id,
                        });
                    };
                    let Some(reference_end) =
                        reference_start.checked_add_signed(reference_sim.duration)
                    else {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: reference_bldg_id,
                        });
                    };
                    let shares = share_whole_reference_period(
                        wall_start.timestamp(),
                        origin.from_utc_datetime(&entry_end).timestamp(),
                        origin.from_utc_datetime(&reference_start).timestamp(),
                        origin.from_utc_datetime(&reference_end).timestamp(),
                        &frequency,
                        origin.local_minus_utc(),
                    );
                    if !shares {
                        return Err(FleetError::HeterogeneousTimeGrid {
                            bldg_id: entry.config.settings.bldg_id,
                        });
                    }
                } else {
                    instant_starts.push(wall_start.timestamp());
                }
            }
        }
    }
    if let Some(origin) = instant_alignment
        && !matches!(frequency, Frequency::RunPeriod)
    {
        let duration_s = reference_entry
            .config
            .settings
            .sim_config
            .duration
            .num_seconds();
        let shares = instant_runs_share_whole_reference_period(
            instant_starts,
            duration_s,
            &frequency,
            origin.local_minus_utc(),
        )
        .unwrap_or(false);
        if !shares {
            return Err(FleetError::HeterogeneousTimeGrid {
                bldg_id: reference_bldg_id,
            });
        }
    }
    Ok(())
}

/// The alignment mode a run was checked against, as the manifest records
/// it: the declared `Instant` mode, the declared `LocalClock` mode, or an
/// undeclared fleet's implicit naive-local check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TimeGridAlignmentKind {
    Instant,
    LocalClock,
    Implicit,
}

/// The time-grid facts the fragment manifest records for cross-shard
/// validation. A shard with no resolved home offset has no grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TimeGridSpec {
    pub(super) duration_s: i64,
    pub(super) time_res_s: i64,
    pub(super) alignment_kind: TimeGridAlignmentKind,
    pub(super) naive_start_ms: Option<i64>,
    pub(super) min_start_utc_s: Option<i64>,
    pub(super) max_start_utc_s: Option<i64>,
    pub(super) reference_bldg_id: i64,
}

/// The distinct resolved site offsets, sorted ascending.
pub(super) fn resolved_offsets_sorted(offsets: &[Option<FixedOffset>]) -> Vec<i32> {
    let mut distinct: Vec<i32> = offsets
        .iter()
        .flatten()
        .map(FixedOffset::local_minus_utc)
        .collect();
    distinct.sort_unstable();
    distinct.dedup();
    distinct
}

/// Describes the shard's time grid from the same reference home and offsets
/// [`check_time_grid`] validates. `None` when no home resolved an offset.
pub(super) fn describe_time_grid(
    entries: &[FleetEntry],
    offsets: &[Option<FixedOffset>],
    alignment: Option<Alignment>,
) -> Result<Option<TimeGridSpec>> {
    let Some((reference_entry, _reference_offset)) = entries
        .iter()
        .zip(offsets)
        .find(|(_, offset)| offset.is_some())
    else {
        return Ok(None);
    };
    let reference_sim = &reference_entry.config.settings.sim_config;
    let duration_s = reference_sim.duration.num_seconds();
    let time_res_s = reference_sim.time_res.num_seconds();
    let reference_bldg_id = reference_entry.config.settings.bldg_id;
    match alignment {
        Some(Alignment::Instant(_)) => {
            let mut min_start = i64::MAX;
            let mut max_start = i64::MIN;
            for (entry, offset) in entries.iter().zip(offsets) {
                let Some(offset) = offset else {
                    continue;
                };
                // The configured timestamp's own offset is deliberately
                // ignored: its naive digits are local at the resolved site.
                let Some(start) = entry
                    .config
                    .settings
                    .sim_config
                    .start_time
                    .naive_local()
                    .checked_sub_offset(*offset)
                else {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                };
                let start = start.and_utc().timestamp();
                min_start = min_start.min(start);
                max_start = max_start.max(start);
            }
            Ok(Some(TimeGridSpec {
                duration_s,
                time_res_s,
                alignment_kind: TimeGridAlignmentKind::Instant,
                naive_start_ms: None,
                min_start_utc_s: Some(min_start),
                max_start_utc_s: Some(max_start),
                reference_bldg_id,
            }))
        }
        Some(Alignment::LocalClock) => Ok(Some(TimeGridSpec {
            duration_s,
            time_res_s,
            alignment_kind: TimeGridAlignmentKind::LocalClock,
            naive_start_ms: Some(
                reference_sim
                    .start_time
                    .naive_local()
                    .and_utc()
                    .timestamp_millis(),
            ),
            min_start_utc_s: None,
            max_start_utc_s: None,
            reference_bldg_id,
        })),
        None => Ok(Some(TimeGridSpec {
            duration_s,
            time_res_s,
            alignment_kind: TimeGridAlignmentKind::Implicit,
            naive_start_ms: Some(
                reference_sim
                    .start_time
                    .naive_local()
                    .and_utc()
                    .timestamp_millis(),
            ),
            min_start_utc_s: None,
            max_start_utc_s: None,
            reference_bldg_id,
        })),
    }
}

/// Whether a UTC epoch second can be expressed on the declared fixed-offset
/// calendar without overflowing chrono's representable range.
pub(super) fn instant_timestamp_representable(utc_s: i64, offset_s: i32) -> bool {
    utc_s
        .checked_add(i64::from(offset_s))
        .and_then(|wall| chrono::DateTime::from_timestamp(wall, 0))
        .is_some()
}

/// Whether the fleet-wide common window across runs starting at
/// `starts_utc_s`, each with `duration_s` seconds, holds at least one
/// whole reference period at `frequency` on the declared offset's calendar.
/// Returns `None` when the checked run-end, intersection, calendar or period
/// arithmetic overflows `i64` seconds or chrono's range.
///
/// This is the single `Instant` common-window contract for non-`RunPeriod`
/// frequencies, shared by [`check_time_grid`] and the coordinator's global
/// alignment validation. Callers pass every resolved run's start instant;
/// the coordinator passes each shard's `min_start_utc_s` and
/// `max_start_utc_s` because every shard shares one duration.
pub(super) fn instant_runs_share_whole_reference_period(
    starts_utc_s: impl IntoIterator<Item = i64>,
    duration_s: i64,
    frequency: &Frequency,
    offset_s: i32,
) -> Option<bool> {
    debug_assert!(!matches!(frequency, Frequency::RunPeriod));
    let mut latest_start = i64::MIN;
    let mut earliest_end = i64::MAX;
    let mut has_start = false;
    for start in starts_utc_s {
        has_start = true;
        latest_start = latest_start.max(start);
        let end = start.checked_add(duration_s)?;
        earliest_end = earliest_end.min(end);
    }
    if !has_start {
        return Some(false);
    }
    share_whole_reference_period_checked(latest_start, earliest_end, frequency, offset_s)
}

/// Whether the common window `[lo, hi)` holds a whole reference period at
/// `frequency` on the declared offset's calendar, with checked arithmetic on
/// the period endpoints. `None` means the period cannot be represented.
fn share_whole_reference_period_checked(
    lo: i64,
    hi: i64,
    frequency: &Frequency,
    offset_s: i32,
) -> Option<bool> {
    if hi <= lo {
        return Some(false);
    }
    // The first reference period that opens at or after `lo`: the floor
    // of `lo`, or the period after it when `lo` opens mid-period. When
    // that period closes by `hi`, a later one cannot either (the next
    // period's start is the earlier's end), so one check decides.
    let mut period = period_floor(lo, frequency, offset_s)?;
    if period < lo {
        period = period.checked_add(period_span(period, frequency, offset_s)?)?;
    }
    let end = period.checked_add(period_span(period, frequency, offset_s)?)?;
    Some(end <= hi)
}

/// Whether two runs, given their declared-offset wall-clock start and end
/// instants in epoch seconds, share at least one whole reference period
/// at the frequency: the runs' common window holds a whole period of the
/// declared offset's calendar. A `RunPeriod` is one period per run: the
/// runs must be the same window. Non-`RunPeriod` arithmetic is checked;
/// overflow reads as no shared whole period.
#[allow(clippy::too_many_arguments)]
pub(super) fn share_whole_reference_period(
    start_a: i64,
    end_a: i64,
    start_b: i64,
    end_b: i64,
    frequency: &Frequency,
    offset_s: i32,
) -> bool {
    let lo = start_a.max(start_b);
    let hi = end_a.min(end_b);
    if hi <= lo {
        return false;
    }
    if matches!(frequency, Frequency::RunPeriod) {
        return start_a == start_b && end_a == end_b;
    }
    share_whole_reference_period_checked(lo, hi, frequency, offset_s).unwrap_or(false)
}

/// The reference period's nominal start containing `wall_s`, on the
/// declared offset's wall clock in epoch seconds (the same flooring the
/// reducer's period start performs on its local milliseconds).
fn period_floor(utc_s: i64, frequency: &Frequency, offset_s: i32) -> Option<i64> {
    use chrono::Datelike;
    use chrono::NaiveDateTime;
    use chrono::Timelike;
    let wall_s = utc_s.checked_add(i64::from(offset_s))?;
    let naive = chrono::DateTime::from_timestamp(wall_s, 0)?.naive_utc();
    let floor: Option<NaiveDateTime> = match frequency {
        Frequency::Timestep | Frequency::RunPeriod => Some(naive),
        Frequency::Minutes(every) => {
            let every = i64::from(every.get());
            let minute = i64::from(naive.minute());
            naive
                .with_minute((minute / every * every) as u32)
                .and_then(|n| n.with_second(0))
                .and_then(|n| n.with_nanosecond(0))
        }
        Frequency::Hourly => naive
            .with_minute(0)
            .and_then(|n| n.with_second(0))
            .and_then(|n| n.with_nanosecond(0)),
        Frequency::Daily => {
            chrono::NaiveDate::from_ymd_opt(naive.year(), naive.month(), naive.day())
                .and_then(|date| date.and_hms_opt(0, 0, 0))
        }
        Frequency::Monthly => chrono::NaiveDate::from_ymd_opt(naive.year(), naive.month(), 1)
            .and_then(|date| date.and_hms_opt(0, 0, 0)),
        Frequency::Annual => chrono::NaiveDate::from_ymd_opt(naive.year(), 1, 1)
            .and_then(|date| date.and_hms_opt(0, 0, 0)),
    };
    let floor_wall_s = floor?.and_utc().timestamp();
    floor_wall_s.checked_sub(i64::from(offset_s))
}

/// The reference period's span in seconds: the frequency's own span, the
/// calendar month's or year's for the calendar frequencies, computed on the
/// declared offset's calendar.
fn period_span(period_start: i64, frequency: &Frequency, offset_s: i32) -> Option<i64> {
    use chrono::Datelike;
    match frequency {
        Frequency::Timestep | Frequency::RunPeriod => Some(0),
        Frequency::Minutes(every) => i64::from(every.get()).checked_mul(60),
        Frequency::Hourly => Some(3600),
        Frequency::Daily => Some(86_400),
        Frequency::Monthly | Frequency::Annual => {
            let wall_s = period_start.checked_add(i64::from(offset_s))?;
            let naive = chrono::DateTime::from_timestamp(wall_s, 0)?.naive_utc();
            let (next_month, next_year) = match frequency {
                Frequency::Monthly => {
                    let month = naive.month();
                    if month == 12 {
                        (1, naive.year().checked_add(1)?)
                    } else {
                        (month + 1, naive.year())
                    }
                }
                _ => (1, naive.year().checked_add(1)?),
            };
            let next = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)?
                .and_hms_opt(0, 0, 0)?
                .and_utc()
                .timestamp();
            let next_utc = next.checked_sub(i64::from(offset_s))?;
            next_utc.checked_sub(period_start)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    fn frequency_shapes() -> Vec<Frequency> {
        vec![
            Frequency::Minutes(NonZeroU32::new(15).expect("15")),
            Frequency::Hourly,
            Frequency::Daily,
            Frequency::Monthly,
            Frequency::Annual,
        ]
    }

    #[test]
    fn common_window_boundary_table_is_checked_across_frequency_shapes() {
        let start = 1_609_459_200_i64; // 2021-01-01T00:00:00Z
        for frequency in frequency_shapes() {
            let period = period_floor(start, &frequency, 0).expect("representable period");
            let span = period_span(period, &frequency, 0).expect("representable span");
            assert!(span > 0);
            let window = |start_utc: i64, duration: i64| -> Option<bool> {
                instant_runs_share_whole_reference_period([start_utc], duration, &frequency, 0)
            };
            assert_eq!(
                window(period, 0),
                Some(false),
                "{frequency:?}: empty window"
            );
            assert_eq!(
                window(period, span),
                Some(true),
                "{frequency:?}: exact contained period"
            );
            assert_eq!(
                window(period - 10, span + 20),
                Some(true),
                "{frequency:?}: period strictly inside window"
            );
            assert_eq!(
                window(period + 1, span - 1),
                Some(false),
                "{frequency:?}: touching period end without containing it"
            );
            assert_eq!(
                window(period, span - 1),
                Some(false),
                "{frequency:?}: window ends before period closes"
            );
            assert_eq!(
                window(period + 1, span),
                Some(false),
                "{frequency:?}: window starts mid-period and ends mid-next"
            );
            assert_eq!(
                window(period, 0),
                Some(false),
                "{frequency:?}: zero-duration at boundary"
            );
            assert_eq!(
                instant_runs_share_whole_reference_period(
                    [period, period + 2 * span],
                    span,
                    &frequency,
                    0,
                ),
                Some(false),
                "{frequency:?}: disjoint windows"
            );
            assert_eq!(
                instant_runs_share_whole_reference_period([start], span - 1, &frequency, 0,),
                Some(false),
                "{frequency:?}: contained window shorter than a period"
            );
        }
    }

    #[test]
    fn common_window_floors_on_the_declared_offset_calendar() {
        // -07:00 daily periods start at 07:00 UTC.
        let midnight_utc = 1_609_459_200_i64;
        assert_eq!(
            instant_runs_share_whole_reference_period(
                [midnight_utc],
                86_400,
                &Frequency::Daily,
                -7 * 3600
            ),
            Some(false),
            "a UTC-day window does not contain a -07:00 local day"
        );
        assert_eq!(
            instant_runs_share_whole_reference_period(
                [midnight_utc + 7 * 3600],
                86_400,
                &Frequency::Daily,
                -7 * 3600
            ),
            Some(true),
            "a -07:00 local-day window contains its whole reference period"
        );
        // +05:30 hourly periods start at :30 past each UTC hour.
        assert_eq!(
            instant_runs_share_whole_reference_period(
                [midnight_utc],
                3_600,
                &Frequency::Hourly,
                5 * 3600 + 30 * 60
            ),
            Some(false),
            "a UTC-hour window contains no whole +05:30 hourly period"
        );
        assert_eq!(
            instant_runs_share_whole_reference_period(
                [midnight_utc + 30 * 60],
                3_600,
                &Frequency::Hourly,
                5 * 3600 + 30 * 60
            ),
            Some(true),
            "a window aligned to +05:30 contains one whole hourly period"
        );
    }

    #[test]
    fn period_arithmetic_rejects_unrepresentable_timestamps() {
        assert_eq!(period_floor(i64::MAX, &Frequency::Daily, 0), None);
        assert_eq!(period_floor(i64::MIN, &Frequency::Daily, 0), None);
        assert_eq!(
            instant_runs_share_whole_reference_period([i64::MAX], 3_600, &Frequency::Hourly, 0),
            None
        );
        let min_utc = chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp();
        let max_utc = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp();
        assert!(!instant_timestamp_representable(min_utc, -3_600));
        assert!(!instant_timestamp_representable(max_utc, 3_600));
        assert_eq!(
            instant_runs_share_whole_reference_period([min_utc], 3_600, &Frequency::Hourly, -3_600),
            None
        );
        assert_eq!(
            instant_runs_share_whole_reference_period(
                [chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp()],
                3_600,
                &Frequency::Annual,
                0
            ),
            None
        );
        assert!(!instant_timestamp_representable(i64::MAX, 0));
        assert!(!instant_timestamp_representable(i64::MIN, 0));
        let max_year = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp();
        assert_eq!(
            period_span(
                period_floor(max_year, &Frequency::Annual, 0).expect("floored max year"),
                &Frequency::Annual,
                0
            ),
            None,
            "an annual span past chrono's maximum year is unrepresentable"
        );
        assert!(share_whole_reference_period(
            1_609_459_200,
            1_609_462_800,
            1_609_459_200,
            1_609_462_800,
            &Frequency::RunPeriod,
            0
        ));
        assert!(!share_whole_reference_period(
            1_609_459_200,
            1_609_462_800,
            1_609_459_201,
            1_609_462_800,
            &Frequency::RunPeriod,
            0
        ));
    }
}
