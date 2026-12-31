//! EnergyPlus Weather (EPW) file parser.
//!
//! ## Leap year handling
//!
//! HARES supports both 8760-row (standard year) and 8784-row (leap year) EPW
//! files. Unlike OCHRE, which strips February 29 data, HARES preserves the full
//! leap year data. This means annual simulations from a leap-year EPW will have
//! 366 days of weather; weather reads address records by local calendar date
//! and hour (wrapping by day of year for typical years) while schedules address
//! cyclically, so multi-year or cross-year simulations read the matching date
//! and schedule phase.

use std::fs;
use std::path::Path;

use chrono::NaiveDate;

use hares_physics::constants::{
    CELSIUS_TO_KELVIN as KELVIN_OFFSET_C, HOURS_PER_YEAR, STEFAN_BOLTZMANN,
};
use hares_types::DstWindow;
use hares_types::parse_trimmed_f64;
use tracing::{debug, warn};

use crate::weather::{
    DataPeriod, PressureSource, RecordLabel, RecordStamp, StampConvention, WeatherDstDates,
    WeatherError, WeatherMeta, WeatherTimeSeries,
};

#[cfg(test)]
#[path = "../../../tests/support/ochre_hold.rs"]
mod ochre_hold;

const EXPECTED_RECORDS_STANDARD: usize = 8760;
const EXPECTED_RECORDS_LEAP: usize = 8784;

/// Physical observation bounds shared by file parsers and external ticks.
pub(crate) const DRY_BULB_MIN_C: f64 = -60.0;
pub(crate) const DRY_BULB_MAX_C: f64 = 55.0;
pub(crate) const RELATIVE_HUMIDITY_MIN: f64 = 0.0;
pub(crate) const RELATIVE_HUMIDITY_MAX: f64 = 1.0;
pub(crate) const RELATIVE_HUMIDITY_MIN_PCT: f64 = RELATIVE_HUMIDITY_MIN * 100.0;
pub(crate) const RELATIVE_HUMIDITY_MAX_PCT: f64 = RELATIVE_HUMIDITY_MAX * 100.0;
pub(crate) const GHI_MIN_W_M2: f64 = 0.0;
pub(crate) const GHI_MAX_W_M2: f64 = 1500.0;
pub(crate) const DNI_MIN_W_M2: f64 = 0.0;
pub(crate) const DNI_MAX_W_M2: f64 = 1100.0;
pub(crate) const DHI_MIN_W_M2: f64 = 0.0;
pub(crate) const DHI_MAX_W_M2: f64 = 800.0;
pub(crate) const WIND_SPEED_MIN_M_S: f64 = 0.0;
pub(crate) const WIND_SPEED_MAX_M_S: f64 = 60.0;
pub(crate) const PRESSURE_MIN_KPA: f64 = 60.0;
pub(crate) const PRESSURE_MAX_KPA: f64 = 110.0;
pub(crate) const OPAQUE_SKY_COVER_MIN: f64 = 0.0;
pub(crate) const OPAQUE_SKY_COVER_MAX: f64 = 10.0;

const LOCATION_MIN_FIELDS: usize = 10;
const DATA_PERIOD_MIN_FIELDS: usize = 3;
const EPW_RECORD_MIN_FIELDS: usize = 24;

const IDX_YEAR: usize = 0;
const IDX_MONTH: usize = 1;
const IDX_DAY: usize = 2;
const IDX_HOUR: usize = 3;
const IDX_MINUTE: usize = 4;

const IDX_DRY_BULB_C: usize = 6;
const IDX_DEW_POINT_C: usize = 7;
const IDX_REL_HUMIDITY_PCT: usize = 8;
const IDX_PRESSURE_PA: usize = 9;
const IDX_HORIZONTAL_INFRARED: usize = 12;
const IDX_GHI_W_M2: usize = 13;
const IDX_DNI_W_M2: usize = 14;
const IDX_DHI_W_M2: usize = 15;
const IDX_WIND_DIR_DEG: usize = 20;
const IDX_WIND_SPEED_M_S: usize = 21;
const IDX_OPAQUE_SKY_COVER: usize = 23;
const IDX_LIQUID_PRECIP_DEPTH_MM: usize = 33;

/// Parsed outdoor design dry-bulb temperatures [°C] from EPW header line 2.
///
/// Extracted from the ASHRAE `Heating`/`Cooling` sections when available
/// (TMY3 EPW files): `heating_design_db_c` is the 99.6% heating design
/// dry-bulb; `cooling_design_db_c` is the 0.4% cooling design dry-bulb.
///
/// Falls back to the `Extremes` section for non-TMY3 EPW formats that lack
/// ASHRAE design condition sections.
///
/// EPW Data Dictionary v9.6 §DESIGN CONDITIONS: the design-conditions line
/// is an informational header. Authoritative design-day data lives in
/// separate DDY (Design Day) files. The values here provide a design
/// temperature when DDY data or ASHRAE 152 station data is unavailable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesignConditions {
    /// 99.6% heating design dry-bulb temperature [°C] from ASHRAE Heating
    /// section, or minimum of extreme lows from the Extremes fallback.
    pub heating_design_db_c: f64,
    /// 0.4% cooling design dry-bulb temperature [°C] from ASHRAE Cooling
    /// section, or maximum of extreme highs from the Extremes fallback.
    pub cooling_design_db_c: f64,
}

/// Parse an EPW file into an hourly weather time series.
pub fn parse_epw<P: AsRef<Path>>(path: P) -> Result<WeatherTimeSeries, WeatherError> {
    let path_ref = path.as_ref();
    let contents = fs::read_to_string(path_ref).map_err(|source| WeatherError::Io {
        path: path_ref.display().to_string(),
        source,
    })?;

    parse_epw_str(&contents)
}

/// Extract the US state abbreviation from an EPW file's LOCATION header.
///
/// Reads only the first line of the file. Returns the two-letter state
/// abbreviation (e.g. `"CO"`) from field index 2 of the LOCATION header
/// per the EPW Data Dictionary, or `None` if the file is missing,
/// unreadable, or the header is absent.
pub fn parse_epw_location_state<P: AsRef<Path>>(path: P) -> Option<String> {
    let path_ref = path.as_ref();
    if path_ref.extension()?.to_str()? != "epw" {
        return None;
    }
    let first_line =
        std::io::BufRead::lines(std::io::BufReader::new(fs::File::open(path_ref).ok()?))
            .next()?
            .ok()?;

    if !first_line.starts_with("LOCATION") {
        return None;
    }
    let fields: Vec<&str> = first_line.split(',').collect();
    if fields.len() < 3 {
        return None;
    }
    let state = fields[2].trim();
    if state.len() == 2 && state.chars().all(|c| c.is_ascii_uppercase()) {
        Some(state.to_string())
    } else {
        None
    }
}

/// Extract the WMO station number from an EPW file's LOCATION header.
///
/// Reads only the first line of the file. Returns the station number
/// (e.g. `"725650"`) from field index 5 of the LOCATION header per the
/// EPW Data Dictionary (the same value `parse_weather` puts on
/// [`crate::WeatherMeta::station_wmo`]), or `None` if the file is missing,
/// unreadable, or the field is absent.
pub fn parse_epw_station_wmo<P: AsRef<Path>>(path: P) -> Option<String> {
    let path_ref = path.as_ref();
    if path_ref.extension()?.to_str()? != "epw" {
        return None;
    }
    let first_line =
        std::io::BufRead::lines(std::io::BufReader::new(fs::File::open(path_ref).ok()?))
            .next()?
            .ok()?;

    if !first_line.starts_with("LOCATION") {
        return None;
    }
    let fields: Vec<&str> = first_line.split(',').collect();
    let wmo = fields.get(5)?.trim();
    (!wmo.is_empty()).then(|| wmo.to_string())
}

pub(crate) fn parse_epw_str(contents: &str) -> Result<WeatherTimeSeries, WeatherError> {
    crate::parse_counts::bump_weather();
    let mut lines = contents.lines();

    let location_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW location header".to_string()))?;
    let design_conditions_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW design-conditions header".to_string()))?;
    let ground_temp_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW ground-temperature header".to_string()))?;
    let typical_extreme_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW typical/extreme header".to_string()))?;
    let holidays_daylight_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW holidays/daylight header".to_string()))?;
    let comments_1_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW comments 1 header".to_string()))?;
    let comments_2_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW comments 2 header".to_string()))?;
    let data_period_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("missing EPW data-period header".to_string()))?;

    let design_conditions = parse_design_conditions(design_conditions_line);
    let _ = typical_extreme_line;

    // Parse the HOLIDAYS/DAYLIGHT SAVINGS header: field A1 (Leap Year
    // Observed) gates Feb 29 processing, and fields A2/A3 carry the daylight
    // saving window a home without explicit HPXML dates falls back to.
    // EnergyPlus stores A1 in `WFAllowsLeapYears` (WeatherManager.cc:7889).
    let (wf_allows_leap_years, dst_dates) = parse_holidays_daylight_header(holidays_daylight_line)?;
    let _ = comments_1_line;
    let _ = comments_2_line;

    let mut meta = parse_location_header(location_line)?;
    meta.dst_dates = dst_dates;
    let (records_per_hour, data_period) = parse_data_period(data_period_line)?;
    // A sub-hourly file (N records per hour) is read in order at its own
    // interval: source step 3600/N. Every record's stamp labels its
    // interval's end (the minute field is the interval's closing minute),
    // at every records-per-hour, so the run at the file's own interval
    // reads each record at the step it covers.
    meta.source_step_secs = 3600 / records_per_hour;
    meta.data_period = data_period;
    let epw_ground_temps = parse_ground_temperatures(ground_temp_line);

    // The columns are pushed directly, one pre-sized vector per field: no
    // intermediate record struct and no transpose pass. The data rows are
    // the non-empty lines the header reads left.
    let data_rows = lines.clone().filter(|line| !line.trim().is_empty()).count();
    let mut dry_bulb_c: Vec<f64> = Vec::with_capacity(data_rows);
    let mut dew_point_c: Vec<f64> = Vec::with_capacity(data_rows);
    let mut rel_humidity_pct: Vec<f64> = Vec::with_capacity(data_rows);
    let mut pressure_kpa: Vec<f64> = Vec::with_capacity(data_rows);
    let mut ghi_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut dni_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut dhi_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut wind_speed_m_s: Vec<f64> = Vec::with_capacity(data_rows);
    let mut wind_dir_deg: Vec<f64> = Vec::with_capacity(data_rows);
    let mut opaque_sky_cover: Vec<f64> = Vec::with_capacity(data_rows);
    let mut horizontal_infrared_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut sky_temp_c: Vec<f64> = Vec::with_capacity(data_rows);
    let mut liquid_precip_m: Vec<f64> = Vec::with_capacity(data_rows);
    let mut record_stamps: Vec<RecordStamp> = Vec::with_capacity(data_rows);
    let mut precip_field_absent = false;
    let mut precip_sentinel_seen = false;
    // One scratch buffer reused for every row's fields.
    let mut fields: Vec<&str> = Vec::new();

    for (data_index, line) in lines.filter(|l| !l.trim().is_empty()).enumerate() {
        let row = data_index + 1;
        fields.clear();
        fields.extend(line.split(','));
        if fields.len() < EPW_RECORD_MIN_FIELDS {
            return Err(WeatherError::Parse(format!(
                "row {row}: expected at least {EPW_RECORD_MIN_FIELDS} fields, got {}",
                fields.len()
            )));
        }

        let year = parse_i32(fields[IDX_YEAR], row, "year")?;
        let month = parse_u32(fields[IDX_MONTH], row, "month")?;
        let day = parse_u32(fields[IDX_DAY], row, "day")?;
        let hour = parse_u32(fields[IDX_HOUR], row, "hour")?;
        if !(1..=24).contains(&hour) {
            return Err(WeatherError::Validation(format!(
                "row {row}: hour must be in 1..=24, got {hour}"
            )));
        }
        // The record's minute field, kept as the file states it (the
        // interval's closing minute; hourly files write 0 or 60, some
        // writers a whole-number float).
        let minute_raw = parse_f64(fields[IDX_MINUTE], row, "minute")?;
        let minute = minute_raw.floor();
        if !(0.0..=60.0).contains(&minute) {
            return Err(WeatherError::Validation(format!(
                "row {row}: minute must be in 0..=60, got {minute_raw}"
            )));
        }
        let minute = minute as u32;
        if NaiveDate::from_ymd_opt(year, month, day).is_none() {
            return Err(WeatherError::Validation(format!(
                "row {row}: invalid date year={year}, month={month}, day={day}"
            )));
        }

        let dry_bulb_value = parse_f64(fields[IDX_DRY_BULB_C], row, "dry_bulb_c")?;
        if !(DRY_BULB_MIN_C..=DRY_BULB_MAX_C).contains(&dry_bulb_value) {
            return Err(WeatherError::Validation(format!(
                "row {row}: dry bulb out of range [-60, 55] C: {dry_bulb_value}"
            )));
        }

        let dew_point_value = parse_f64(fields[IDX_DEW_POINT_C], row, "dew_point_c")?;
        if dew_point_value > dry_bulb_value {
            return Err(WeatherError::Validation(format!(
                "row {row}: dew point ({dew_point_value}) exceeds dry bulb ({dry_bulb_value})"
            )));
        }

        let rel_humidity_value = parse_f64(fields[IDX_REL_HUMIDITY_PCT], row, "rel_humidity_pct")?;

        let pressure_value = parse_f64(fields[IDX_PRESSURE_PA], row, "pressure_pa")? / 1000.0;
        if !(PRESSURE_MIN_KPA..=PRESSURE_MAX_KPA).contains(&pressure_value) {
            return Err(WeatherError::Validation(format!(
                "row {row}: pressure out of range [60, 110] kPa: {pressure_value}"
            )));
        }

        let ghi_value = parse_f64(fields[IDX_GHI_W_M2], row, "ghi_w_m2")?;
        if !(GHI_MIN_W_M2..=GHI_MAX_W_M2).contains(&ghi_value) {
            return Err(WeatherError::Validation(format!(
                "row {row}: GHI out of range [0, 1500] W/m^2: {ghi_value}"
            )));
        }

        let dni_value = parse_f64(fields[IDX_DNI_W_M2], row, "dni_w_m2")?;
        let dhi_value = parse_f64(fields[IDX_DHI_W_M2], row, "dhi_w_m2")?;

        let wind_dir_value = parse_f64(fields[IDX_WIND_DIR_DEG], row, "wind_dir_deg")?;
        let wind_speed_value = parse_f64(fields[IDX_WIND_SPEED_M_S], row, "wind_speed_m_s")?;
        if !(WIND_SPEED_MIN_M_S..=WIND_SPEED_MAX_M_S).contains(&wind_speed_value) {
            return Err(WeatherError::Validation(format!(
                "row {row}: wind speed out of range [0, 60] m/s: {wind_speed_value}"
            )));
        }

        let opaque_cover_value = parse_f64(fields[IDX_OPAQUE_SKY_COVER], row, "opaque_sky_cover")?;

        let horizontal_infrared_value =
            parse_f64(fields[IDX_HORIZONTAL_INFRARED], row, "horizontal_infrared")?;
        if !(0.0..=MAX_HORIZONTAL_INFRARED_W_M2).contains(&horizontal_infrared_value) {
            return Err(WeatherError::Validation(format!(
                "row {row}: horizontal infrared out of range [0, {MAX_HORIZONTAL_INFRARED_W_M2}] W/m²: {horizontal_infrared_value}"
            )));
        }

        let sky_temp_value = compute_sky_temp_c(
            horizontal_infrared_value,
            dry_bulb_value,
            dew_point_value,
            rel_humidity_value,
            opaque_cover_value,
            SkyTempModel::default(),
        );

        let precip_value = if fields.len() > IDX_LIQUID_PRECIP_DEPTH_MM {
            let raw_field = fields[IDX_LIQUID_PRECIP_DEPTH_MM];
            match parse_f64(raw_field, row, "liquid_precip_mm") {
                Ok(value) if value >= 900.0 => {
                    // EPW sentinel for field 33 (Liquid Precipitation Depth) is 999
                    // per EnergyPlus IDD: N33, \missing 999.
                    // Threshold 900.0 catches 999 and common sentinel variants.
                    precip_sentinel_seen = true;
                    0.0
                }
                Ok(value) => value.max(0.0) / 1000.0,
                Err(_) => {
                    warn!(
                        row = row,
                        raw = raw_field.trim(),
                        "field 33 (liquid_precip_mm) parse error; substituting 0.0"
                    );
                    0.0
                }
            }
        } else {
            precip_field_absent = true;
            0.0
        };

        dry_bulb_c.push(dry_bulb_value);
        dew_point_c.push(dew_point_value);
        rel_humidity_pct.push(rel_humidity_value);
        pressure_kpa.push(pressure_value);
        ghi_w_m2.push(ghi_value);
        dni_w_m2.push(dni_value);
        dhi_w_m2.push(dhi_value);
        wind_speed_m_s.push(wind_speed_value);
        wind_dir_deg.push(wind_dir_value);
        opaque_sky_cover.push(opaque_cover_value);
        horizontal_infrared_w_m2.push(horizontal_infrared_value);
        sky_temp_c.push(sky_temp_value);
        liquid_precip_m.push(precip_value);
        record_stamps.push(RecordStamp {
            year,
            month: u8::try_from(month).unwrap_or(u8::MAX),
            day: u8::try_from(day).unwrap_or(u8::MAX),
            hour: u8::try_from(hour).unwrap_or(u8::MAX),
            minute: u8::try_from(minute).unwrap_or(u8::MAX),
        });
    }

    if precip_field_absent {
        debug!(
            "EPW file has no precipitation data (field 33 absent); liquid_precip_m set to 0.0 for all rows"
        );
    }
    if precip_sentinel_seen {
        debug!(
            "EPW file contains missing-data sentinel in field 33 (Liquid Precipitation Depth >= 900 mm); treated as 0.0"
        );
    }

    // The record count must match the file's own data period: a
    // complete-year period (Jan 1 to Dec 31) carries 8760 records, or
    // 8784 when the file observes the leap day; a partial period carries
    // the period's days (28 or 29 when it spans February). Every weather
    // file a run reads needs a complete year: the water-mains annual
    // mean and monthly range and the ground temperature derived from
    // twelve monthly dry-bulb means need twelve complete months, and
    // HARES substitutes no value it was not given.
    let (expected_standard, expected_leap) = if data_period.is_complete_year() {
        (
            Some(EXPECTED_RECORDS_STANDARD * records_per_hour as usize),
            Some(EXPECTED_RECORDS_LEAP * records_per_hour as usize),
        )
    } else {
        // The period's day count in each calendar: a day the calendar does
        // not contain (a non-leap February 29 among them) leaves that
        // calendar's count None, and the file must match the calendar
        // that can hold its period.
        let to_records =
            |days: Option<usize>| days.map(|days| days * 24 * records_per_hour as usize);
        (
            to_records(data_period_day_count(data_period, false)),
            to_records(data_period_day_count(data_period, true)),
        )
    };
    let count_matches =
        |count: usize, expected: Option<usize>| expected.is_some_and(|expected| count == expected);
    let record_count = dry_bulb_c.len();
    if !count_matches(record_count, expected_standard)
        && !count_matches(record_count, expected_leap)
    {
        let expected = |expected: Option<usize>| match expected {
            Some(count) => count.to_string(),
            None => "no record count (the calendar cannot hold the period's dates)".to_string(),
        };
        return Err(WeatherError::Validation(format!(
            "EPW record count must be {} or {} for the data period {} (a complete \
             year: the water mains annual mean and monthly range and the ground \
             temperature derived from twelve monthly dry-bulb means need a complete \
             year), got {}",
            expected(expected_standard),
            expected(expected_leap),
            data_period,
            record_count
        )));
    }
    let is_leap_year = count_matches(record_count, expected_leap);

    // EnergyPlus WeatherManager.cc:2816-2827: if WFAllowsLeapYears is false,
    // Feb 29 data is discarded and February is treated as a 28-day month.
    if is_leap_year && !wf_allows_leap_years {
        if expected_standard.is_none() {
            return Err(WeatherError::Validation(format!(
                "EPW file declares Leap Year Observed = No but its data period {} \
                 cannot exist without the leap day its record count carries",
                data_period
            )));
        };
        warn!(
            "EPW header declares Leap Year Observed = No, but file contains {} rows. Discarding Feb 29 data.",
            EXPECTED_RECORDS_LEAP * records_per_hour as usize
        );
        // Retain only the rows that are NOT Feb 29, column by column.
        let keep: Vec<bool> = record_stamps
            .iter()
            .map(|stamp| !stamp.is_feb29())
            .collect();
        retain_rows(&mut dry_bulb_c, &keep);
        retain_rows(&mut dew_point_c, &keep);
        retain_rows(&mut rel_humidity_pct, &keep);
        retain_rows(&mut pressure_kpa, &keep);
        retain_rows(&mut ghi_w_m2, &keep);
        retain_rows(&mut dni_w_m2, &keep);
        retain_rows(&mut dhi_w_m2, &keep);
        retain_rows(&mut wind_speed_m_s, &keep);
        retain_rows(&mut wind_dir_deg, &keep);
        retain_rows(&mut opaque_sky_cover, &keep);
        retain_rows(&mut horizontal_infrared_w_m2, &keep);
        retain_rows(&mut sky_temp_c, &keep);
        retain_rows(&mut liquid_precip_m, &keep);
        retain_rows(&mut record_stamps, &keep);
    }

    let is_leap_year = count_matches(dry_bulb_c.len(), expected_leap);

    // A leap-year file that claims leap observation must actually carry a
    // Feb 29 record; an 8784-record file without leap observation cannot
    // exist because the strip loop above removed Feb 29 when the header
    // said No.
    if count_matches(dry_bulb_c.len(), expected_leap) && wf_allows_leap_years {
        let has_feb29 = record_stamps.iter().any(RecordStamp::is_feb29);
        if !has_feb29 {
            return Err(WeatherError::Validation(
                "EPW file has 8784 records with leap year observed=true \
                 but no Feb 29 record"
                    .to_string(),
            ));
        }
    }

    // Apply the parsed flag to the weather meta so downstream consumers
    // (observer, validation tooling) can flag mismatches.
    meta.wf_allows_leap_years = wf_allows_leap_years;

    // Resolve monthly ground temperatures: prefer EPW header data, fall back to DOE-2 model.
    // The fallback consumes one value per source hour, whatever the file's
    // interval: a held (sub-hourly) file repeats each hourly record, and the
    // model must not move because of the hold.
    let monthly_ground_temps = match epw_ground_temps {
        Some(gt) => gt,
        None => {
            let mut hourly_dry_bulb: Vec<f64> = Vec::with_capacity(dry_bulb_c.len());
            let mut previous: Option<RecordStamp> = None;
            for (dry_bulb, stamp) in dry_bulb_c.iter().zip(&record_stamps) {
                let key = (stamp.date(), stamp.hour);
                if previous
                    .as_ref()
                    .is_none_or(|prev| (prev.date(), prev.hour) != key)
                {
                    hourly_dry_bulb.push(*dry_bulb);
                    previous = Some(*stamp);
                }
            }
            doe2_ground_temp_monthly(&hourly_dry_bulb, is_leap_year, 1)?
        }
    };

    let mut ground_temp_c = Vec::with_capacity(record_stamps.len());
    for stamp in &record_stamps {
        ground_temp_c.push(interpolate_ground_temp_c(
            &monthly_ground_temps,
            u32::from(stamp.month),
            u32::from(stamp.day),
            u32::from(stamp.hour),
            is_leap_year,
        )?);
    }

    Ok(WeatherTimeSeries {
        meta,
        design_conditions,
        stamps: record_stamps,
        dry_bulb_c,
        dew_point_c,
        rel_humidity_pct,
        pressure_kpa,
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        wind_speed_m_s,
        wind_dir_deg,
        opaque_sky_cover,
        horizontal_infrared_w_m2,
        sky_temp_c,
        ground_temp_c,
        liquid_precip_m,
        surface_albedo: None,
    })
}

