//! Calendar time-grid and fold-alignment helpers for the fleet's homes.

use chrono::{FixedOffset, TimeZone};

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
/// resolution are, every start instant falls on a step boundary of the
/// declared offset's calendar, and the runs share at least one whole
/// reference period at the report's frequency. The first home, in entry
/// order, that breaks the rule is the error's.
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
    let instant_alignment = match alignment {
        Some(Alignment::Instant(offset)) => Some(offset),
        Some(Alignment::LocalClock) | None => None,
    };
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
                let start_instant = sim.start_time.naive_local()
                    - FixedOffset::east_opt(home_offset_s).expect("a resolved offset");
                let wall_start = origin.from_utc_datetime(&start_instant);
                let step_s = sim.time_res.num_seconds();
                let midnight = wall_start
                    .date_naive()
                    .and_hms_opt(0, 0, 0)
                    .expect("midnight is a real time");
                let from_midnight = (wall_start.naive_local() - midnight).num_seconds();
                if step_s <= 0 || from_midnight % step_s != 0 {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                }
                // The runs share at least one whole reference period at
                // the report's frequency, here against the reference
                // home's run.
                let reference_sim = &reference_entry.config.settings.sim_config;
                let reference_offset_s = reference_offset.expect("checked").local_minus_utc();
                let reference_start = reference_sim.start_time.naive_local()
                    - FixedOffset::east_opt(reference_offset_s).expect("a resolved offset");
                let shares = share_whole_reference_period(
                    wall_start.timestamp(),
                    origin
                        .from_utc_datetime(&(start_instant + sim.duration))
                        .timestamp(),
                    origin.from_utc_datetime(&reference_start).timestamp(),
                    origin
                        .from_utc_datetime(&(reference_start + reference_sim.duration))
                        .timestamp(),
                    &frequency,
                );
                if !shares {
                    return Err(FleetError::HeterogeneousTimeGrid {
                        bldg_id: entry.config.settings.bldg_id,
                    });
                }
            }
        }
    }
    Ok(())
}

/// Whether two runs, given their declared-offset wall-clock start and end
/// instants in epoch seconds, share at least one whole reference period
/// at the frequency: the runs' common window holds a whole period of the
/// declared offset's calendar. A `RunPeriod` is one period per run: the
/// runs must be the same window.
fn share_whole_reference_period(
    start_a: i64,
    end_a: i64,
    start_b: i64,
    end_b: i64,
    frequency: &Frequency,
) -> bool {
    let lo = start_a.max(start_b);
    let hi = end_a.min(end_b);
    if hi <= lo {
        return false;
    }
    if matches!(frequency, Frequency::RunPeriod) {
        return start_a == start_b && end_a == end_b;
    }
    // The first reference period that opens at or after `lo`: the floor
    // of `lo`, or the period after it when `lo` opens mid-period. When
    // that period closes by `hi`, a later one cannot either (the next
    // period's start is the earlier's end), so one check decides.
    let mut period = period_floor(lo, frequency);
    if period < lo {
        period = period + period_span(period, frequency);
    }
    period + period_span(period, frequency) <= hi
}

/// The reference period's nominal start containing `wall_s`, on the
/// declared offset's wall clock in epoch seconds (the same flooring the
/// reducer's period start performs on its local milliseconds).
fn period_floor(wall_s: i64, frequency: &Frequency) -> i64 {
    use chrono::Datelike;
    use chrono::NaiveDateTime;
    use chrono::Timelike;
    let Some(naive) = chrono::DateTime::from_timestamp(wall_s, 0).map(|t| t.naive_utc()) else {
        return wall_s;
    };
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
    floor.unwrap_or(naive).and_utc().timestamp()
}

/// The reference period's span in seconds: the frequency's own span, the
/// calendar month's or year's for the calendar frequencies.
fn period_span(period_start: i64, frequency: &Frequency) -> i64 {
    use chrono::Datelike;
    match frequency {
        Frequency::Timestep | Frequency::RunPeriod => 0,
        Frequency::Minutes(every) => i64::from(every.get()) * 60,
        Frequency::Hourly => 3600,
        Frequency::Daily => 86_400,
        Frequency::Monthly | Frequency::Annual => {
            let Some(naive) =
                chrono::DateTime::from_timestamp(period_start, 0).map(|t| t.naive_utc())
            else {
                return 0;
            };
            let (next_month, next_year) = match frequency {
                Frequency::Monthly => {
                    let month = naive.month();
                    (
                        (if month == 12 { 1 } else { month + 1 }),
                        if month == 12 {
                            naive.year() + 1
                        } else {
                            naive.year()
                        },
                    )
                }
                _ => (1, naive.year() + 1),
            };
            let next = chrono::NaiveDate::from_ymd_opt(next_year, next_month, 1)
                .expect("a real period start")
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_utc()
                .timestamp();
            next - period_start
        }
    }
}
