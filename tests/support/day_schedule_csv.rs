//! One full day of 15-minute explicit schedule rows, included by path into
//! each benchmark and regression target that writes a schedule fixture.

/// A 96-row day at 15 min from `2021-01-01T00:00:00-07:00`: `header` (its
/// trailing newline added here), then one row per step whose data fields
/// cycle `pattern`.
///
/// One full day is the span a warm-up-enabled run's schedule coverage check
/// needs, so a fixture written here covers every 24 h run and warns only on
/// the longer runs that wrap cyclically past the day.
pub fn day_schedule_csv(header: &str, pattern: &[&str]) -> String {
    let mut rows = String::from(header);
    rows.push('\n');
    for step in 0..96 {
        let minutes = step * 15;
        rows.push_str(&format!(
            "2021-01-01T{:02}:{:02}:00-07:00,{}\n",
            minutes / 60,
            minutes % 60,
            pattern[step % pattern.len()]
        ));
    }
    rows
}