fn parse_location_header(line: &str) -> Result<WeatherMeta, WeatherError> {
    let fields: Vec<&str> = line.split(',').collect();
    if fields.len() < LOCATION_MIN_FIELDS {
        return Err(WeatherError::Parse(format!(
            "location header must contain at least {LOCATION_MIN_FIELDS} fields"
        )));
    }
    if fields[0].trim() != "LOCATION" {
        return Err(WeatherError::Parse(
            "first EPW line must start with LOCATION".to_string(),
        ));
    }

    let location = fields[1].trim().to_string();
    let latitude = parse_f64_field(fields[6], "location latitude")?;
    crate::weather::validate_latitude_deg(latitude, "location latitude")?;
    let longitude = parse_f64_field(fields[7], "location longitude")?;
    crate::weather::validate_longitude_deg(longitude, "location longitude")?;
    let timezone_offset_h = parse_f64_field(fields[8], "location timezone")?;
    crate::weather::validate_timezone_offset_h(timezone_offset_h, "location timezone")?;
    let elevation_m = parse_f64_field(fields[9], "location elevation")?;
    let station_wmo = Some(fields[5].trim())
        .filter(|wmo| !wmo.is_empty())
        .map(str::to_string);

    Ok(WeatherMeta {
        location,
        latitude,
        longitude,
        timezone_offset_h,
        elevation_m,
        wf_allows_leap_years: true,
        source_step_secs: 3600,
        // EPW uses hour-ending convention: a record stamped "12" covers
        // 11:00-12:00, and sub-hourly closing minutes 1..=59 fall inside
        // hour - 1.
        record_label: RecordLabel::IntervalEnd,
        stamp_convention: StampConvention::EpwClosingMinute,
        // The full parse writes the header's own DATA PERIODS; the
        // header-only read assumes the format's complete year.
        data_period: crate::weather::DataPeriod::complete_year(),
        has_embedded_location: true,
        station_wmo,
        dst_dates: WeatherDstDates::Absent,
        pressure_source: PressureSource::Explicit,
        timezone_source: crate::WeatherTimezoneSource::Explicit,
    })
}

/// Reads an EPW file's header metadata with no data row read: the same
/// LOCATION header the full parser builds its metadata from, for a caller
/// that needs only the site's location (the fleet's alignment pre-pass).
/// The row-derived fields the header does not carry are the format's
/// hourly defaults; the site-location resolution reads none of them.
pub(crate) fn read_meta(path: &Path) -> Result<WeatherMeta, WeatherError> {
    let first_line = read_first_line(path)?;
    parse_location_header(&first_line)
}

/// The EPW LOCATION header's metadata, read from the header line itself:
/// the content twin of [`read_meta`] for an in-memory weather input.
pub(crate) fn read_meta_str(first_line: &str) -> Result<WeatherMeta, WeatherError> {
    parse_location_header(first_line)
}

/// Reads the file's first line, the only IO a header-only metadata read
/// performs.
pub(crate) fn read_first_line(path: &Path) -> Result<String, WeatherError> {
    let file = fs::File::open(path).map_err(|source| WeatherError::Io {
        path: path.display().to_string(),
        source,
    })?;
    std::io::BufRead::lines(std::io::BufReader::new(file))
        .next()
        .transpose()
        .map_err(|source| WeatherError::Io {
            path: path.display().to_string(),
            source,
        })?
        .ok_or_else(|| WeatherError::Parse("empty weather file".to_string()))
}

/// Parse the EPW HOLIDAYS/DAYLIGHT SAVINGS header (line 5).
///
/// Returns field A1 (`Leap Year Observed`) and the daylight saving window
/// fields A2 and A3 declare. A1 controls whether Feb 29 weather data should be
/// honoured: EnergyPlus stores it in `WFAllowsLeapYears`
/// (WeatherManager.cc:7889) and uses it to gate Feb 29 processing at
/// WeatherManager.cc:2816-2827. EPW Data Dictionary values for A1 are "Yes"
/// or "No".
///
/// The A2/A3 window is numeric `month/day` in the common case; a named rule
/// (for example `2nd Sunday in March`) is kept as [`WeatherDstDates::Unsupported`]
/// rather than rejected here, so a run whose HPXML declares its own dates is
/// unaffected. A pair that looks numeric but does not form a valid calendar
/// window fails closed, since it names no window HARES could apply.
///
/// # Errors
///
/// [`WeatherError::Parse`] when the header is malformed, A1 is unrecognised,
/// or a numeric A2/A3 pair is not a valid calendar window.
fn parse_holidays_daylight_header(line: &str) -> Result<(bool, WeatherDstDates), WeatherError> {
    let mut fields = line.split(',');
    let header_name = fields
        .next()
        .ok_or_else(|| WeatherError::Parse("empty HOLIDAYS/DAYLIGHT SAVINGS header".to_string()))?;
    if header_name.trim() != "HOLIDAYS/DAYLIGHT SAVINGS" {
        return Err(WeatherError::Parse(format!(
            "expected HOLIDAYS/DAYLIGHT SAVINGS header, got `{header_name}`"
        )));
    }
    let a1 = fields.next().ok_or_else(|| {
        WeatherError::Parse(
            "HOLIDAYS/DAYLIGHT SAVINGS header missing field A1 (Leap Year Observed)".to_string(),
        )
    })?;
    let wf_allows_leap_years = match a1.trim() {
        "Yes" => true,
        "No" => false,
        unrecognised => {
            return Err(WeatherError::Parse(format!(
                "HOLIDAYS/DAYLIGHT SAVINGS field A1 must be 'Yes' or 'No', got `{unrecognised}`"
            )));
        }
    };
    // Fields A2 and A3 are the daylight saving start and end. A header that
    // stops after A1, or carries `0` for both, declares no daylight saving.
    let dst_start = fields.next().unwrap_or("").trim();
    let dst_end = fields.next().unwrap_or("").trim();
    Ok((
        wf_allows_leap_years,
        parse_epw_dst_dates(dst_start, dst_end)?,
    ))
}

/// Resolve the EPW HOLIDAYS/DAYLIGHT SAVINGS A2/A3 fields to a typed window.
///
/// An absent header tail or `0,0` is [`WeatherDstDates::Absent`]. A numeric
/// `month/day` pair is validated against the non-leap calendar and returned as
/// [`WeatherDstDates::Fixed`]; a pair that does not form a valid window fails
/// closed. Any non-numeric form (a named rule such as `2nd Sunday in March`, or
/// a malformed pair) is kept as text in [`WeatherDstDates::Unsupported`].
fn parse_epw_dst_dates(start: &str, end: &str) -> Result<WeatherDstDates, WeatherError> {
    let is_absent = |raw: &str| raw.is_empty() || raw == "0";
    if is_absent(start) && is_absent(end) {
        return Ok(WeatherDstDates::Absent);
    }
    let is_numeric_month_day = |raw: &str| {
        raw.split_once('/').is_some_and(|(month, day)| {
            month.trim().parse::<f64>().is_ok() && day.trim().parse::<f64>().is_ok()
        })
    };
    if !is_numeric_month_day(start) || !is_numeric_month_day(end) {
        return Ok(WeatherDstDates::Unsupported(format!("{start}, {end}")));
    }
    let parse_month_day = |raw: &str, field: &str| -> Result<(u8, u8), WeatherError> {
        let (month, day) = raw.split_once('/').ok_or_else(|| {
            WeatherError::Parse(format!(
                "HOLIDAYS/DAYLIGHT SAVINGS daylight saving {field} `{raw}` is not a month/day date"
            ))
        })?;
        let month = month.trim().parse::<u8>().map_err(|_| {
            WeatherError::Parse(format!(
                "HOLIDAYS/DAYLIGHT SAVINGS daylight saving {field} month `{}` is not a number",
                month.trim()
            ))
        })?;
        let day = day.trim().parse::<u8>().map_err(|_| {
            WeatherError::Parse(format!(
                "HOLIDAYS/DAYLIGHT SAVINGS daylight saving {field} day `{}` is not a number",
                day.trim()
            ))
        })?;
        Ok((month, day))
    };
    let (begin_month, begin_day) = parse_month_day(start, "start")?;
    let (end_month, end_day) = parse_month_day(end, "end")?;
    let window = DstWindow::new(begin_month, begin_day, end_month, end_day).map_err(|reason| {
        WeatherError::Parse(format!(
            "HOLIDAYS/DAYLIGHT SAVINGS daylight saving dates `{start}`, `{end}` are not a valid \
             calendar window: {reason}"
        ))
    })?;
    Ok(WeatherDstDates::Fixed(window))
}

/// Parse the EPW DATA PERIODS header (line 8): the records per hour and
/// the data period the header declares (the start and end day/month of
/// the single data period).
///
/// The header's fields: `DATA PERIODS,N,N1,S1,E1` where N is the number
/// of data periods, N1 the records per hour, S1 the start day/month and
/// E1 the end day/month, each day/month written ` D/ M`.
fn parse_data_period(line: &str) -> Result<(u32, DataPeriod), WeatherError> {
    let fields: Vec<&str> = line.split(',').collect();
    if fields.len() < DATA_PERIOD_MIN_FIELDS {
        return Err(WeatherError::Parse(
            "invalid DATA PERIODS header; expected at least 3 fields".to_string(),
        ));
    }
    if fields[0].trim() != "DATA PERIODS" {
        return Err(WeatherError::Parse(
            "header line 8 must be DATA PERIODS".to_string(),
        ));
    }

    let records_per_hour = parse_u32_field(fields[2], "records per hour")?;
    // A held weather file (the Python adapter's OCHRE hold) writes N records
    // per hour for N dividing 60: each hourly record held over the steps of
    // its hour. The reader walks the records in order at the file's interval.
    if records_per_hour == 0 || 60 % records_per_hour != 0 {
        return Err(WeatherError::Validation(format!(
            "EPW records per hour must divide 60 (one record per hour up to one per minute), got {records_per_hour}"
        )));
    }

    let parse_day_month = |raw: &str, name: &str| -> Result<(u32, u32), WeatherError> {
        let text = raw.trim();
        let (month, day) = text.split_once('/').ok_or_else(|| {
            WeatherError::Parse(format!(
                "DATA PERIODS {name} must be month/day (e.g. 12/31), got `{text}`"
            ))
        })?;
        // Both numeric is month/day, the rule EnergyPlus's date-token
        // reader applies ("if both numeric, mon / day", General.cc
        // DetermineDateTokens); a month may also be spelled out.
        let month = month.trim().parse::<u32>().map_err(|_| {
            WeatherError::Parse(format!(
                "DATA PERIODS {name} month is not a number: `{month}`"
            ))
        })?;
        let day = day.trim().parse::<u32>().map_err(|_| {
            WeatherError::Parse(format!("DATA PERIODS {name} day is not a number: `{day}`"))
        })?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return Err(WeatherError::Parse(format!(
                "DATA PERIODS {name} must be a month in 1..=12 and a day in 1..=31, got \
                 `{text}`"
            )));
        }
        // The pair must be a date the calendar can hold: the month-day is
        // validated against a leap-year February (the most permissive
        // calendar, the header carrying no year), so 4/31 and 2/30 are
        // header errors naming the field and the pair while 2/29 stays a
        // leap-year possibility the count check resolves per calendar.
        if NaiveDate::from_ymd_opt(2000, month, day).is_none() {
            return Err(WeatherError::Parse(format!(
                "DATA PERIODS {name} `{text}` is not a date the calendar has: the \
                 month does not carry that day"
            )));
        }
        Ok((month, day))
    };

    let (start_month, start_day) = match fields.len() {
        len if len >= 7 => parse_day_month(fields[5], "start day/month")?,
        _ => (1, 1),
    };
    let (end_month, end_day) = match fields.len() {
        len if len >= 7 => parse_day_month(fields[6], "end day/month")?,
        _ => (31, 12),
    };

    let period = DataPeriod {
        start_month,
        start_day,
        end_month,
        end_day,
    };
    Ok((records_per_hour, period))
}

