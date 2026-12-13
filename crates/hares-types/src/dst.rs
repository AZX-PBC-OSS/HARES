//! The fixed-date annual daylight saving window.
//!
//! HPXML declares `<Building/Site/TimeZone/DSTObserved>` with explicit
//! `DST{Begin,End}{Month,DayOfMonth}` extension dates, and EnergyPlus's
//! `RunPeriodControl:DaylightSavingTime` declares the same kind of window.
//! Both are whole-day, fixed-date rules, not IANA zone transitions: every
//! local standard-time calendar day in `[begin, end]` is a daylight saving
//! day, including the endpoints. A window whose end falls before its begin
//! wraps across December 31 for the Southern Hemisphere.

use chrono::{Datelike, NaiveDate};

/// A reference non-leap year: a month/day the calendar can hold in 2001 is one
/// it can hold in every non-leap year, so February 29 and days past a month's
/// length are rejected without a hand-rolled month-length table.
const NON_LEAP_REFERENCE_YEAR: i32 = 2001;

/// Reject a month/day pair the non-leap calendar cannot hold.
fn validate_month_day(label: &str, month: u8, day: u8) -> Result<(), String> {
    if NaiveDate::from_ymd_opt(NON_LEAP_REFERENCE_YEAR, u32::from(month), u32::from(day)).is_none()
    {
        return Err(format!(
            "{label} {month}/{day} is not a valid date on the non-leap calendar"
        ));
    }
    Ok(())
}

/// A validated fixed-date annual daylight saving window, inclusive of both
/// endpoints.
///
/// Construct one through [`DstWindow::new`], which rejects a month/day the
/// non-leap calendar cannot hold (including February 29), or take the
/// [`DstWindow::US_DEFAULT`] fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DstWindow {
    begin_month: u8,
    begin_day: u8,
    end_month: u8,
    end_day: u8,
}

impl DstWindow {
    /// The OpenStudio-HPXML US fallback window: March 12 through November 5
    /// inclusive.
    pub const US_DEFAULT: Self = Self {
        begin_month: 3,
        begin_day: 12,
        end_month: 11,
        end_day: 5,
    };

    /// Construct a validated window against a non-leap calendar.
    ///
    /// Permits `end < begin` for a Southern Hemisphere interval wrapping
    /// across December 31.
    ///
    /// # Errors
    ///
    /// A descriptive message when a month is outside 1 through 12 or a day is
    /// outside 1 through the month's non-leap length (so February 29, April 31
    /// and day 0 are all rejected).
    pub fn new(begin_month: u8, begin_day: u8, end_month: u8, end_day: u8) -> Result<Self, String> {
        validate_month_day("DST begin", begin_month, begin_day)?;
        validate_month_day("DST end", end_month, end_day)?;
        Ok(Self {
            begin_month,
            begin_day,
            end_month,
            end_day,
        })
    }

    /// The window's first month (1 through 12).
    #[must_use]
    pub const fn begin_month(self) -> u8 {
        self.begin_month
    }

    /// The window's first day of month (1 through the month's length).
    #[must_use]
    pub const fn begin_day(self) -> u8 {
        self.begin_day
    }

    /// The window's last month (1 through 12).
    #[must_use]
    pub const fn end_month(self) -> u8 {
        self.end_month
    }

    /// The window's last day of month (1 through the month's length).
    #[must_use]
    pub const fn end_day(self) -> u8 {
        self.end_day
    }

