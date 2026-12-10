//! 15-minute explicit schedule rows, included by path into each benchmark
//! and regression target that writes a schedule fixture.

use chrono::{Duration, NaiveDate};

/// A `days`-long 15-minute schedule from `2021-01-01T00:00:00-07:00`:
/// `header` (its trailing newline added here), then one row per step whose
/// data fields cycle `pattern`.
///
/// One full day is the span a warm-up-enabled run's schedule coverage check
/// needs, so a fixture written here covers every 24 h run and warns only on
/// the longer runs that wrap cyclically past the day. A longer run (the
/// annual fleet benchmark) asks for `days` spanning its duration instead, so
/// its schedule does not wrap.
pub fn schedule_csv(days: usize, header: &str, pattern: &[&str]) -> String {
    let mut rows = String::from(header);
    rows.push('\n');
    let start = NaiveDate::from_ymd_opt(2021, 1, 1).expect("valid date");
    for day in 0..days {
        let date = start + Duration::days(day as i64);
        for step in 0..96 {
            let minutes = step * 15;
            rows.push_str(&format!(
                "{}T{:02}:{:02}:00-07:00,{}\n",
                date.format("%Y-%m-%d"),
                minutes / 60,
                minutes % 60,
                pattern[step % pattern.len()]
            ));
        }
    }
    rows
}

/// A one-day schedule: the standard fixture every 24 h run shares.
pub fn day_schedule_csv(header: &str, pattern: &[&str]) -> String {
    schedule_csv(1, header, pattern)
}