/// The inclusive day count of a data period within one calendar year:
/// `leap_year` selects February's length (the period's day span differs
/// only when it crosses February). `None` when the period names a date
/// the calendar does not contain (a non-leap February 29 among them) or
/// the end precedes the start: the record-count check then reports the
/// period against the calendar that can hold it, and never expects an
/// absent date.
fn data_period_day_count(period: DataPeriod, leap_year: bool) -> Option<usize> {
    let reference: i32 = if leap_year { 2000 } else { 2001 };
    let start = NaiveDate::from_ymd_opt(reference, period.start_month, period.start_day)?;
    let end = NaiveDate::from_ymd_opt(reference, period.end_month, period.end_day)?;
    usize::try_from((end - start).num_days() + 1).ok()
}

/// Parses the monthly ground temperatures from the GROUND TEMPERATURES header line.
///
/// Returns `None` when the header is absent, has no valid depth entries, or any
/// monthly value fails to parse — signalling that the caller should use the
/// DOE-2 sinusoidal fallback instead.
///
/// Selects the depth entry closest to 0.5 m per EPW Data Dictionary v9.6 §3
/// (GROUND TEMPERATURES field): 0.5 m is the reference depth for surface
/// boundary conditions used by GroundTemperatures:Surface.
fn parse_ground_temperatures(line: &str) -> Option<[f64; 12]> {
    const TARGET_DEPTH_M: f64 = 0.5;

    let fields: Vec<&str> = line.split(',').collect();
    if fields.is_empty() || fields[0].trim() != "GROUND TEMPERATURES" || fields.len() < 2 {
        return None;
    }

    let num_depths = fields[1].trim().parse::<usize>().ok()?;
    if num_depths == 0 {
        return None;
    }

    let mut best_dist = f64::INFINITY;
    let mut best_monthly: Option<[f64; 12]> = None;

    for depth_index in 0..num_depths {
        let base = 2 + depth_index * 16;
        if fields.len() < base + 16 {
            continue;
        }

        let Some(depth_m) = parse_trimmed_f64(fields[base]) else {
            continue;
        };

        // Select the entry whose depth is closest to 0.5 m.
        let dist = (depth_m - TARGET_DEPTH_M).abs();

        let monthly_slice = &fields[(base + 4)..(base + 16)];
        let mut monthly = [f64::NAN; 12];
        let mut valid = true;
        for (i, value) in monthly_slice.iter().enumerate() {
            match value.trim().parse::<f64>() {
                Ok(v) if v.is_finite() => monthly[i] = v,
                _ => {
                    valid = false;
                    break;
                }
            }
        }

        if !valid {
            // A malformed monthly value makes this depth entry unusable.
            // Continue searching other depth entries — don't silently substitute.
            continue;
        }

        // All 12 values parsed successfully. Check if this is the best depth match.
        if dist < best_dist {
            best_dist = dist;
            best_monthly = Some(monthly);
        }
    }

    best_monthly
}

/// DOE-2/OCHRE model constants for monthly ground-temperature fallback.
/// Hours in a standard (non-leap) year [h/year]. Alias of [`hares_physics::constants::HOURS_PER_YEAR`].
const DOE2_GROUND_HOURS_PER_YEAR: f64 = HOURS_PER_YEAR;
/// Days in a standard year used in the phase-angle formula [days].
const DOE2_GROUND_DAYS_PER_YEAR: f64 = 365.0;
/// Soil thermal diffusivity [m²/hr] for the DOE-2 GTEMP correlation.
///
/// OEM DOE-2 default for average soil: 0.025 ft²/hr. Converted to SI
/// via NIST exact factor 1 ft² = 0.09290304 m²: 0.025 × 0.09290304 = 0.002_322_576.
/// Cross-validated against OCHRE `vendors/OCHRE/ochre/utils/schedule.py:248`
/// which computes `beta = sqrt(π/(8760×0.025)) × 10` in imperial units (10 ft depth);
/// HARES β matches OCHRE β via `sqrt(π/(8760×0.002_322_576)) × 3.048` ≈ 1.198.
const DOE2_GROUND_DIFFUSIVITY: f64 = 0.002_322_576;
/// Reference depth [m] for the DOE-2 GTEMP ground-temperature correlation.
///
/// DOE-2 GTEMP subroutine uses 10 ft (3.048 m) — verified against OCHRE
/// `vendors/OCHRE/ochre/utils/schedule.py:248` —
/// `beta = (np.pi / (8760 * 0.025)) ** 0.5 * 10`.
const DOE2_GROUND_REFERENCE_DEPTH_M: f64 = 3.048;
/// Phase offset [rad] aligning the ground-temperature sinusoid to peak in late summer.
const DOE2_GROUND_PHASE_OFFSET_RAD: f64 = 0.6;

/// DOE-2/OCHRE mid-month day-of-year values used for monthly ground temperature.
/// Index 0 = January, index 11 = December.
const DOE2_MID_MONTH_DAYS: [f64; 12] = [
    15.0, 46.0, 74.0, 95.0, 135.0, 166.0, 196.0, 227.0, 258.0, 288.0, 319.0, 349.0,
];

pub fn monthly_day_counts(is_leap_year: bool) -> [usize; 12] {
    if is_leap_year {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    }
}

pub(crate) fn monthly_average_dry_bulb(
    dry_bulb_c: &[f64],
    is_leap_year: bool,
    records_per_hour: usize,
) -> Option<[f64; 12]> {
    let day_counts = monthly_day_counts(is_leap_year);
    let year_records = day_counts.iter().sum::<usize>() * 24 * records_per_hour;
    if dry_bulb_c.len() != year_records {
        return None;
    }

    let mut monthly = [0.0_f64; 12];
    let mut offset = 0usize;
    for (month_idx, day_count) in day_counts.iter().enumerate() {
        let records = day_count * 24 * records_per_hour;
        let month_slice = &dry_bulb_c[offset..offset + records];
        let sum = month_slice.iter().sum::<f64>();
        monthly[month_idx] = sum / records as f64;
        offset += records;
    }

    Some(monthly)
}

/// Compute monthly ground temperatures using the DOE-2 damped correlation:
///
/// `T_ground(day) = T_avg - ΔT_monthly * gm * cos(2π day / 365 - 0.6 - atan(z))`
///
/// Parameters are derived from the hourly dry-bulb temperature series:
/// - `T_avg` = annual mean of monthly average dry-bulb
/// - `ΔT_monthly` = `(max(monthly_avg) - min(monthly_avg)) / 2`
/// - `gm`, `z` from DOE-2 GTEMP damping terms (`beta`, `x`, `y`)
///
/// Returns a 12-element array of mid-month ground temperatures [°C],
/// or an error if the dry-bulb series is empty.
pub(crate) fn doe2_ground_temp_monthly(
    dry_bulb_c: &[f64],
    is_leap_year: bool,
    records_per_hour: usize,
) -> Result<[f64; 12], WeatherError> {
    if dry_bulb_c.is_empty() {
        return Err(WeatherError::Parse(
            "cannot compute DOE-2 ground temperature from empty dry-bulb series".to_string(),
        ));
    }

    let monthly_avg = monthly_average_dry_bulb(dry_bulb_c, is_leap_year, records_per_hour)
        .unwrap_or_else(|| {
            let annual_avg = dry_bulb_c.iter().sum::<f64>() / dry_bulb_c.len() as f64;
            [annual_avg; 12]
        });
    Ok(doe2_ground_temp_from_monthly_avg(&monthly_avg))
}

/// Compute DOE-2 ground temperatures from pre-computed monthly averages.
///
/// Core formula shared by EPW and PSM3 parsers. Accepts the 12-element
/// monthly mean dry-bulb array directly, avoiding any assumption about
/// the temporal resolution of the source data.
#[must_use]
pub(crate) fn doe2_ground_temp_from_monthly_avg(monthly_avg: &[f64; 12]) -> [f64; 12] {
    let t_avg = monthly_avg.iter().sum::<f64>() / 12.0;
    let t_min = monthly_avg.iter().copied().fold(f64::INFINITY, f64::min);
    let t_max = monthly_avg
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let dt_monthly = (t_max - t_min) / 2.0;

    let beta = (std::f64::consts::PI / (DOE2_GROUND_HOURS_PER_YEAR * DOE2_GROUND_DIFFUSIVITY))
        .sqrt()
        * DOE2_GROUND_REFERENCE_DEPTH_M;
    let x = libm::exp(-beta);
    let cos_beta = libm::cos(beta);
    let sin_beta = libm::sin(beta);
    let y = (x * x - 2.0 * x * cos_beta + 1.0) / (2.0 * beta * beta);
    let gm = y.sqrt();
    let z = (1.0 - x * (cos_beta + sin_beta)) / (1.0 - x * (cos_beta - sin_beta));
    let phase = DOE2_GROUND_PHASE_OFFSET_RAD + libm::atan(z);

    let mut result = [0.0_f64; 12];
    for (i, &day) in DOE2_MID_MONTH_DAYS.iter().enumerate() {
        let argument = 2.0 * std::f64::consts::PI / DOE2_GROUND_DAYS_PER_YEAR * day - phase;
        result[i] = t_avg - dt_monthly * gm * libm::cos(argument);
    }

    // Observer capture: record the DOE-2 fallback configuration and resulting
    // seasonal amplitude for diagnostic analysis.
    #[cfg(feature = "observe")]
    {
        let result_min = result.iter().copied().fold(f64::INFINITY, f64::min);
        let result_max = result.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let ground_pp = result_max - result_min;
        tracing::debug!(
            target: "observe",
            doe2_fallback_depth_m = DOE2_GROUND_REFERENCE_DEPTH_M,
            doe2_beta = beta,
            doe2_ground_peak_to_peak_c = ground_pp,
        );
    }

    result
}

/// Minimum infrared threshold [W/m²] below which we fall back to empirical models.
/// Values below 50 W/m² are physically implausible for atmospheric downwelling
/// longwave radiation and indicate missing or placeholder data.
const INFRARED_FALLBACK_THRESHOLD: f64 = 50.0;

/// Maximum physically plausible horizontal infrared radiation intensity [W/m²],
/// shared by the EPW and ResStock CSV parsers.
pub(crate) const MAX_HORIZONTAL_INFRARED_W_M2: f64 = 700.0;

/// Sky emissivity model selection.
///
/// EnergyPlus exposes all four models as user-selectable options via the
/// `WeatherProperty:SkyTemperature` input object with default `ClarkAllen`.
/// HARES mirrors this enum so that the clear-sky emissivity formula can be
/// selected independently of the IR-vs-model cascade.
///
/// Cite: EnergyPlus WeatherManager.cc:121–130 (SkyTempModel enum), 3191–3217
/// (CalcSkyEmissivity), 6699–6892 (WeatherProperty:SkyTemperature parsing).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SkyTempModel {
    /// Clark & Allen (1978) — EnergyPlus default.
    /// ε_clear = 0.787 + 0.764 × ln(T_dp_K / 273.15)
    #[default]
    ClarkAllen,
    /// Berdahl-Martin (1984) recalibrated coefficients per Li, Jiang & Coimbra (2017).
    /// ε_clear = 0.758 + 0.521 × (T_dp_C / 100) + 0.625 × (T_dp_C / 100)²
    BerdahlMartin,
    /// Brunt (1932) — uses dry-bulb saturation × RH/100 for vapor pressure.
    /// ε_clear = 0.618 + 0.056 × sqrt(P_wv_hPa)
    Brunt,
    /// Idso (1981) — uses dry-bulb saturation × RH/100 for vapor pressure.
    /// ε_clear = 0.685 + 3.2e-5 × P_wv_hPa × exp(1699 / T_db_K)
    Idso,
}

/// Compute sky temperature from horizontal infrared radiation (OCHRE method).
///
/// Model selection cascade:
/// 1. Stefan-Boltzmann inversion when IR >= 50 W/m² (direct measurement).
/// 2. Selected clear-sky emissivity model + Walton cloud correction when
///    opaque sky cover > 0.
/// 3. Selected clear-sky emissivity model (no cloud correction) as fallback.
///
/// Recompute sky temperature from the (possibly interpolated) weather inputs.
///
/// Called both during EPW parsing and after resampling so that T_sky stays
/// consistent with its non-linear inputs.  Directly interpolating T_sky
/// violates the chain rule — EnergyPlus WeatherManager.cc:3113 recomputes
/// after interpolating all input fields, and so must we.
///
/// Cite: EnergyPlus WeatherManager.cc:3130–3217 (sky temperature dispatch +
/// CalcSkyEmissivity model selection).
pub fn compute_sky_temp_c(
    horizontal_infrared_w_m2: f64,
    dry_bulb_c: f64,
    dew_point_c: f64,
    rel_humidity_pct: f64,
    opaque_sky_cover: f64,
    model: SkyTempModel,
) -> f64 {
    if horizontal_infrared_w_m2 >= INFRARED_FALLBACK_THRESHOLD {
        // Stefan-Boltzmann inversion — model-independent (direct measurement).
        let t_sky_k = libm::pow(horizontal_infrared_w_m2 / STEFAN_BOLTZMANN, 0.25);
        t_sky_k - KELVIN_OFFSET_C
    } else {
        let eps_clear = match model {
            SkyTempModel::ClarkAllen => clark_allen_sky_emissivity(dew_point_c),
            SkyTempModel::BerdahlMartin => berdahl_martin_sky_emissivity(dew_point_c),
            SkyTempModel::Brunt => brunt_sky_emissivity(dry_bulb_c, rel_humidity_pct),
            SkyTempModel::Idso => idso_sky_emissivity(dry_bulb_c, rel_humidity_pct),
        };
        if opaque_sky_cover > 0.0 {
            let eps_sky = walton_cloud_correction(eps_clear, opaque_sky_cover);
            sky_temp_from_emissivity(dry_bulb_c, eps_sky)
        } else {
            sky_temp_from_emissivity(dry_bulb_c, eps_clear)
        }
    }
}

/// Clark & Allen (1978) clear-sky emissivity from dew point temperature.
///
/// ε_clear = 0.787 + 0.764 × ln(T_dp_K / 273.15)
///
/// EnergyPlus applies `min(DryBulb, DewPoint)` in the numerator; HARES
/// uses dew point directly since the EPW parser already validates
/// dew_point_c <= dry_bulb_c.
///
/// Cite: Clark, G. and Allen, C. (1978), "The Estimation of Atmospheric
/// Radiation for Clear and Cloudy Skies", Proc. 2nd National Passive Solar
/// Conference (AS/ISES), pp. 675-678.
/// Cite: EnergyPlus WeatherManager.cc:3214 (CalcSkyEmissivity, ClarkAllen case).
#[must_use]
pub fn clark_allen_sky_emissivity(dew_point_c: f64) -> f64 {
    let dew_point_k = dew_point_c + KELVIN_OFFSET_C;
    0.787 + 0.764 * libm::log(dew_point_k / KELVIN_OFFSET_C)
}

/// Clark & Allen (1978) sky temperature from dry bulb and dew point.
///
/// Convenience wrapper: computes ε_clear via [`clark_allen_sky_emissivity`]
/// then converts to sky temperature via [`sky_temp_from_emissivity`].
///
/// T_sky = T_db_K × ε_clear^0.25 − 273.15
///
/// Cite: Clark, G. and Allen, C. (1978), "The Estimation of Atmospheric
/// Radiation for Clear and Cloudy Skies", Proc. 2nd National Passive Solar
/// Conference (AS/ISES), pp. 675-678.
// Read only by this crate's test modules (epw.rs, tmy3.rs, psm3.rs,
// resstock_csv.rs) for direct Clark-Allen comparison against the
// compute_sky_temp_c cascade; compiled only for tests.
#[cfg(test)]
#[must_use]
pub(crate) fn clark_allen_sky_temp_c(dry_bulb_c: f64, dew_point_c: f64) -> f64 {
    let emissivity = clark_allen_sky_emissivity(dew_point_c);
    sky_temp_from_emissivity(dry_bulb_c, emissivity)
}

/// Berdahl-Martin clear-sky emissivity from dew point temperature.
///
/// ε_clear = 0.758 + 0.521 × (T_dp_C / 100) + 0.625 × (T_dp_C / 100)²
///
/// The quadratic functional form was introduced by Martin & Berdahl (1984),
/// "Characteristics of Infrared Sky Radiation in the United States," Solar Energy
/// 33(3/4):321-336. The original companion paper Berdahl & Martin (1984) Solar
/// Energy 32(5):663-664 used a linear approximation with coefficients
/// 0.711 / 0.56 / 0.73.
///
/// The coefficient values 0.758 / 0.521 / 0.625 are the recalibrated set from
/// Li, M., Jiang, Y. & Coimbra, C.F.M. (2017), "On the determination of
/// atmospheric longwave irradiance under all-sky conditions," Solar Energy
/// 144:40-48. This recalibrated form is used by EnergyPlus under the
/// "Martin & Berdahl" model label (EnergyPlus Engineering Reference,
/// Sky Radiation Modeling section).
#[must_use]
pub fn berdahl_martin_sky_emissivity(t_dp_c: f64) -> f64 {
    let x = t_dp_c / 100.0;
    0.758 + 0.521 * x + 0.625 * x * x
}

/// Brunt (1932) clear-sky emissivity from dry-bulb temperature and
/// relative humidity.
///
/// ε_clear = 0.618 + 0.056 × sqrt(P_wv_hPa)
///
/// Water vapor partial pressure is computed via the EnergyPlus method:
/// saturation pressure at dry-bulb temperature × (RH / 100), i.e.
/// actual vapor pressure using T_db as the saturation reference.
///
/// Cite: Brunt, D. (1932), "Notes on radiation in the atmosphere",
/// Q.J.R. Meteorol. Soc., 58, 389-420.
/// Cite: EnergyPlus WeatherManager.cc:3204–3206 (CalcSkyEmissivity, Brunt case).
#[must_use]
pub(crate) fn brunt_sky_emissivity(t_db_c: f64, rel_humidity_pct: f64) -> f64 {
    let p_wv_hpa = magnus_saturation_pressure_hpa(t_db_c) * (rel_humidity_pct / 100.0);
    0.618 + 0.056 * p_wv_hpa.sqrt()
}