    /// Whether daylight saving is active on local standard-time `date`.
    ///
    /// Both endpoints are inclusive. A window whose end precedes its begin
    /// wraps across December 31, so the active span is `[begin, Dec 31]` and
    /// `[Jan 1, end]`.
    #[must_use]
    pub fn is_dst_active_on(self, date: NaiveDate) -> bool {
        let key = (date.month() as u8, date.day() as u8);
        let start = (self.begin_month, self.begin_day);
        let end = (self.end_month, self.end_day);
        if end >= start {
            key >= start && key <= end
        } else {
            key >= start || key <= end
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn date(month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2024, month, day).expect("a real calendar date")
    }

    #[test]
    fn new_accepts_valid_non_leap_dates() {
        let window = DstWindow::new(3, 12, 11, 5).expect("a valid window");
        assert_eq!(window.begin_month(), 3);
        assert_eq!(window.begin_day(), 12);
        assert_eq!(window.end_month(), 11);
        assert_eq!(window.end_day(), 5);
    }

    #[test]
    fn new_accepts_a_full_month_and_the_last_day_of_february() {
        assert!(DstWindow::new(1, 1, 12, 31).is_ok());
        assert!(DstWindow::new(2, 28, 3, 1).is_ok());
    }

    #[test]
    fn new_rejects_invalid_calendar_dates() {
        for (bm, bd, em, ed) in [
            (2, 29, 11, 5),
            (3, 12, 2, 29),
            (0, 1, 11, 5),
            (13, 1, 11, 5),
            (3, 0, 11, 5),
            (3, 12, 4, 31),
            (3, 12, 11, 32),
        ] {
            let err = DstWindow::new(bm, bd, em, ed)
                .expect_err("an invalid calendar date must be rejected");
            assert!(
                err.contains("DST begin") || err.contains("DST end"),
                "the error names the offending endpoint, got: {err}"
            );
        }
    }

    #[test]
    fn new_rejects_february_29_with_a_reason() {
        let err = DstWindow::new(3, 12, 2, 29).expect_err("February 29 is not a valid boundary");
        assert!(err.contains("29"), "the reason names the value, got: {err}");
        assert!(err.contains('2'), "the reason names the month, got: {err}");
    }

    #[test]
    fn us_default_window_is_march_12_through_november_5() {
        assert_eq!(
            DstWindow::US_DEFAULT,
            DstWindow::new(3, 12, 11, 5).expect("the US window is valid")
        );
    }

    #[test]
    fn endpoints_are_inclusive() {
        let window = DstWindow::new(3, 12, 11, 5).expect("the US window");
        assert!(window.is_dst_active_on(date(3, 12)));
        assert!(window.is_dst_active_on(date(11, 5)));
        assert!(window.is_dst_active_on(date(7, 1)));
    }

    #[test]
    fn days_outside_the_window_are_standard_time() {
        let window = DstWindow::new(3, 12, 11, 5).expect("the US window");
        assert!(!window.is_dst_active_on(date(3, 11)));
        assert!(!window.is_dst_active_on(date(11, 6)));
        assert!(!window.is_dst_active_on(date(1, 1)));
        assert!(!window.is_dst_active_on(date(12, 31)));
    }

    #[test]
    fn southern_hemisphere_window_wraps_across_december_31() {
        // October 1 through March 31: active in the austral summer.
        let window = DstWindow::new(10, 1, 3, 31).expect("a Southern Hemisphere window");
        assert!(window.is_dst_active_on(date(10, 1)));
        assert!(window.is_dst_active_on(date(12, 31)));
        assert!(window.is_dst_active_on(date(1, 1)));
        assert!(window.is_dst_active_on(date(3, 31)));
        assert!(!window.is_dst_active_on(date(9, 30)));
        assert!(!window.is_dst_active_on(date(4, 1)));
        assert!(!window.is_dst_active_on(date(7, 1)));
    }

    #[test]
    fn a_single_day_window_is_active_only_on_that_day() {
        let window = DstWindow::new(6, 15, 6, 15).expect("a one-day window");
        assert!(window.is_dst_active_on(date(6, 15)));
        assert!(!window.is_dst_active_on(date(6, 14)));
        assert!(!window.is_dst_active_on(date(6, 16)));
    }

    #[test]
    fn leap_day_reads_as_its_own_month_day() {
        // February 29 is a real date in 2024; the tuple comparison must not
        // treat it as March 1.
        let window = DstWindow::new(3, 1, 11, 5).expect("a window beginning March 1");
        assert!(!window.is_dst_active_on(date(2, 29)));
        assert!(window.is_dst_active_on(date(3, 1)));
    }
}