/// Idso (1981) clear-sky emissivity from dry-bulb temperature and
/// relative humidity.
///
/// ε_clear = 0.685 + 3.2e-5 × P_wv_hPa × exp(1699 / T_db_K)
///
/// Water vapor partial pressure is computed via the EnergyPlus method:
/// saturation pressure at dry-bulb temperature × (RH / 100).
/// The coefficient 3.2e-5 is calibrated for water vapour pressure in hPa
/// (matching EnergyPlus). Do not convert to Pa before applying.
///
/// Cite: Idso, S.B. (1981), "A set of equations for full spectrum and 8- to
/// 14-μm and 10.5- to 12.5-μm thermal radiation from cloudless skies",
/// Water Resources Research, 17(2), 295-304.
/// Cite: EnergyPlus WeatherManager.cc:3207–3209 (CalcSkyEmissivity, Idso case).
#[must_use]
pub(crate) fn idso_sky_emissivity(t_db_c: f64, rel_humidity_pct: f64) -> f64 {
    let p_wv_hpa = magnus_saturation_pressure_hpa(t_db_c) * (rel_humidity_pct / 100.0);
    let t_db_k = t_db_c + KELVIN_OFFSET_C;
    0.685 + 3.2e-5 * p_wv_hpa * libm::exp(1699.0 / t_db_k)
}

/// Walton (1983) cloud cover correction applied to clear-sky emissivity.
///
/// ε_sky = ε_clear × (1 + 0.0224×N - 0.0035×N² + 0.00028×N³)
///
/// Where N = opaque sky cover in tenths [0, 10].
///
/// Cite: Walton, G.N. (1983), "Thermal Analysis Research Program Reference
/// Manual", NBSIR 83-2655.
#[must_use]
pub(crate) fn walton_cloud_correction(epsilon_clear: f64, opaque_sky_cover: f64) -> f64 {
    let n = opaque_sky_cover.clamp(0.0, 10.0);
    (epsilon_clear * (1.0 + 0.0224 * n - 0.0035 * n * n + 0.00028 * n * n * n)).clamp(0.0, 1.0)
}

/// Convert sky emissivity and dry bulb temperature to sky temperature.
///
/// T_sky = T_db_K × ε_sky^0.25 - 273.15
#[must_use]
pub fn sky_temp_from_emissivity(t_db_c: f64, epsilon: f64) -> f64 {
    let t_db_k = t_db_c + KELVIN_OFFSET_C;
    t_db_k * libm::pow(epsilon, 0.25) - KELVIN_OFFSET_C
}

/// Magnus formula saturation pressure at temperature `t_c` [deg C].
/// Returns pressure in hPa (hectopascals / millibars).
#[must_use]
fn magnus_saturation_pressure_hpa(t_c: f64) -> f64 {
    6.1078 * libm::exp(17.27 * t_c / (t_c + 237.3))
}

/// Days before the first of each month (0-based) in a non-leap year: the
/// day-of-year of `(month, day)` is the month's offset plus `day`.
const MONTH_START_DAY_NON_LEAP: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
/// The leap-year twin of [`MONTH_START_DAY_NON_LEAP`].
const MONTH_START_DAY_LEAP: [u32; 12] = [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335];
/// The number of days each month has, non-leap.
const MONTH_LENGTH_NON_LEAP: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
/// The leap-year twin of [`MONTH_LENGTH_NON_LEAP`].
const MONTH_LENGTH_LEAP: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
/// Derive the mid-month (day 15) anchor day-of-year for each month from its
/// 0-based month-start offset table so the two tables cannot drift.
const fn mid_month_anchors(month_starts: &[u32; 12]) -> [f64; 12] {
    let mut anchors = [0.0; 12];
    let mut i = 0;
    while i < 12 {
        anchors[i] = (month_starts[i] + 15) as f64;
        i += 1;
    }
    anchors
}

/// The mid-month (day 15) anchor day-of-year for each month, non-leap.
pub(crate) const MID_MONTH_ANCHOR_NON_LEAP: [f64; 12] =
    mid_month_anchors(&MONTH_START_DAY_NON_LEAP);
/// The leap-year twin of [`MID_MONTH_ANCHOR_NON_LEAP`].
const MID_MONTH_ANCHOR_LEAP: [f64; 12] = mid_month_anchors(&MONTH_START_DAY_LEAP);

pub(crate) fn interpolate_ground_temp_c(
    monthly_ground_temps: &[f64; 12],
    month: u32,
    day: u32,
    hour: u32,
    is_leap_year: bool,
) -> Result<f64, WeatherError> {
    let year_days = if is_leap_year { 366.0 } else { 365.0 };
    let timestamp_day = f64::from(day_of_year(month, day, is_leap_year)?);
    // EPW uses hour-ending convention: hour 12 covers 11:00–12:00.
    // Place the PCHIP knot at the midpoint of the period (11:30 for hour 12)
    // to match OCHRE/pvlib's +30min offset convention.
    let hour_fraction = (f64::from(hour) - 0.5) / 24.0;
    let x = timestamp_day + hour_fraction;

    let anchors = if is_leap_year {
        MID_MONTH_ANCHOR_LEAP
    } else {
        MID_MONTH_ANCHOR_NON_LEAP
    };

    if x < anchors[0] {
        return Ok(linear_interp(
            anchors[11] - year_days,
            anchors[0],
            monthly_ground_temps[11],
            monthly_ground_temps[0],
            x,
        ));
    }

    if x >= anchors[11] {
        return Ok(linear_interp(
            anchors[11],
            anchors[0] + year_days,
            monthly_ground_temps[11],
            monthly_ground_temps[0],
            x,
        ));
    }

    for i in 0..11 {
        if x >= anchors[i] && x < anchors[i + 1] {
            return Ok(linear_interp(
                anchors[i],
                anchors[i + 1],
                monthly_ground_temps[i],
                monthly_ground_temps[i + 1],
                x,
            ));
        }
    }

    Err(WeatherError::Validation(
        "failed to interpolate ground temperature".to_string(),
    ))
}

fn linear_interp(x0: f64, x1: f64, y0: f64, y1: f64, x: f64) -> f64 {
    if (x1 - x0).abs() < f64::EPSILON {
        return y0;
    }
    y0 + (y1 - y0) * (x - x0) / (x1 - x0)
}

/// The day-of-year (1-based) of a calendar date on the leap or non-leap
/// calendar, from const month tables rather than a `NaiveDate` per call.
/// The error is identical to a rejected `NaiveDate::from_ymd_opt`: the
/// date does not exist on the selected calendar.
pub(crate) fn day_of_year(month: u32, day: u32, is_leap_year: bool) -> Result<u32, WeatherError> {
    let month_index = month.checked_sub(1).filter(|m| *m < 12);
    let (offsets, lengths) = if is_leap_year {
        (&MONTH_START_DAY_LEAP, &MONTH_LENGTH_LEAP)
    } else {
        (&MONTH_START_DAY_NON_LEAP, &MONTH_LENGTH_NON_LEAP)
    };
    match month_index {
        Some(index) if day >= 1 && day <= lengths[index as usize] => {
            Ok(offsets[index as usize] + day)
        }
        _ => Err(WeatherError::Validation(format!(
            "invalid calendar date for interpolation: month={month}, day={day}"
        ))),
    }
}

fn parse_i32(raw: &str, row: usize, name: &str) -> Result<i32, WeatherError> {
    raw.trim().parse::<i32>().map_err(|_| {
        WeatherError::Parse(format!(
            "row {row}: failed to parse `{name}` as integer: `{}`",
            raw.trim()
        ))
    })
}

fn parse_u32(raw: &str, row: usize, name: &str) -> Result<u32, WeatherError> {
    raw.trim().parse::<u32>().map_err(|_| {
        WeatherError::Parse(format!(
            "row {row}: failed to parse `{name}` as unsigned integer: `{}`",
            raw.trim()
        ))
    })
}

fn parse_f64(raw: &str, row: usize, name: &str) -> Result<f64, WeatherError> {
    parse_trimmed_f64(raw).ok_or_else(|| {
        WeatherError::Parse(format!(
            "row {row}: failed to parse `{name}` as a finite number: `{}`",
            raw.trim()
        ))
    })
}

fn parse_f64_field(raw: &str, name: &str) -> Result<f64, WeatherError> {
    parse_trimmed_f64(raw).ok_or_else(|| {
        WeatherError::Parse(format!(
            "failed to parse `{name}` as a finite number: `{}`",
            raw.trim()
        ))
    })
}

fn parse_u32_field(raw: &str, name: &str) -> Result<u32, WeatherError> {
    raw.trim().parse::<u32>().map_err(|_| {
        WeatherError::Parse(format!(
            "failed to parse `{name}` as integer: `{}`",
            raw.trim()
        ))
    })
}

/// Keeps only the rows `keep` marks true, in order: the leap-year
/// stripping applied column by column (the columns are parallel arrays
/// of equal length).
fn retain_rows<T>(column: &mut Vec<T>, keep: &[bool]) {
    debug_assert_eq!(column.len(), keep.len());
    let mut index = 0;
    column.retain(|_| {
        let keep_row = keep[index];
        index += 1;
        keep_row
    });
}

/// Parse the EPW design-conditions header (line 2) to extract outdoor
/// design dry-bulb temperatures [°C] for HVAC equipment sizing.
///
/// Extraction strategy (EPW Data Dictionary v9.6 §DESIGN CONDITIONS):
///
/// 1. **ASHRAE `Heating`/`Cooling` sections** (TMY3 EPW files). These contain
///    the ASHRAE HOF 2009 climatic design conditions:
///    - `Heating,N,{DB99.6},{...}` — field index 2 is the 99.6% heating
///      design dry-bulb.
///    - `Cooling,N,{MCWB},{DB0.4},{...}` — field index 3 is the 0.4% cooling
///      design dry-bulb.
///
/// 2. **`Extremes` section fallback** (older/non-TMY3 EPW files). The
///    `Extremes` section contains alternating extreme low/high values for
///    multiple weather parameters, not just dry-bulb. We collect all
///    parseable values in the low/high toggle, then take `min(lows)` and
///    `max(highs)`. This is an approximation — it works because dry-bulb
///    extremes typically bound other parameters — but can produce
///    conservative (oversized) results when non-dry-bulb values pollute
///    the min/max.
///
/// Returns `None` when neither Heating/Cooling nor Extremes sections
/// yield finite values (common for synthetic/test EPWs with a "0" summary).
fn parse_design_conditions(line: &str) -> Option<DesignConditions> {
    let fields: Vec<&str> = line.split(',').collect();
    if fields.is_empty() {
        return None;
    }

    // Try ASHRAE Heating/Cooling design conditions (TMY3 EPW).
    if let (Some(htg_db), Some(clg_db)) = (
        parse_heating_design_db(&fields),
        parse_cooling_design_db(&fields),
    ) {
        debug!(
            htg_c = htg_db,
            clg_c = clg_db,
            "design conditions from EPW Heating/Cooling sections"
        );
        return Some(DesignConditions {
            heating_design_db_c: htg_db,
            cooling_design_db_c: clg_db,
        });
    }

    // Fall back to the Extremes section when Heating/Cooling are absent.
    let extremes_idx = fields
        .iter()
        .position(|f| f.trim().eq_ignore_ascii_case("Extremes"))?;

    let mut heating_candidates: Vec<f64> = Vec::new();
    let mut cooling_candidates: Vec<f64> = Vec::new();
    let mut is_low = true;

    for raw in fields.iter().skip(extremes_idx + 1) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = trimmed.parse::<f64>() {
            if val.is_finite() {
                if is_low {
                    heating_candidates.push(val);
                } else {
                    cooling_candidates.push(val);
                }
            }
            is_low = !is_low;
        }
    }

    let heating_design_db_c = heating_candidates
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let cooling_design_db_c = cooling_candidates
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);

    if !heating_design_db_c.is_finite() || !cooling_design_db_c.is_finite() {
        return None;
    }

    debug!(
        htg_c = heating_design_db_c,
        clg_c = cooling_design_db_c,
        "design conditions from EPW Extremes section (Heating/Cooling sections not found)"
    );

    Some(DesignConditions {
        heating_design_db_c,
        cooling_design_db_c,
    })
}

/// Extract the 99.6% heating design dry-bulb [°C] from the EPW `Heating`
/// design-conditions section.
///
/// Format: `Heating,{N},{DB99.6},{...}`
/// DB99.6 is at field index 2 relative to the "Heating" token.
fn parse_heating_design_db(fields: &[&str]) -> Option<f64> {
    let idx = fields
        .iter()
        .position(|f| f.trim().eq_ignore_ascii_case("Heating"))?;
    let val = fields.get(idx + 2)?.trim().parse::<f64>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

/// Extract the 0.4% cooling design dry-bulb [°C] from the EPW `Cooling`
/// design-conditions section.
///
/// Format: `Cooling,{N},{MCWB},{DB0.4},{...}`
/// DB0.4 is at field index 3 relative to the "Cooling" token (the first
/// numeric field after N is the mean coincident wet-bulb, not dry-bulb).
fn parse_cooling_design_db(fields: &[&str]) -> Option<f64> {
    let idx = fields
        .iter()
        .position(|f| f.trim().eq_ignore_ascii_case("Cooling"))?;
    let val = fields.get(idx + 3)?.trim().parse::<f64>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    /// The EPW LOCATION header's sixth field is the station's WMO number.
    #[test]
    fn location_header_carries_the_station_wmo() {
        let meta = super::parse_location_header(
            "LOCATION,Denver Intl Ap,CO,USA,TMY3,725650,39.83,-104.65,-7.0,1650.0",
        )
        .expect("valid header");
        assert_eq!(meta.station_wmo.as_deref(), Some("725650"));
    }

    /// Out-of-range or non-finite coordinates in an EPW LOCATION header are
    /// rejected at parse time, while physical boundary coordinates succeed.
    #[test]
    fn location_header_validates_latitude_and_longitude_bounds() {
        for (lat, lon, expected_field) in [
            ("-200.0", "-104.65", "location latitude"),
            ("95.0", "-104.65", "location latitude"),
            ("NaN", "-104.65", "location latitude"),
            ("39.83", "-200.0", "location longitude"),
            ("39.83", "200.0", "location longitude"),
            ("39.83", "inf", "location longitude"),
        ] {
            let line = format!("LOCATION,Test,CO,USA,TMY3,725650,{lat},{lon},-7.0,1650.0");
            let err = super::parse_location_header(&line)
                .expect_err("invalid EPW header coordinates must fail closed");
            assert!(
                err.to_string().contains(expected_field),
                "expected error to name '{expected_field}', got: {err}"
            );
        }

        for (lat, lon) in [(-90.0, -180.0), (90.0, 180.0)] {
            let line = format!("LOCATION,Test,CO,USA,TMY3,725650,{lat},{lon},0.0,0.0");
            let meta = super::parse_location_header(&line)
                .expect("boundary EPW header coordinates must succeed");
            assert_eq!(meta.latitude, lat);
            assert_eq!(meta.longitude, lon);
        }
    }

    use tracing_subscriber;

    use super::{
        DOE2_GROUND_DAYS_PER_YEAR, DOE2_GROUND_DIFFUSIVITY, DOE2_GROUND_HOURS_PER_YEAR,
        DOE2_GROUND_PHASE_OFFSET_RAD, DOE2_GROUND_REFERENCE_DEPTH_M, DOE2_MID_MONTH_DAYS,
        DstWindow, STEFAN_BOLTZMANN, SkyTempModel, WeatherDstDates, WeatherError,
        berdahl_martin_sky_emissivity, brunt_sky_emissivity, clark_allen_sky_temp_c,
        compute_sky_temp_c, doe2_ground_temp_monthly, idso_sky_emissivity, monthly_day_counts,
        parse_design_conditions, parse_epw, parse_epw_str, sky_temp_from_emissivity,
        walton_cloud_correction,
    };

    /// Writes the EPW into a directory removed when the returned `TempDir`
    /// drops (panics included).
    fn write_temp_epw(epw_contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("weather.epw");
        fs::write(&path, epw_contents).expect("failed to write temporary EPW");
        (dir, path)
    }

    fn build_synthetic_epw(
        rows: usize,
        mut mutator: impl FnMut(usize, &mut [String; 35]),
    ) -> String {
        use chrono::{Datelike, Duration, NaiveDate, Timelike};

        let mut lines = vec![
            "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
            "DESIGN CONDITIONS,0".to_string(),
            "GROUND TEMPERATURES,0".to_string(),
            "TYPICAL/EXTREME PERIODS,0".to_string(),
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0".to_string(),
            "COMMENTS 1,synthetic".to_string(),
            "COMMENTS 2,synthetic".to_string(),
            "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
        ];

        let start_date = if rows == 8784 {
            NaiveDate::from_ymd_opt(2020, 1, 1).expect("valid leap-year start")
        } else {
            NaiveDate::from_ymd_opt(2021, 1, 1).expect("valid non-leap-year start")
        };
        let start_time = start_date
            .and_hms_opt(0, 0, 0)
            .expect("valid midnight timestamp");

        for i in 0..rows {
            let timestamp = start_time + Duration::hours(i as i64);
            let year = timestamp.year();
            let month = timestamp.month();
            let day = timestamp.day();
            let hour = timestamp.hour() + 1;

            let mut fields = [
                year.to_string(),
                month.to_string(),
                day.to_string(),
                hour.to_string(),
                "0".to_string(),
                "A0A0A0A0*0*0*0*0*0*0*0*0*0*0".to_string(),
                "20.0".to_string(),
                "10.0".to_string(),
                "50".to_string(),
                "101325".to_string(),
                "0".to_string(),
                "0".to_string(),
                "300".to_string(),
                "100".to_string(),
                "200".to_string(),
                "50".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "180".to_string(),
                "3.5".to_string(),
                "4".to_string(),
                "4".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
            ];

            mutator(i, &mut fields);
            lines.push(fields.join(","));
        }

        lines.join("\n")
    }

    #[test]
    fn parses_real_tmy3_fixture() {
        let mut fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        fixture.push("../../data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");

        let weather = parse_epw(&fixture).expect("fixture should parse");
        assert_eq!(weather.len(), 8760);
        assert_eq!(weather.meta.elevation_m, 1650.0);
        assert_eq!(weather.meta.location, "Denver Intl Ap");
        assert!(
            weather
                .dry_bulb_c
                .iter()
                .all(|t| (-60.0..=55.0).contains(t))
        );
        assert_eq!(weather.wind_dir_deg.len(), weather.len());
        assert!((weather.pressure_kpa[0] - 83.7).abs() < 1e-6);
    }

    #[test]
    fn supports_amy_leap_record_count() {
        let epw = build_synthetic_epw(8784, |_row, _fields| {});
        let parsed = parse_epw_str(&epw).expect("8784 records should parse");
        assert_eq!(parsed.len(), 8784);
    }

    #[test]
    fn sky_temperature_infrared_method() {
        // OCHRE method: T_sky_K = (IR / sigma)^0.25
        let ir = 300.0; // W/m²
        let expected_k = (ir / STEFAN_BOLTZMANN).powf(0.25);
        let expected_c = expected_k - 273.15;
        let t_sky_c = compute_sky_temp_c(ir, 20.0, 10.0, 50.0, 5.0, SkyTempModel::default());
        assert!(
            (t_sky_c - expected_c).abs() < 0.01,
            "infrared sky temp: got {t_sky_c}, expected {expected_c}"
        );
    }

    #[test]
    fn sky_temperature_falls_back_to_clark_allen_when_no_clouds() {
        // When infrared is below threshold and opaque_sky_cover=0, use Clark-Allen
        let t_sky_c = compute_sky_temp_c(0.0, 20.0, 10.0, 50.0, 0.0, SkyTempModel::default());
        let t_sky_clark = clark_allen_sky_temp_c(20.0, 10.0);
        assert!(
            (t_sky_c - t_sky_clark).abs() < 0.01,
            "fallback should match Clark-Allen: got {t_sky_c}, expected {t_sky_clark}"
        );
    }

    #[test]
    fn clark_allen_matches_reference_case() {
        let t_sky_c = clark_allen_sky_temp_c(20.0, 10.0);
        let t_sky_k = t_sky_c + 273.15;
        assert!((t_sky_k - 278.5).abs() <= 1.0);
    }

    #[test]
    fn rejects_records_per_hour_that_do_not_divide_60() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let epw = epw.replacen("DATA PERIODS,1,1", "DATA PERIODS,1,7", 1);
        let err = parse_epw_str(&epw).expect_err("records per hour not dividing 60 should fail");
        assert!(err.to_string().contains("must divide 60"));
    }

    // A DATA PERIODS end day the month does not have (April 31) is a
    // typed parse error naming the header field and the pair: the header
    // validates the (month, day) pair against a calendar, and the
    // record-count check never expects a date that does not exist.
    #[test]
    fn data_periods_header_rejects_a_day_the_month_does_not_have() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let epw = epw.replacen(" 1/ 1,12/31", " 4/ 1, 4/31", 1);
        let err = parse_epw_str(&epw).expect_err("April 31 does not exist");
        let text = err.to_string();
        assert!(
            text.contains("end day/month") && text.contains("4/31"),
            "the error names the header field and the pair: {text}"
        );
    }

    // A February 29 the non-leap calendar cannot contain is a typed
    // error: the header admits the leap-possible pair, and a file whose
    // records cannot fill it fails the record-count check naming the
    // data period, never an expect on an absent date.
    #[test]
    fn data_periods_feb_29_in_a_non_leap_calendar_is_a_typed_error() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let epw = epw.replacen(" 1/ 1,12/31", " 2/ 1, 2/29", 1);
        let err = parse_epw_str(&epw).expect_err("a non-leap calendar has no February 29");
        let text = err.to_string();
        assert!(
            text.contains("2/29") || text.contains("data period"),
            "the error names the impossible pair or the period: {text}"
        );
    }

    #[test]
    fn reads_a_held_subhourly_file_at_its_own_interval() {
        // The Python adapter's OCHRE hold: each hourly record repeated four
        // times (900 s interval), minute field at each sub-interval's end.
        // The reader walks the records in order: source step 900 s. The
        // midpoint lag stays the hourly convention's fixed 30 minutes
        // (1800 s): OCHRE shifts every stamp by a fixed timedelta
        // (minutes=30) whatever the file's resolution
        // (ochre/utils/schedule.py:169, applied at :110), and its
        // resample().ffill() (:555) carries the last stamp at or before
        // each step, so a record's value enters the step at coverage start
        // plus 30 minutes. Scaling the lag by 1/N switches each held
        // hour's value about 29.5 minutes early.
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row % 2 == 0 {
                fields[6] = "12.5".to_string();
            } else {
                fields[6] = "14.5".to_string();
            }
        });
        let held = super::ochre_hold::hold_weather_text(&epw, 900).expect("the 900 s hold");
        let parsed = parse_epw_str(&held).expect("the held file parses");
        assert_eq!(parsed.meta.source_step_secs, 900);
        assert_eq!(
            parsed.meta.record_label,
            crate::weather::RecordLabel::IntervalEnd
        );
        assert_eq!(parsed.len(), 8760 * 4);
        // The OCHRE phase keeps each hour's value in the block's second half
        // (minutes 45 and 60), while the first half (minutes 15 and 30)
        // carries the previous hour's value, backfilled from hour 0.
        for hour in 0..12 {
            let own = if hour % 2 == 0 { 12.5 } else { 14.5 };
            let previous = if hour == 0 {
                own
            } else if hour % 2 == 0 {
                14.5
            } else {
                12.5
            };
            for sub in 0..4 {
                let expected = if sub < 2 { previous } else { own };
                let got = parsed.dry_bulb_c[hour * 4 + sub];
                assert!(
                    (got - expected).abs() < 1e-12,
                    "hour {hour} sub {sub}: got {got}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn subhourly_epw_header_fields_equal_hourly() {
        // The 900 s hold of the shared Denver weather, generated on demand by
        // the shared helper, and its hourly source parse to equal header
        // fields, and the held file's records follow the source's values with
        // OCHRE's 30-minute phase.
        let source_path = super::ochre_hold::denver_hourly_epw();
        let mut held_files = super::ochre_hold::HeldWeatherFiles::new().expect("temp dir");
        let held_path = held_files
            .path(&source_path, 900)
            .expect("the 900 s hold")
            .to_path_buf();
        let source = parse_epw(&source_path).expect("the hourly source parses");
        let held = parse_epw(&held_path).expect("the held file parses");

        assert_eq!(held.meta.location, source.meta.location);
        assert_eq!(held.meta.latitude, source.meta.latitude);
        assert_eq!(held.meta.longitude, source.meta.longitude);
        assert_eq!(held.meta.timezone_offset_h, source.meta.timezone_offset_h);
        assert_eq!(held.meta.elevation_m, source.meta.elevation_m);
        assert_eq!(held.meta.station_wmo, source.meta.station_wmo);
        assert_eq!(
            held.meta.wf_allows_leap_years,
            source.meta.wf_allows_leap_years
        );
        assert_eq!(held.meta.source_step_secs, 900);
        assert_eq!(source.meta.source_step_secs, 3600);
        assert_eq!(held.design_conditions, source.design_conditions);
        assert_eq!(held.ground_temp_c.len(), source.ground_temp_c.len() * 4);
        for (field_name, held_field, source_field) in [
            ("dry_bulb_c", &held.dry_bulb_c, &source.dry_bulb_c),
            ("dew_point_c", &held.dew_point_c, &source.dew_point_c),
            (
                "rel_humidity_pct",
                &held.rel_humidity_pct,
                &source.rel_humidity_pct,
            ),
            ("pressure_kpa", &held.pressure_kpa, &source.pressure_kpa),
            ("ghi_w_m2", &held.ghi_w_m2, &source.ghi_w_m2),
            ("dni_w_m2", &held.dni_w_m2, &source.dni_w_m2),
            ("dhi_w_m2", &held.dhi_w_m2, &source.dhi_w_m2),
            (
                "wind_speed_m_s",
                &held.wind_speed_m_s,
                &source.wind_speed_m_s,
            ),
            ("wind_dir_deg", &held.wind_dir_deg, &source.wind_dir_deg),
            (
                "opaque_sky_cover",
                &held.opaque_sky_cover,
                &source.opaque_sky_cover,
            ),
            (
                "horizontal_infrared_w_m2",
                &held.horizontal_infrared_w_m2,
                &source.horizontal_infrared_w_m2,
            ),
            (
                "liquid_precip_m",
                &held.liquid_precip_m,
                &source.liquid_precip_m,
            ),
        ] {
            assert_eq!(held_field.len(), source_field.len() * 4);
            for (hour, &source_value) in source_field.iter().enumerate() {
                for sub in 0..4 {
                    let held_value = held_field[hour * 4 + sub];
                    // The OCHRE phase: the hour's value occupies the
                    // records stamped from coverage start plus 30 minutes
                    // (subs 2 and 3, the minute fields 45 and 60) to the
                    // next hour's coverage start plus 30 minutes (the
                    // next hour's subs 0 and 1). The block's first half
                    // carries the previous hour's value; the file's first
                    // half hour carries the first record's value (OCHRE's
                    // own backfill of the first row over the run's start).
                    let previous = if hour == 0 {
                        source_field[0]
                    } else {
                        source_field[hour - 1]
                    };
                    let expected = if sub < 2 { previous } else { source_value };
                    assert!(
                        held_value == expected,
                        "{field_name} hour {hour} sub {sub}: held {held_value} != expected {expected}"
                    );
                }
            }
        }
        // The ground temperature comes from the same header months, so
        // the held file's per-record interpolation tracks the source's
        // values. The DOE2 monthly means derive from the file's own dry
        // bulb records, and the OCHRE phase's first-half placement moves
        // those monthly means by a few thousandths of a degree, so the
        // equality is a tolerance, not a bit identity.
        for (hour, &source_value) in source.ground_temp_c.iter().enumerate() {
            for sub in 0..4 {
                let held_value = held.ground_temp_c[hour * 4 + sub];
                assert!(
                    (held_value - source_value).abs() < 0.05,
                    "ground_temp_c hour {hour} sub {sub}: held {held_value} vs source {source_value}"
                );
            }
        }
    }

    fn held_weather_sha256(source: &str, time_res_s: u32) -> String {
        use sha2::{Digest, Sha256};

        let held = super::ochre_hold::hold_weather_text(source, time_res_s)
            .unwrap_or_else(|err| panic!("the {time_res_s} s hold generates: {err}"));
        Sha256::digest(held.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn subhourly_held_weather_60s_matches_python_sha256() {
        let source_path = super::ochre_hold::denver_hourly_epw();
        let source = fs::read_to_string(&source_path).expect("the Denver EPW reads");
        assert_eq!(
            held_weather_sha256(&source, 60),
            "fc3e0812268fef232aa77c765ccc3041755ec39472f1c22c88036750a680caaf"
        );
    }

    #[test]
    fn subhourly_held_weather_900s_matches_python_sha256() {
        let source_path = super::ochre_hold::denver_hourly_epw();
        let source = fs::read_to_string(&source_path).expect("the Denver EPW reads");
        assert_eq!(
            held_weather_sha256(&source, 900),
            "bd3bf42c5a2cfd7b97fe3738bb6e90d5b84f3a45793f1437d5271862a40f410c"
        );
    }

    #[test]
    fn subhourly_held_weather_is_deterministic() {
        let source = build_synthetic_epw(4, |row, fields| {
            fields[6] = format!("{}.0", 10 + row);
        });
        let first = super::ochre_hold::hold_weather_text(&source, 900).expect("first hold");
        let second = super::ochre_hold::hold_weather_text(&source, 900).expect("second hold");
        assert_eq!(first, second);
        assert!(!first.is_empty(), "the held file must carry data records");
    }

    #[test]
    fn subhourly_held_weather_applies_ochre_phase_on_synthetic_epw() {
        let source = build_synthetic_epw(3, |row, fields| {
            fields[5] = format!("flag{row}");
            fields[6] = format!("{}.0", 11 + row);
        });
        let held = super::ochre_hold::hold_weather_text(&source, 900).expect("the 900 s hold");
        let source_lines: Vec<&str> = source.lines().collect();
        let held_lines: Vec<&str> = held.lines().collect();

        assert_eq!(held_lines[..7], source_lines[..7]);
        assert_eq!(held_lines[7], "DATA PERIODS,1,4,Data,Sunday, 1/ 1,12/31");
        assert_eq!(held_lines.len(), 8 + 3 * 4);
        for block in 0..3 {
            let own_fields: Vec<&str> = source_lines[8 + block].split(',').collect();
            let previous_fields: Vec<&str> = source_lines[8 + block.saturating_sub(1)]
                .split(',')
                .collect();
            for sub in 0..4 {
                let fields: Vec<&str> = held_lines[8 + block * 4 + sub].split(',').collect();
                let minute = (sub + 1) * 15;
                let value_source = if minute > 30 {
                    &own_fields
                } else {
                    &previous_fields
                };
                assert_eq!(fields[..4], own_fields[..4]);
                assert_eq!(fields[4], minute.to_string());
                assert_eq!(fields[5..], value_source[5..]);
            }
        }
    }

    #[test]
    fn subhourly_held_weather_rejects_non_hourly_source() {
        let source = build_synthetic_epw(2, |_, _| {});
        let once = super::ochre_hold::hold_weather_text(&source, 900).expect("the first hold");
        let err = super::ochre_hold::hold_weather_text(&once, 900)
            .expect_err("holding an already-held file must fail");
        assert!(
            err.to_string().contains("must be hourly"),
            "the error names the hourly requirement: {err}"
        );
    }

    #[test]
    fn subhourly_held_weather_rejects_non_dividing_steps() {
        let source = build_synthetic_epw(1, |_, _| {});
        for time_res_s in [0, 7, 50, 420, 7200] {
            let err = super::ochre_hold::hold_weather_text(&source, time_res_s)
                .expect_err("a step that does not divide the hour in whole minutes must fail");
            assert!(
                err.to_string().contains("time_res_s"),
                "the error names the step: {err}"
            );
        }
    }

    #[test]
    fn subhourly_held_weather_temp_file_is_removed_on_drop() {
        let source = build_synthetic_epw(2, |_, _| {});
        let (_source_dir, source_path) = write_temp_epw(&source);
        let mut held_files =
            super::ochre_hold::HeldWeatherFiles::new().expect("the held-weather temp dir");
        let held_path = held_files
            .path(&source_path, 900)
            .expect("the 900 s hold")
            .to_path_buf();
        assert!(held_path.is_file(), "the held weather file is written");
        let held_dir = held_path
            .parent()
            .expect("the held file lives in its temporary directory")
            .to_path_buf();
        assert!(held_dir.is_dir());

        drop(held_files);

        assert!(
            !held_path.exists(),
            "dropping the guard removes the held weather file"
        );
        assert!(
            !held_dir.exists(),
            "dropping the guard removes its temporary directory"
        );
    }

    /// Sub-hourly 900-second EPW records tag `StampConvention::EpwClosingMinute`
    /// at parse time so `record_stamp_datetime`, `record_interval_start`,
    /// `find_stamp`, `file_year`, and `WeatherYear::Actual` addressing resolve
    /// closing minutes 15/30/45 inside `hour - 1` and minute 60 at `hour`.
    #[test]
    fn subhourly_900s_epw_resolves_closing_minutes_through_public_api() {
        let epw = super::ochre_hold::hold_weather_text(&build_synthetic_epw(8760, |_, _| {}), 900)
            .expect("the 900 s hold");
        let series = parse_epw_str(&epw).expect("900 s EPW parses");
        assert_eq!(series.meta.source_step_secs, 900);
        assert_eq!(
            series.meta.stamp_convention,
            crate::weather::StampConvention::EpwClosingMinute
        );
        assert_eq!((series.stamps[0].hour, series.stamps[0].minute), (1, 15));
        assert_eq!((series.stamps[3].hour, series.stamps[3].minute), (1, 60));

        let y = series.stamps[0].year;
        let dt = |m, d, h, min| {
            chrono::NaiveDate::from_ymd_opt(y, m, d)
                .expect("valid date")
                .and_hms_opt(h, min, 0)
                .expect("valid time")
        };
        assert_eq!(
            series.record_stamp_datetime(&series.stamps[0]),
            Some(dt(1, 1, 0, 15))
        );
        assert_eq!(
            series.record_stamp_datetime(&series.stamps[3]),
            Some(dt(1, 1, 1, 0))
        );
        assert_eq!(
            series.record_interval_start(&series.stamps[0]),
            Some(dt(1, 1, 0, 0))
        );
        assert_eq!(series.find_stamp(dt(1, 1, 0, 15)), Some(0));
        assert_eq!(series.find_stamp(dt(1, 1, 1, 0)), Some(3));
        assert_eq!(series.file_year(), Some(y));

        let addr =
            crate::weather::WeatherAddressing::new(&series, crate::weather::WeatherYear::Actual)
                .expect("actual addressing succeeds for 900 s EPW");
        assert_eq!(addr.record_at(dt(1, 1, 0, 0)).expect("first step"), 0);
        assert_eq!(addr.record_at(dt(1, 1, 0, 45)).expect("fourth step"), 3);
        assert_eq!(
            addr.record_at(dt(12, 31, 23, 45)).expect("final step"),
            series.len() - 1
        );
    }

    #[test]
    fn rejects_wind_speed_above_limit() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 10 {
                fields[21] = "70.0".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("wind speed > 60 must fail");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(err.to_string().contains("row 11"));
    }

    #[test]
    fn rejects_ghi_above_limit() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 200 {
                fields[13] = "1600.0".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("GHI > 1500 must fail");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(err.to_string().contains("1600"));
    }

    #[test]
    fn rejects_pressure_out_of_range() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 300 {
                fields[9] = "55000".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("pressure below range must fail");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(err.to_string().contains("55"));
    }

    #[test]
    fn rejects_dew_point_above_dry_bulb() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 99 {
                fields[6] = "10.0".to_string();
                fields[7] = "11.0".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("dew point > dry bulb must fail");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(err.to_string().contains("row 100"));
    }

    #[test]
    fn parse_epw_reads_from_path() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let (_dir, path) = write_temp_epw(&epw);
        let result = parse_epw(&path);
        assert!(result.is_ok());
    }

    // -----------------------------------------------------------------------
    // Sky temperature via infrared
    // -----------------------------------------------------------------------

    #[test]
    fn sky_temp_from_infrared_300() {
        // T_sky_K = (300 / σ)^0.25 where σ = STEFAN_BOLTZMANN (CODATA 2018)
        let ir = 300.0;
        let expected_k = (ir / STEFAN_BOLTZMANN).powf(0.25);
        let expected_c = expected_k - 273.15;
        let t_sky_c = compute_sky_temp_c(ir, 25.0, 15.0, 50.0, 5.0, SkyTempModel::default());
        assert!(
            (t_sky_c - expected_c).abs() < 0.01,
            "T_sky from IR=300: got {t_sky_c:.4}, expected {expected_c:.4}"
        );
    }

    #[test]
    fn clark_allen_fallback_activates_when_infrared_zero() {
        // opaque_sky_cover=0 forces Clark-Allen path
        let t_sky = compute_sky_temp_c(0.0, 15.0, 5.0, 50.0, 0.0, SkyTempModel::default());
        let t_clark = clark_allen_sky_temp_c(15.0, 5.0);
        assert!(
            (t_sky - t_clark).abs() < 0.001,
            "IR=0 should trigger Clark-Allen fallback: got {t_sky}, expected {t_clark}"
        );
    }

    #[test]
    fn clark_allen_fallback_activates_when_infrared_below_threshold() {
        // Values below 50 W/m² with no cloud data → Clark-Allen
        let t_sky = compute_sky_temp_c(30.0, 20.0, 10.0, 50.0, 0.0, SkyTempModel::default());
        let t_clark = clark_allen_sky_temp_c(20.0, 10.0);
        assert!(
            (t_sky - t_clark).abs() < 0.001,
            "IR=30 should trigger Clark-Allen fallback: got {t_sky}, expected {t_clark}"
        );
    }

    #[test]
    fn rejects_infrared_above_700() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 50 {
                fields[12] = "750.0".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("infrared > 700 must fail validation");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(
            err.to_string().contains("750"),
            "error should mention the offending value: {err}"
        );
    }

    #[test]
    fn rejects_negative_infrared() {
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 50 {
                fields[12] = "-10.0".to_string();
            }
        });
        let err = parse_epw_str(&epw).expect_err("negative infrared must fail validation");
        assert!(matches!(err, WeatherError::Validation(_)));
        assert!(
            err.to_string().contains("-10"),
            "error should mention the offending value: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // horizontal_infrared EPW field extraction
    // -----------------------------------------------------------------------

    #[test]
    fn epw_parsing_extracts_infrared_at_correct_column() {
        // Column index 12 in EPW data rows is horizontal infrared
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 0 {
                fields[12] = "350.0".to_string();
            }
        });
        let parsed = parse_epw_str(&epw).expect("synthetic EPW should parse");
        assert!(
            (parsed.horizontal_infrared_w_m2[0] - 350.0).abs() < 0.01,
            "first row infrared should be 350.0, got {}",
            parsed.horizontal_infrared_w_m2[0]
        );
    }

    /// EPW headers embed site location, so `has_embedded_location` must be
    /// `true` — this tells the site-location resolver to honour the file's
    /// lat/lon/timezone rather than treating `0.0` as "unknown".
    #[test]
    fn epw_has_embedded_location_flag_set() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let parsed = parse_epw_str(&epw).expect("synthetic EPW should parse");
        assert!(
            parsed.meta.has_embedded_location,
            "EPW format embeds location in its header; has_embedded_location must be true"
        );
    }

    #[test]
    fn weather_time_series_get_horizontal_infrared() {
        use crate::weather::WeatherField;
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 5 {
                fields[12] = "280.0".to_string();
            }
        });
        let parsed = parse_epw_str(&epw).expect("synthetic EPW should parse");
        let val = parsed.get(WeatherField::HorizontalInfrared, 5);
        assert!(
            (val - 280.0).abs() < 0.01,
            "get(HorizontalInfrared, 5) should be 280.0, got {val}"
        );
    }

    #[test]
    fn epw_infrared_stored_for_all_rows() {
        // Default synthetic EPW sets infrared to 300 for all rows
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let parsed = parse_epw_str(&epw).expect("synthetic EPW should parse");
        assert_eq!(parsed.horizontal_infrared_w_m2.len(), 8760);
        assert!(
            parsed
                .horizontal_infrared_w_m2
                .iter()
                .all(|&v| (v - 300.0).abs() < 0.01),
            "all rows should have infrared=300"
        );
    }

    fn build_hourly_from_monthly(
        monthly_values: &[f64; 12],
        is_leap_year: bool,
        diurnal_amp: f64,
    ) -> Vec<f64> {
        let mut hourly = Vec::new();
        let day_counts = monthly_day_counts(is_leap_year);
        for (month_idx, day_count) in day_counts.into_iter().enumerate() {
            for _ in 0..day_count {
                for hour in 0..24 {
                    let diurnal =
                        diurnal_amp * (2.0 * std::f64::consts::PI * hour as f64 / 24.0).sin();
                    hourly.push(monthly_values[month_idx] + diurnal);
                }
            }
        }
        hourly
    }

    #[test]
    fn doe2_ground_temp_uses_monthly_mean_amplitude_not_hourly_extremes() {
        // Large diurnal swing would dominate an hourly-extrema model. OCHRE/DOE-2 should
        // use monthly means, so output amplitude remains tied to monthly trend.
        let monthly_means = [
            -6.0, -4.0, 0.0, 5.0, 10.0, 15.0, 18.0, 17.0, 12.0, 6.0, 0.0, -4.0,
        ];
        let dry_bulb = build_hourly_from_monthly(&monthly_means, false, 12.0);
        let monthly_ground = doe2_ground_temp_monthly(&dry_bulb, false, 1)
            .expect("DOE-2 ground temp should succeed with valid dry-bulb data");

        let min_ground = monthly_ground.iter().copied().fold(f64::INFINITY, f64::min);
        let max_ground = monthly_ground
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let ground_amp = (max_ground - min_ground) / 2.0;
        let hourly_min = dry_bulb.iter().copied().fold(f64::INFINITY, f64::min);
        let hourly_max = dry_bulb.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let hourly_extrema_amp = (hourly_max - hourly_min) / 2.0;

        // Ground amplitude should be much smaller than an hourly-extrema amplitude model.
        assert!(
            ground_amp < hourly_extrema_amp * 0.5,
            "ground amplitude should be damped vs hourly extrema: ground_amp={ground_amp}, hourly_extrema_amp={hourly_extrema_amp}"
        );
    }

    #[test]
    fn doe2_ground_temp_formula_consistency() {
        let monthly_means = [
            -5.0, -3.0, 2.0, 7.0, 12.0, 16.0, 20.0, 19.0, 14.0, 8.0, 2.0, -2.0,
        ];
        let dry_bulb = build_hourly_from_monthly(&monthly_means, false, 0.0);
        let got = doe2_ground_temp_monthly(&dry_bulb, false, 1)
            .expect("DOE-2 ground temp should succeed with valid dry-bulb data");

        let t_avg = monthly_means.iter().sum::<f64>() / 12.0;
        let dt_monthly = (monthly_means
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max)
            - monthly_means.iter().copied().fold(f64::INFINITY, f64::min))
            / 2.0;

        let beta = (std::f64::consts::PI / (DOE2_GROUND_HOURS_PER_YEAR * DOE2_GROUND_DIFFUSIVITY))
            .sqrt()
            * DOE2_GROUND_REFERENCE_DEPTH_M;
        let x = (-beta).exp();
        let y = (x * x - 2.0 * x * beta.cos() + 1.0) / (2.0 * beta * beta);
        let gm = y.sqrt();
        let z = (1.0 - x * (beta.cos() + beta.sin())) / (1.0 - x * (beta.cos() - beta.sin()));
        let phase = DOE2_GROUND_PHASE_OFFSET_RAD + z.atan();

        for (idx, day) in DOE2_MID_MONTH_DAYS.iter().copied().enumerate() {
            let expected = t_avg
                - dt_monthly
                    * gm
                    * (2.0 * std::f64::consts::PI / DOE2_GROUND_DAYS_PER_YEAR * day - phase).cos();
            assert!(
                (got[idx] - expected).abs() < 1e-10,
                "month {} mismatch: got {}, expected {}",
                idx + 1,
                got[idx],
                expected
            );
        }
    }

    // -----------------------------------------------------------------------
    // EPW ground-temp constant default
    // -----------------------------------------------------------------------

    /// Build a synthetic GROUND TEMPERATURES header line with the given depths
    /// and their monthly averages. Each element of `entries` is (depth_m, [12 temps]).
    fn ground_temp_header(entries: &[(f64, [f64; 12])]) -> String {
        let mut parts = vec!["GROUND TEMPERATURES".to_string(), entries.len().to_string()];
        for (depth_m, monthly) in entries {
            parts.push(depth_m.to_string());
            parts.push(String::new()); // soil conductivity (blank)
            parts.push(String::new()); // soil density (blank)
            parts.push(String::new()); // soil specific heat (blank)
            for v in monthly {
                parts.push(format!("{v}"));
            }
        }
        parts.join(",")
    }

    /// Replace the "GROUND TEMPERATURES,0" placeholder in a synthetic EPW
    /// with a custom GROUND TEMPERATURES header line.
    fn epw_with_ground_header(rows: usize, gt_line: &str) -> String {
        let base = build_synthetic_epw(rows, |_, _| {});
        // Replace "GROUND TEMPERATURES,0" (the build_synthetic_epw default)
        base.replacen("GROUND TEMPERATURES,0", gt_line, 1)
    }

    // --- Bug 1: depth selection (shallowest instead of closest to 0.5 m) ---

    /// An EPW with depths [0.5, 2.0, 4.0] must select the 0.5 m entry.
    ///
    /// The Denver TMY3 EPW has these exact three depths. The closest-to-0.5-m
    /// selection picks 0.5 m (distance 0.0) over 2.0 m (distance 1.5) and
    /// 4.0 m (distance 3.5).
    #[test]
    fn ground_temp_depth_selection_picks_0_5_m_from_0_5_2_4_depths() {
        // Depths 0.5, 2.0, 4.0 m — all-ones at 0.5 m, all-twos at 2 m, all-threes at 4 m.
        let monthly_half: [f64; 12] = [1.0; 12];
        let monthly_two: [f64; 12] = [2.0; 12];
        let monthly_four: [f64; 12] = [3.0; 12];
        let gt_line =
            ground_temp_header(&[(0.5, monthly_half), (2.0, monthly_two), (4.0, monthly_four)]);
        let epw = epw_with_ground_header(8760, &gt_line);
        let parsed = parse_epw_str(&epw).expect("EPW should parse");

        // All ground temperatures must be derived from the 0.5 m entry (value 1.0),
        // not the 2.0 m entry (value 2.0) or the 4.0 m entry (value 3.0).
        for (i, &gt) in parsed.ground_temp_c.iter().enumerate() {
            assert!(
                (gt - 1.0).abs() < 0.5,
                "hour {i}: ground_temp {gt:.4} should be near 1.0 (0.5 m entry), not 2.0 or 3.0"
            );
        }
    }

    /// An EPW with depths [0.1, 0.5, 2.0] MUST select 0.5 m (closest to 0.5),
    /// NOT 0.1 m (the shallowest). 0.5 m is the EPW reference depth for
    /// surface boundary conditions.
    #[test]
    fn ground_temp_depth_selection_picks_0_5_m_not_0_1_m() {
        // 0.1 m entry: all-tens (diurnal layer, wrong for envelope BCs)
        // 0.5 m entry: all-fives (the correct reference depth per EPW spec)
        // 2.0 m entry: all-twos
        let monthly_0_1: [f64; 12] = [10.0; 12];
        let monthly_0_5: [f64; 12] = [5.0; 12];
        let monthly_2_0: [f64; 12] = [2.0; 12];
        let gt_line =
            ground_temp_header(&[(0.1, monthly_0_1), (0.5, monthly_0_5), (2.0, monthly_2_0)]);
        let epw = epw_with_ground_header(8760, &gt_line);
        let parsed = parse_epw_str(&epw).expect("EPW should parse");

        // The fixed code selects the entry closest to 0.5 m → picks the 0.5 m entry (≈5.0),
        // not the shallowest 0.1 m entry (≈10.0).
        for (i, &gt) in parsed.ground_temp_c.iter().enumerate() {
            assert!(
                (gt - 5.0).abs() < 1.0,
                "hour {i}: ground_temp {gt:.4} should come from the 0.5 m entry (≈5.0), \
                 not the 0.1 m (shallowest) entry (≈10.0)"
            );
        }
    }

    // --- Bug 3: DOE2_GROUND_REFERENCE_DEPTH_M now 3.048 m (10 ft OEM depth) ---

    /// Verifies that with the DOE-2 OEM reference depth (3.048 m = 10 ft)
    /// and diffusivity in SI (0.002_322_576 m²/hr = 0.025 ft²/hr), the damped
    /// ground-temperature formula attenuates the seasonal swing to roughly half
    /// the outdoor air temperature amplitude, matching the OCHRE/DOE-2 GTEMP
    /// implementation.
    ///
    /// With `α = 0.002_322_576 m²/hr` and `depth = 3.048 m`:
    ///   beta = sqrt(pi / (8760 * 0.002_322_576)) * 3.048 ≈ 1.198
    ///   gm ≈ 0.55 (the theoretical attenuation factor at 10 ft).
    #[test]
    fn doe2_ground_ref_depth_3_048_m_damps_seasonal_amplitude() {
        use super::doe2_ground_temp_from_monthly_avg;

        let monthly_means: [f64; 12] = [
            -8.0, -5.0, 0.0, 6.0, 12.0, 18.0, 22.0, 20.0, 14.0, 7.0, 1.0, -4.0,
        ];
        let air_amplitude = (monthly_means
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max)
            - monthly_means.iter().copied().fold(f64::INFINITY, f64::min))
            / 2.0; // 15.0 °C

        let ground = doe2_ground_temp_from_monthly_avg(&monthly_means);
        let g_min = ground.iter().copied().fold(f64::INFINITY, f64::min);
        let g_max = ground.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let ground_amplitude = (g_max - g_min) / 2.0;

        let ratio = ground_amplitude / air_amplitude;

        // Compute the theoretical gm from the DOE-2 beta formula.
        let beta = (std::f64::consts::PI / (DOE2_GROUND_HOURS_PER_YEAR * DOE2_GROUND_DIFFUSIVITY))
            .sqrt()
            * DOE2_GROUND_REFERENCE_DEPTH_M;
        let x = (-beta).exp();
        let y = (x * x - 2.0 * x * beta.cos() + 1.0) / (2.0 * beta * beta);
        let gm = y.sqrt();

        // The 12-element output samples the mid-month days; the observed
        // amplitude ratio is gm scaled by how close the mid-month cosine
        // values get to ±1 given the phase offset. Compute this analytically:
        let z = (1.0 - x * (beta.cos() + beta.sin())) / (1.0 - x * (beta.cos() - beta.sin()));
        let phase = DOE2_GROUND_PHASE_OFFSET_RAD + z.atan();
        let cos_values: Vec<f64> = DOE2_MID_MONTH_DAYS
            .iter()
            .map(|&day| {
                (2.0 * std::f64::consts::PI / DOE2_GROUND_DAYS_PER_YEAR * day - phase).cos()
            })
            .collect();
        let cos_max = cos_values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let cos_min = cos_values.iter().copied().fold(f64::INFINITY, f64::min);
        // The expected amplitude from the 12 samples: dt_monthly * gm * (cos_max - cos_min) / 2
        // So the ratio is gm * (cos_max - cos_min) / 2.
        let expected_ratio = gm * (cos_max - cos_min) / 2.0;

        assert!(
            (ratio - expected_ratio).abs() < 1e-10,
            "amplitude ratio {ratio} should equal expected {expected_ratio} (gm = {gm:.4}, \
             cos range = {cos_min:.4} to {cos_max:.4})"
        );

        // At 3.048 m (10 ft) with α = 0.002_322_576 m²/hr (DOE-2 OEM 0.025 ft²/hr
        // converted to SI), gm ≈ 0.55 — about 45% amplitude damping, matching the
        // DOE-2 GTEMP correlation at the OEM 10 ft reference depth.
        assert!(
            (gm - 0.55).abs() < 0.05,
            "gm = {gm:.4} should be near 0.55 at 3.048 m depth"
        );
    }

    /// Verifies that at `DOE2_GROUND_REFERENCE_DEPTH_M = 3.048` (10 ft) and
    /// `DOE2_GROUND_DIFFUSIVITY = 0.002_322_576 m²/hr` (DOE-2 default in SI),
    /// the beta value matches OCHRE's imperial calculation at the same OEM depth.
    ///
    /// OCHRE: `beta = sqrt(π / (8760 × 0.025 ft²/hr)) × 10 ft ≈ 1.198`
    /// HARES: `beta = sqrt(π / (8760 × 0.002_322_576 m²/hr)) × 3.048 m ≈ 1.198`
    #[test]
    fn doe2_ground_beta_matches_ochre_10ft() {
        let beta = (std::f64::consts::PI / (DOE2_GROUND_HOURS_PER_YEAR * DOE2_GROUND_DIFFUSIVITY))
            .sqrt()
            * DOE2_GROUND_REFERENCE_DEPTH_M;
        assert!(
            (beta - 1.198).abs() < 0.001,
            "beta = {beta:.4} should be ≈ 1.198 (OCHRE: beta = sqrt(pi/(8760*0.025)) * 10 ft)"
        );
    }

    /// With the corrected DOE-2 reference depth (3.048 m), the ground temperature
    /// seasonal amplitude must be strictly less than the outdoor air temperature
    /// amplitude. This confirms the amplitude damping is working correctly — if
    /// the ground amplitude equals or exceeds the air amplitude, the depth is
    /// too shallow or soil diffusivity is implausibly low.
    #[test]
    fn doe2_ground_temp_seasonal_amplitude_less_than_air() {
        use super::doe2_ground_temp_from_monthly_avg;

        let monthly_means: [f64; 12] = [
            -10.0, -5.0, 0.0, 8.0, 16.0, 22.0, 26.0, 24.0, 18.0, 10.0, 2.0, -6.0,
        ];
        let air_min = monthly_means.iter().copied().fold(f64::INFINITY, f64::min);
        let air_max = monthly_means
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let air_amplitude = air_max - air_min;

        let ground = doe2_ground_temp_from_monthly_avg(&monthly_means);
        let ground_min = ground.iter().copied().fold(f64::INFINITY, f64::min);
        let ground_max = ground.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let ground_amplitude = ground_max - ground_min;

        assert!(
            ground_amplitude < air_amplitude,
            "ground amplitude {ground_amplitude:.2}°C must be strictly less than air amplitude \
             {air_amplitude:.2}°C — DOE-2 damping is not working correctly at depth \
             {DOE2_GROUND_REFERENCE_DEPTH_M} m"
        );
    }

    /// An EPW with a non-numeric monthly value in the GROUND TEMPERATURES header
    /// must return `None` from `parse_ground_temperatures`, triggering the DOE-2
    /// fallback — not silently substitute a default value.
    #[test]
    fn ground_temp_malformed_monthly_triggers_doe2_fallback() {
        // Build a header with one depth (0.5 m) where one monthly value is "N/A".
        let mut parts = vec![
            "GROUND TEMPERATURES".to_string(),
            "1".to_string(),   // num_depths = 1
            "0.5".to_string(), // depth
            String::new(),     // soil conductivity (blank)
            String::new(),     // soil density (blank)
            String::new(),     // soil specific heat (blank)
        ];
        for i in 0..12 {
            if i == 5 {
                parts.push("N/A".to_string());
            } else {
                parts.push("15.0".to_string());
            }
        }
        let gt_line = parts.join(",");
        let epw = epw_with_ground_header(8760, &gt_line);
        let parsed = parse_epw_str(&epw).expect("EPW should parse");

        // When the GROUND TEMPERATURES header has malformed data, the DOE-2
        // fallback computes ground temps from the dry-bulb series. Since the
        // synthetic EPW has constant dry-bulb (20°C), the ground temps should
        // converge to ~20°C — NOT the old 10°C default and NOT the malformed
        // header data.
        for (i, &gt) in parsed.ground_temp_c.iter().enumerate() {
            assert!(
                (gt - 20.0).abs() < 1.0,
                "hour {i}: ground_temp {gt:.4} should be near the DOE-2 fallback (~20°C from \
                 constant dry-bulb), not the old 10°C default"
            );
        }
    }

    /// Calling `doe2_ground_temp_monthly` with an empty dry-bulb slice must
    /// return an error, not silently substitute a default temperature.
    #[test]
    fn doe2_ground_temp_empty_dry_bulb_returns_err() {
        let result = doe2_ground_temp_monthly(&[], false, 1);
        assert!(
            result.is_err(),
            "empty dry-bulb should return Err, not silently substitute a default"
        );
        let err = result.unwrap_err();
        assert!(matches!(err, WeatherError::Parse(_)));
        assert!(
            err.to_string().contains("empty dry-bulb"),
            "error message should mention empty dry-bulb: {err}"
        );
    }

    #[test]
    fn epw_surface_albedo_is_none() {
        let epw = build_synthetic_epw(8760, |_, _| {});
        let ts = parse_epw_str(&epw).expect("should parse");
        assert!(
            ts.surface_albedo.is_none(),
            "EPW has no albedo column; surface_albedo should be None"
        );
    }

    // -----------------------------------------------------------------------
    // Sky emissivity models
    // -----------------------------------------------------------------------

    #[test]
    fn berdahl_martin_emissivity_known_case() {
        // T_dp = 10 C => x = 0.1
        // ε = 0.758 + 0.521 * 0.1 + 0.625 * 0.01 = 0.758 + 0.0521 + 0.00625 = 0.81635
        let eps = berdahl_martin_sky_emissivity(10.0);
        assert!(
            (eps - 0.81635).abs() < 1e-5,
            "Berdahl-Martin at T_dp=10C: got {eps}, expected 0.81635"
        );
    }

    #[test]
    fn brunt_emissivity_matches_energyplus_vapor_pressure_method() {
        // EnergyPlus method: P_wv = PsyPsatFnTemp(DryBulb) * RH * 0.01 [hPa]
        // at T_db = 20°C, RH = 50%:
        //   Magnus P_sat(20°C) = 6.1078 × exp(17.27 × 20 / 257.3) ≈ 23.39 hPa
        //   P_wv = 23.39 × 0.50 = 11.695 hPa
        //   ε = 0.618 + 0.056 × sqrt(11.695) = 0.618 + 0.056 × 3.4198 ≈ 0.8095
        //
        // Cite: EnergyPlus WeatherManager.cc:3204–3206 (CalcSkyEmissivity, Brunt case).
        let eps = brunt_sky_emissivity(20.0, 50.0);
        assert!(
            (eps - 0.8095).abs() < 0.001,
            "Brunt at T_db=20C, RH=50%: got {eps}"
        );
    }

    #[test]
    fn idso_emissivity_matches_energyplus_vapor_pressure_method() {
        // EnergyPlus method: P_wv = PsyPsatFnTemp(DryBulb) * RH * 0.01 [hPa]
        // at T_db = 20°C, RH = 50%:
        //   P_wv = 11.695 hPa (same as Brunt derivation above)
        //   T_db_K = 293.15, exp(1699 / 293.15) ≈ 328.87
        //   ε = 0.685 + 3.2e-5 × 11.695 × 328.87 ≈ 0.8081
        //
        // Cite: EnergyPlus WeatherManager.cc:3207–3209 (CalcSkyEmissivity, Idso case).
        let eps = idso_sky_emissivity(20.0, 50.0);
        assert!(
            (eps - 0.8081).abs() < 0.001,
            "Idso at T_db=20C, RH=50%: got {eps}"
        );
    }

    #[test]
    fn walton_cloud_correction_clear_sky() {
        // N = 0 => correction factor = 1.0
        let eps_clear = 0.8;
        let eps_corrected = walton_cloud_correction(eps_clear, 0.0);
        assert!(
            (eps_corrected - eps_clear).abs() < 1e-10,
            "clear sky (N=0) should not modify emissivity: got {eps_corrected}"
        );
    }

    #[test]
    fn walton_cloud_correction_overcast() {
        // N = 10 => factor = 1 + 0.0224*10 - 0.0035*100 + 0.00028*1000
        //         = 1 + 0.224 - 0.35 + 0.28 = 1.154
        let eps_clear = 0.8;
        let eps_corrected = walton_cloud_correction(eps_clear, 10.0);
        let expected = eps_clear * 1.154;
        assert!(
            (eps_corrected - expected).abs() < 1e-6,
            "overcast (N=10) correction: got {eps_corrected}, expected {expected}"
        );
        assert!(
            eps_corrected > eps_clear,
            "overcast emissivity must exceed clear-sky"
        );
    }

    #[test]
    fn sky_temp_berdahl_martin_with_clouds() {
        // Cloud-corrected sky temp should be warmer (higher) than clear-sky
        let t_db = 20.0;
        let t_dp = 10.0;
        let eps_clear = berdahl_martin_sky_emissivity(t_dp);
        let t_clear = sky_temp_from_emissivity(t_db, eps_clear);

        let eps_cloudy = walton_cloud_correction(eps_clear, 8.0);
        let t_cloudy = sky_temp_from_emissivity(t_db, eps_cloudy);

        assert!(
            t_cloudy > t_clear,
            "cloudy sky temp ({t_cloudy}) should exceed clear-sky ({t_clear})"
        );
    }

    #[test]
    fn fallback_to_clark_allen_when_no_clouds() {
        // opaque_sky_cover=0 with low IR => Clark-Allen result
        let t_sky = compute_sky_temp_c(0.0, 20.0, 10.0, 50.0, 0.0, SkyTempModel::default());
        let t_clark = clark_allen_sky_temp_c(20.0, 10.0);
        assert!(
            (t_sky - t_clark).abs() < 1e-10,
            "no cloud cover should produce Clark-Allen: got {t_sky}, expected {t_clark}"
        );
    }

    #[test]
    fn berdahl_martin_used_when_clouds_available() {
        // opaque_sky_cover > 0 with low IR => Berdahl-Martin + Walton
        let t_db = 20.0;
        let t_dp = 10.0;
        let cloud = 5.0;
        let t_sky = compute_sky_temp_c(0.0, t_db, t_dp, 50.0, cloud, SkyTempModel::BerdahlMartin);

        let eps_clear = berdahl_martin_sky_emissivity(t_dp);
        let eps_sky = walton_cloud_correction(eps_clear, cloud);
        let expected = sky_temp_from_emissivity(t_db, eps_sky);

        assert!(
            (t_sky - expected).abs() < 1e-10,
            "cloud cover > 0 should use Berdahl-Martin+Walton: got {t_sky}, expected {expected}"
        );
    }

    #[test]
    fn sky_temp_clamped_at_high_humidity_overcast() {
        // T_dp=35°C (tropical), N=10 (overcast): ε_berdahl > 1.0 before clamping
        let eps_clear = berdahl_martin_sky_emissivity(35.0);
        assert!(
            eps_clear > 0.95,
            "high dew point should give high emissivity"
        );
        let eps_cloud = walton_cloud_correction(eps_clear, 10.0);
        assert!(
            eps_cloud <= 1.0,
            "emissivity must be clamped to <= 1.0, got {eps_cloud}"
        );
        let t_sky = sky_temp_from_emissivity(38.0, eps_cloud);
        assert!(
            t_sky <= 38.0,
            "sky temp must not exceed dry bulb: got {t_sky}"
        );
    }

    #[test]
    fn stefan_boltzmann_still_primary() {
        // When IR >= 50, result is the same regardless of cloud cover
        let ir = 300.0;
        let t_sky_no_cloud = compute_sky_temp_c(ir, 20.0, 10.0, 50.0, 0.0, SkyTempModel::default());
        let t_sky_cloudy = compute_sky_temp_c(ir, 20.0, 10.0, 50.0, 8.0, SkyTempModel::default());
        assert!(
            (t_sky_no_cloud - t_sky_cloudy).abs() < 1e-10,
            "IR >= 50 ignores cloud cover: {t_sky_no_cloud} vs {t_sky_cloudy}"
        );
        let expected_k = (ir / STEFAN_BOLTZMANN).powf(0.25);
        let expected_c = expected_k - 273.15;
        assert!(
            (t_sky_no_cloud - expected_c).abs() < 0.01,
            "IR >= 50 should use Stefan-Boltzmann: got {t_sky_no_cloud}, expected {expected_c}"
        );
    }

    // -----------------------------------------------------------------------
    // Berdahl-Martin coefficient citation
    // -----------------------------------------------------------------------
    //
    // The original report asserts that coefficients 0.758/0.521/0.625 are NOT from the
    // original Berdahl & Martin (1984) Solar Energy 32(5) paper (whose values
    // are 0.711/0.56/0.73), but from the Li, Jiang & Coimbra (2017) Solar Energy
    // 144:40-48 recalibration (as used by EnergyPlus 9.3+). The test below pins
    // the coefficient values so that any future edit that "corrects" them back to
    // the original 1984 values (0.711/0.56/0.73) will be caught immediately.

    #[test]
    fn berdahl_martin_coefficients_match_energyplus_recalibrated_set() {
        // EnergyPlus 9.3+ (Engineering Reference, Sky Radiation Modeling) and
        // Li, Jiang & Coimbra (2017) Solar Energy 144:40-48 use exactly:
        //   ε_clear = 0.758 + 0.521*(T_dp/100) + 0.625*(T_dp/100)²
        //
        // The *original* Berdahl & Martin (1984) Solar Energy 32(5):663-664 used:
        //   ε_clear = 0.711 + 0.56*(T_dp/100) + 0.73*(T_dp/100)²
        //
        // At T_dp = 0 °C: both formulas reduce to the constant term alone.
        // EnergyPlus form gives 0.758; original gives 0.711.  If the code were
        // reverted to the original 1984 coefficients this assertion would fail.
        let eps_at_zero_dp = berdahl_martin_sky_emissivity(0.0);
        assert!(
            (eps_at_zero_dp - 0.758).abs() < 1e-9,
            "constant term should be 0.758 (EnergyPlus/Li et al. 2017 recalibrated); \
             got {eps_at_zero_dp:.6}. Original Berdahl & Martin 1984 value is 0.711."
        );

        // At T_dp = 10 °C: EnergyPlus form gives 0.81635; original gives 0.7784.
        let eps_at_10 = berdahl_martin_sky_emissivity(10.0);
        assert!(
            (eps_at_10 - 0.81635).abs() < 1e-5,
            "at T_dp=10°C expected EnergyPlus recalibrated 0.81635; got {eps_at_10:.6}. \
             Original 1984 form would give ≈0.7784."
        );

        // At T_dp = 20 °C: EnergyPlus form = 0.758 + 0.521*0.2 + 0.625*0.04 = 0.8872.
        // Original 1984 form = 0.711 + 0.56*0.2 + 0.73*0.04 = 0.8522.
        let eps_at_20 = berdahl_martin_sky_emissivity(20.0);
        assert!(
            (eps_at_20 - 0.8872).abs() < 1e-4,
            "at T_dp=20°C expected EnergyPlus recalibrated 0.8872; got {eps_at_20:.6}. \
             Original 1984 form would give ≈0.8522."
        );
    }

    // -----------------------------------------------------------------------
    // EPW liquid precip silent zero default
    // -----------------------------------------------------------------------

    // Helper: build a synthetic EPW where every row has exactly `field_count`
    // comma-separated fields (truncating or padding from build_synthetic_epw's 35).
    fn build_short_field_epw(field_count: usize) -> String {
        build_synthetic_epw(8760, |_row, fields| {
            // Truncate extra fields by overwriting with empty strings beyond
            // field_count. We can't actually shorten the array, but we can
            // reconstruct the row in the loop body using a mutator that leaves
            // placeholders; instead we use a different approach via post-process.
            let _ = fields; // handled by string replacement below
        })
        // Rebuild: each data row has 35 comma-separated fields; truncate to field_count.
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i < 8 {
                // Header lines – leave unchanged.
                line.to_string()
            } else {
                let mut parts: Vec<&str> = line.splitn(36, ',').collect();
                parts.truncate(field_count);
                parts.join(",")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    /// When EPW rows have fewer than 34 fields (field 33 absent),
    /// the code emits a single `tracing::debug!` at file-parse time and
    /// sets all `liquid_precip_m` values to 0.0.
    #[test]
    fn absent_field_33_yields_zero_with_debug_diagnostic() {
        // Build an EPW with only 30 fields per row — field 33 is absent.
        // EPW_RECORD_MIN_FIELDS is 24, so this passes the minimum check.
        let epw = build_short_field_epw(30);
        let parsed = parse_epw_str(&epw).expect("EPW with 30 fields should parse");

        assert!(
            parsed.liquid_precip_m.iter().all(|&v| v == 0.0),
            "absent field 33 must yield liquid_precip_m = 0.0 for every row"
        );
        assert_eq!(parsed.liquid_precip_m.len(), 8760);
    }

    /// When field 33 contains the EPW missing-data sentinel
    /// (999 per EnergyPlus EPW Data Dictionary 26.1 — Field 33 (Liquid Precipitation Depth), \missing 999),
    /// the value is detected and treated as missing data (0.0), and
    /// a `tracing::debug!` is emitted at file level.
    ///
    /// Note: the original report incorrectly cites the sentinel as 9999; the correct
    /// EnergyPlus value is 999 (verified against E+ 26.1 docs).
    /// The threshold `>= 900.0` catches 999 and common sentinel variants.
    #[test]
    fn sentinel_999_in_field_33_treated_as_missing() {
        // Set field 33 of row 100 to the EPW missing-data sentinel for
        // Liquid Precipitation Depth: 999 mm (per E+ IDD \missing 999).
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 100 {
                fields[33] = "999".to_string();
            }
        });
        let parsed = parse_epw_str(&epw).expect("EPW with sentinel 999 should parse");

        let sentinel_row_value = parsed.liquid_precip_m[100];
        assert!(
            sentinel_row_value == 0.0,
            "sentinel 999 in field 33 must be treated as missing; expected 0.0 m, got {sentinel_row_value} m"
        );
    }

    /// When field 33 is present with a parse error (non-numeric),
    /// the code emits a `tracing::warn!` with row number and raw field value,
    /// then substitutes 0.0.
    #[test]
    fn parse_error_in_field_33_warns_and_substitutes_zero() {
        // Inject a non-numeric string into field 33 of row 50.
        let epw = build_synthetic_epw(8760, |row, fields| {
            if row == 50 {
                fields[33] = "N/A".to_string();
            }
        });
        let parsed = parse_epw_str(&epw)
            .expect("EPW with non-numeric field 33 should not error (substitutes 0.0)");

        assert_eq!(
            parsed.liquid_precip_m[50], 0.0,
            "non-numeric field 33 must substitute 0.0 for row 51"
        );
    }

    // -----------------------------------------------------------------------
    // Caller-provided coordinates not silently discarded for EPW files.
    //
    // `parse_weather_with_location` emits a tracing::warn! when the caller
    // supplies non-zero coordinates that differ from the file's embedded
    // location by more than 1.0°. The file's location remains authoritative
    // — coordinates are NOT overridden. Use `parse_weather_override_location`
    // when the file's metadata is known wrong.
    //
    // EnergyPlus Input-Output Reference: WeatherManager.cc emits a warning
    // when the IDF Site:Location coordinates differ from the EPW file's
    // embedded coordinates.
    // -----------------------------------------------------------------------
    #[test]
    fn epw_caller_coordinates_not_silently_discarded() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();

        // Build a synthetic EPW whose LOCATION header embeds Denver, CO (39.74, -104.99).
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let (_dir, path) = write_temp_epw(&epw);

        // Supply Phoenix, AZ coordinates — differ by ~6.3° lat and ~7.1° lon.
        let caller_lat = 33.45_f64;
        let caller_lon = -112.07_f64;
        let caller_tz = -7.0_f64;
        let caller_elev = 331.0_f64;

        let result = crate::weather::parse_weather_with_location(
            &path,
            caller_elev,
            caller_lat,
            caller_lon,
            caller_tz,
        );
        let weather = result.expect("EPW should parse without error");

        // File's embedded location remains authoritative — the caller coordinates
        // are NOT used to override meta. The function warns, not overrides.
        assert!(
            (weather.meta.latitude - 39.74).abs() < 0.001,
            "file latitude should remain authoritative (39.74°); got {}",
            weather.meta.latitude
        );
        assert!(
            (weather.meta.longitude - (-104.99)).abs() < 0.001,
            "file longitude should remain authoritative (-104.99°); got {}",
            weather.meta.longitude
        );
    }

    #[test]
    fn epw_zero_caller_coordinates_skip_check() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();

        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let (_dir, path) = write_temp_epw(&epw);

        // All-zero caller coordinates (no HPXML site data).
        let result = crate::weather::parse_weather_with_location(&path, 0.0, 0.0, 0.0, 0.0);
        let weather = result.expect("EPW should parse without error");

        // File coords are used since caller provided no location.
        assert!((weather.meta.latitude - 39.74).abs() < 0.001);
        assert!((weather.meta.longitude - (-104.99)).abs() < 0.001);
    }

    #[test]
    fn epw_override_location_replaces_all_meta_fields() {
        let epw = build_synthetic_epw(8760, |_row, _fields| {});
        let (_dir, path) = write_temp_epw(&epw);

        // Override with Phoenix, AZ coordinates and elevation.
        let override_lat = 33.45_f64;
        let override_lon = -112.07_f64;
        let override_elev = 331.0_f64;
        let override_tz = -7.0_f64;

        let result = crate::weather::parse_weather_override_location(
            &path,
            override_lat,
            override_lon,
            override_elev,
            override_tz,
        );
        let weather = result.expect("EPW should parse without error");

        // All four meta fields must match the caller-provided override values exactly.
        assert!(
            (weather.meta.latitude - override_lat).abs() < 0.001,
            "latitude: expected {}, got {}",
            override_lat,
            weather.meta.latitude
        );
        assert!(
            (weather.meta.longitude - override_lon).abs() < 0.001,
            "longitude: expected {}, got {}",
            override_lon,
            weather.meta.longitude
        );
        assert!(
            (weather.meta.elevation_m - override_elev).abs() < 0.001,
            "elevation_m: expected {}, got {}",
            override_elev,
            weather.meta.elevation_m
        );
        assert!(
            (weather.meta.timezone_offset_h - override_tz).abs() < 0.001,
            "timezone_offset_h: expected {}, got {}",
            override_tz,
            weather.meta.timezone_offset_h
        );

        // EPW pressure is measured, so the series is `Explicit` and the
        // override leaves the pressure column bitwise untouched: only an
        // elevation-derived series is refilled.
        let direct = parse_epw(&path).expect("EPW parses directly");
        assert_eq!(
            weather.meta.pressure_source,
            crate::weather::PressureSource::Explicit
        );
        assert_eq!(
            weather.pressure_kpa, direct.pressure_kpa,
            "an explicit pressure column is never refilled by a location override"
        );
    }

    // -----------------------------------------------------------------------
    // HOLIDAYS/DAYLIGHT SAVINGS header parsing (T-0030)
    // -----------------------------------------------------------------------

    /// Build a synthetic EPW header block with a custom HOLIDAYS/DAYLIGHT SAVINGS
    /// line. This lets test code vary the `Leap Year Observed` field (A1) without
    /// replicating the entire header template.
    fn build_synthetic_epw_with_holidays(
        rows: usize,
        holidays_header: &str,
        mutator: impl FnMut(usize, &mut [String; 35]),
    ) -> String {
        let epw = build_synthetic_epw(rows, mutator);
        // Replace the default holidays line with the caller's version.
        epw.replacen("HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0", holidays_header, 1)
    }

    #[test]
    fn parse_holidays_daylight_header_yes() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("valid header should parse");
        assert!(parsed.meta.wf_allows_leap_years);
    }

    #[test]
    fn parse_holidays_daylight_header_no() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("valid header should parse");
        assert!(!parsed.meta.wf_allows_leap_years);
    }

    #[test]
    fn parse_holidays_daylight_header_yes_with_dst_dates() {
        // Real EPW files may include DST fields after A1; the parser reads them
        // as a validated fixed-date window rather than discarding them.
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,3/8,11/1",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("header with DST dates should parse");
        assert!(parsed.meta.wf_allows_leap_years);
        assert_eq!(
            parsed.meta.dst_dates,
            WeatherDstDates::Fixed(DstWindow::new(3, 8, 11, 1).expect("a valid window"))
        );
    }

    #[test]
    fn parse_holidays_daylight_header_zero_dates_are_absent() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("a header without DST dates should parse");
        assert_eq!(parsed.meta.dst_dates, WeatherDstDates::Absent);
    }

    #[test]
    fn parse_holidays_daylight_header_named_rule_is_unsupported() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,2nd Sunday in March,1st Sunday in November",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("a named DST rule is kept, not rejected");
        assert_eq!(
            parsed.meta.dst_dates,
            WeatherDstDates::Unsupported("2nd Sunday in March, 1st Sunday in November".to_string())
        );
    }

    #[test]
    fn parse_holidays_daylight_header_non_numeric_month_day_rule_is_unsupported() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,March/12,November/5",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("a non-numeric rule is kept, not rejected");
        assert_eq!(
            parsed.meta.dst_dates,
            WeatherDstDates::Unsupported("March/12, November/5".to_string())
        );
    }

    #[test]
    fn parse_holidays_daylight_header_invalid_numeric_dates_fail_closed() {
        // 2/29 is not a recurring annual boundary, so a numeric pair that is
        // not a valid non-leap calendar window fails the parse rather than
        // silently yielding a window HARES would apply.
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,3/12,2/29",
            |_, _| {},
        );
        let err = parse_epw_str(&epw).expect_err("an invalid numeric window should fail");
        assert!(
            err.to_string().contains("2/29"),
            "the error names the offending date: {err}"
        );
    }

    #[test]
    fn parse_holidays_daylight_header_unrecognised_value_rejected() {
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Maybe,0,0,0",
            |_, _| {},
        );
        let err = parse_epw_str(&epw).expect_err("unrecognised A1 value should fail");
        assert!(
            err.to_string().contains("Maybe"),
            "error should mention the unrecognised value: {err}"
        );
        assert!(
            err.to_string().contains("Yes") || err.to_string().contains("No"),
            "error should mention expected values: {err}"
        );
    }

    #[test]
    fn parse_holidays_daylight_header_missing_a1_rejected() {
        let epw = build_synthetic_epw_with_holidays(8760, "HOLIDAYS/DAYLIGHT SAVINGS", |_, _| {});
        let err = parse_epw_str(&epw).expect_err("missing A1 field should fail");
        assert!(
            err.to_string().contains("A1") || err.to_string().contains("Leap Year"),
            "error should mention the missing field: {err}"
        );
    }

    #[test]
    fn parse_epw_strips_feb29_when_header_says_no_and_8784_rows() {
        // 8784 rows + "No" header → Feb 29 data discarded, resulting in 8760 rows.
        // Every Feb 29 row carries distinctive values in every source
        // column so a misaligned strip fails here, not just the count.
        let epw = build_synthetic_epw_with_holidays(
            8784,
            "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0",
            |_, fields| {
                if fields[1] == "2" && fields[2] == "29" {
                    for (index, value) in [
                        (6, "40.0"),
                        (7, "5.0"),
                        (8, "60.0"),
                        (9, "100000.0"),
                        (12, "301.0"),
                        (13, "101.0"),
                        (14, "201.0"),
                        (15, "51.0"),
                        (20, "181.0"),
                        (21, "4.5"),
                        (23, "5.0"),
                        (33, "1.0"),
                    ] {
                        fields[index] = value.to_string();
                    }
                }
            },
        );
        let parsed = parse_epw_str(&epw).expect("8784+No EPW should parse");
        assert_eq!(
            parsed.len(),
            8760,
            "Feb 29 stripped: expected 8760 rows, got {}",
            parsed.len()
        );
        let expected_sky =
            compute_sky_temp_c(300.0, 20.0, 10.0, 50.0, 4.0, SkyTempModel::default());
        for (name, column, expected) in [
            ("dry bulb", &parsed.dry_bulb_c, 20.0),
            ("dew point", &parsed.dew_point_c, 10.0),
            ("relative humidity", &parsed.rel_humidity_pct, 50.0),
            ("pressure", &parsed.pressure_kpa, 101.325),
            ("GHI", &parsed.ghi_w_m2, 100.0),
            ("DNI", &parsed.dni_w_m2, 200.0),
            ("DHI", &parsed.dhi_w_m2, 50.0),
            ("wind speed", &parsed.wind_speed_m_s, 3.5),
            ("wind direction", &parsed.wind_dir_deg, 180.0),
            ("opaque sky cover", &parsed.opaque_sky_cover, 4.0),
            (
                "horizontal infrared",
                &parsed.horizontal_infrared_w_m2,
                300.0,
            ),
            ("sky temperature", &parsed.sky_temp_c, expected_sky),
            ("ground temperature", &parsed.ground_temp_c, 20.0),
            ("liquid precipitation", &parsed.liquid_precip_m, 0.0),
        ] {
            assert_eq!(column.len(), 8760, "{name} stays aligned with the rows");
            assert!(
                column
                    .iter()
                    .all(|value| value.to_bits() == expected.to_bits()),
                "{name} keeps no Feb 29 row's distinctive value"
            );
        }
        assert_eq!(parsed.stamps.len(), 8760);
        assert!(!parsed.stamps.iter().any(|stamp| stamp.is_feb29()));
        assert!(
            !parsed.meta.wf_allows_leap_years,
            "meta should report leap years not allowed"
        );
        // monthly_day_counts(false) should report 28 days for February.
        let day_counts = monthly_day_counts(false);
        assert_eq!(day_counts[1], 28);
    }

    #[test]
    fn parse_epw_honours_feb29_when_header_says_yes_and_8784_rows() {
        // 8784 rows + "Yes" header → Feb 29 data honoured.
        let epw = build_synthetic_epw_with_holidays(
            8784,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("8784+Yes EPW should parse");
        assert_eq!(
            parsed.len(),
            8784,
            "Feb 29 honoured: expected 8784 rows, got {}",
            parsed.len()
        );
        assert!(parsed.meta.wf_allows_leap_years);
        let day_counts = monthly_day_counts(true);
        assert_eq!(day_counts[1], 29);
    }

    #[test]
    fn epw_8760_yes_no_change() {
        // 8760 rows + "Yes" header → normal year, no Feb 29 to strip.
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("8760+Yes EPW should parse");
        assert_eq!(parsed.len(), 8760);
        assert!(parsed.meta.wf_allows_leap_years);
    }

    #[test]
    fn epw_8760_no_no_change() {
        // 8760 rows + "No" header → normal year, no stripping needed.
        let epw = build_synthetic_epw_with_holidays(
            8760,
            "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0",
            |_, _| {},
        );
        let parsed = parse_epw_str(&epw).expect("8760+No EPW should parse");
        assert_eq!(parsed.len(), 8760);
        assert!(!parsed.meta.wf_allows_leap_years);
    }

    #[test]
    fn design_conditions_from_heating_cooling_sections() {
        // Denver TMY3 EPW header line 2 with ASHRAE Heating/Cooling sections
        // and trailing Extremes. Verify parser extracts the 99.6% heating DB
        // (-17.4°C) and 0.4% cooling DB (34.6°C) from the ASHRAE sections,
        // not the record extremes (-29.9°C / 40.5°C).
        let header = concat!(
            "DESIGN CONDITIONS,1,Climate Design Data 2009 ASHRAE Handbook,,",
            "Heating,12,-17.4,-14,-21.5,0.7,-11.7,-18.9,0.9,-6.9,14.1,1.8,12,2.4,3.3,160,",
            "Cooling,7,15.2,34.6,15.7,33.2,15.6,31.8,15.4,18.3,27.3,17.6,27,17,26.5,4.2,80,16,14,19.9,15.2,13.2,19.7,14.1,12.3,19.6,58.3,27,55.9,26.9,53.8,26.3,722,",
            "Extremes,11.9,10.4,8.8,20.7,-22.7,37.1,2.8,1.3,-24.7,38,-26.3,38.8,-27.9,39.5,-29.9,40.5"
        );

        let dc = parse_design_conditions(header).expect("should parse design conditions");
        assert!(
            (dc.heating_design_db_c - (-17.4)).abs() < 0.01,
            "expected heating design -17.4°C, got {}°C",
            dc.heating_design_db_c
        );
        assert!(
            (dc.cooling_design_db_c - 34.6).abs() < 0.01,
            "expected cooling design 34.6°C, got {}°C",
            dc.cooling_design_db_c
        );
    }

    #[test]
    fn design_conditions_falls_back_to_extremes() {
        // Synthetic EPW header without Heating/Cooling sections — only
        // Extremes. Parser should fall back to min of extreme lows and
        // max of extreme highs.
        //
        // Values chosen so the parameters-mixing toggle bug (low/high
        // alternation across non-dry-bulb parameters) would produce
        // incorrect results if the toggle were the *only* path. The
        // Extremes fallback uses the same toggle as before, but this
        // test verifies that the fallback path is reached and produces
        // the expected min/max of the given values.
        let header = concat!(
            "DESIGN CONDITIONS,1,Climate Design Data 2009 ASHRAE Handbook,,",
            "Extremes,-25.0,42.0,-22.0,40.0,-28.0,44.0"
        );

        let dc = parse_design_conditions(header).expect("should parse from extremes");
        assert!(
            (dc.heating_design_db_c - (-28.0)).abs() < 0.01,
            "fallback heating should be min of lows (-28.0), got {}°C",
            dc.heating_design_db_c
        );
        assert!(
            (dc.cooling_design_db_c - 44.0).abs() < 0.01,
            "fallback cooling should be max of highs (44.0), got {}°C",
            dc.cooling_design_db_c
        );
    }

    #[test]
    fn design_conditions_prefers_heating_cooling_over_extremes() {
        // When both ASHRAE Heating/Cooling sections and an Extremes section
        // are present with deliberately different values, the parser must
        // prefer the Heating/Cooling values.
        let header = concat!(
            "DESIGN CONDITIONS,1,any source,,",
            "Heating,1,-10.0,X,",
            "Cooling,1,X,30.0,X,",
            "Extremes,-25.0,45.0"
        );

        let dc = parse_design_conditions(header).expect("should parse from Heating/Cooling");
        assert!(
            (dc.heating_design_db_c - (-10.0)).abs() < 0.01,
            "should use Heating section -10.0°C, not Extremes -25.0, got {}°C",
            dc.heating_design_db_c
        );
        assert!(
            (dc.cooling_design_db_c - 30.0).abs() < 0.01,
            "should use Cooling section 30.0°C, not Extremes 45.0, got {}°C",
            dc.cooling_design_db_c
        );
    }

    #[test]
    fn design_conditions_none_when_empty_line() {
        assert!(
            parse_design_conditions("").is_none(),
            "empty line yields None"
        );
        assert!(
            parse_design_conditions("DESIGN CONDITIONS,0").is_none(),
            "design conditions with 0 count yields None"
        );
    }

    /// The const month tables reproduce chrono's own day-of-year on both
    /// calendars, and an invalid (month, day) fails exactly as the
    /// `NaiveDate` lookup did.
    #[test]
    fn month_table_day_of_year_matches_chrono() {
        use chrono::Datelike;

        for is_leap in [false, true] {
            let reference = if is_leap { 2020 } else { 2021 };
            let lengths = if is_leap {
                [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
            } else {
                [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
            };
            for month in 1..=12u32 {
                let length = lengths[(month - 1) as usize];
                for day in 1..=length {
                    let expected = chrono::NaiveDate::from_ymd_opt(reference, month, day)
                        .expect("a real date")
                        .ordinal();
                    assert_eq!(
                        super::day_of_year(month, day, is_leap).expect("a valid date"),
                        expected,
                        "{month}/{day} leap={is_leap}"
                    );
                }
                let invalid = length + 1;
                let err = super::day_of_year(month, invalid, is_leap)
                    .expect_err("the day past the month's length is invalid");
                assert_eq!(
                    err.to_string(),
                    format!(
                        "validation error: invalid calendar date for interpolation: \
                         month={month}, day={invalid}"
                    )
                );

                let anchors = if is_leap {
                    &super::MID_MONTH_ANCHOR_LEAP
                } else {
                    &super::MID_MONTH_ANCHOR_NON_LEAP
                };
                let expected_mid = f64::from(
                    chrono::NaiveDate::from_ymd_opt(reference, month, 15)
                        .expect("day 15 exists in every month")
                        .ordinal(),
                );
                assert_eq!(
                    anchors[(month - 1) as usize].to_bits(),
                    expected_mid.to_bits(),
                    "mid-month anchor for month={month} leap={is_leap}"
                );
            }
        }
    }
}
