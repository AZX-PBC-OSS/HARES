//! Weather data processing and time-series handling.

use std::io::BufRead;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use chrono::Datelike;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// Re-export from hares-types for use in this crate's fallback logic.
use hares_types::DEFAULT_GROUND_ALBEDO;
use hares_types::DstWindow;

use crate::epw::DesignConditions;
use crate::epw::{SkyTempModel, compute_sky_temp_c};

/// Supported weather input formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeatherFormat {
    /// EnergyPlus Weather file (.epw), hourly data.
    Epw,
    /// NREL NSRDB PSM3 file (.csv), SAM CSV format at 5/15/30/60-min resolution.
    /// Reference: <https://developer.nlr.gov/docs/solar/nsrdb/psm3-2-2-download/>
    Psm3,
    /// ResStock simplified 8-column CSV (AMY 2018, etc.).
    /// Contains only dry bulb, RH, wind, and solar -- missing pressure, dew point,
    /// infrared, sky cover, and precipitation, which are estimated at parse time.
    ResStockCsv,
    /// NREL TMY3 CSV file, hourly data (8760 rows for standard year).
    /// Reference: Wilcox & Marion (2008), NREL/TP-581-43156.
    /// <https://docs.nlr.gov/docs/fy08osti/43156.pdf>
    Tmy3,
    /// File-free external weather: per-tick values and a site climate
    /// summary, with no weather document read.
    External,
}

/// Whether the run treats the weather file as a typical (TMY-style) year
/// or an actual one: EnergyPlus's RunPeriod "Treat Weather as Actual",
/// which defaults to No (`idd/Energy+.idd.in:1480-1484`).
///
/// `Typical`: the file's month, day and hour address the records
/// whatever the stamps' years; a run past Dec 31 wraps to Jan 1 of the
/// file (wrap by day of year); a run year's Feb 29 uses the file's Feb
/// 29 records when it has them and is not simulated when it does not
/// (`WeatherManager.cc:2816-2828`).
///
/// `Actual`: the run's first and last steps must lie inside the file's
/// own dated records, and a run that includes a Feb 29 the file has no
/// records for is fatal (`WeatherManager.cc:888-899, 2832-2836,
/// 904-926, 990`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeatherYear {
    /// The file is a typical (TMY-style) year: month, day and hour
    /// address the records whatever their years, runs wrap by day of
    /// year, and a Feb 29 the file lacks is not simulated. The default
    /// (EnergyPlus's "Treat Weather as Actual" = No).
    #[default]
    Typical,
    /// The file is an actual year: the run must lie inside the file's
    /// own dated records.
    Actual,
}

impl WeatherYear {
    /// Whether the run skips Feb 29 days over this file: the typical
    /// rule with a file that carries no Feb 29 records. EnergyPlus
    /// simulates such a leap year as a 365-day year, skipping every Feb
    /// 29 record met in a non-leap run year and the missing one in a
    /// leap one (`WeatherManager.cc:2816-2828`, the condition at
    /// `:2817`; HARES follows it for weather and schedules, with
    /// calendar day types).
    #[must_use]
    pub fn skips_feb29(self, file: &WeatherTimeSeries) -> bool {
        matches!(self, Self::Typical) && !file.has_feb29()
    }
}

/// A weather file's declared data period (the EPW DATA PERIODS header's
/// start and end day/month; the count-derived period for formats without
/// the header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPeriod {
    pub start_month: u32,
    pub start_day: u32,
    pub end_month: u32,
    pub end_day: u32,
}

impl DataPeriod {
    /// A complete year: Jan 1 to Dec 31, the period every weather file a
    /// HARES run reads must declare.
    #[must_use]
    pub const fn complete_year() -> Self {
        Self {
            start_month: 1,
            start_day: 1,
            end_month: 12,
            end_day: 31,
        }
    }

    /// Whether the period covers the complete year, Jan 1 to Dec 31.
    #[must_use]
    pub const fn is_complete_year(&self) -> bool {
        self.start_month == 1 && self.start_day == 1 && self.end_month == 12 && self.end_day == 31
    }
}

impl std::fmt::Display for DataPeriod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{} to {}/{}",
            self.start_month, self.start_day, self.end_month, self.end_day
        )
    }
}

/// One weather record's dated stamp, as the file states it: the year,
/// month and day of the record's date, the file's own hour field, and
/// the file's own minute field. The stamps are the file's own dates:
/// an actual-year run is checked against them.
///
/// The hour field keeps the file's convention: EPW, TMY3 and the
/// ResStock CSV state 1..=24 (hour-ending; 24 is the day's last hour),
/// PSM3 states 0..=23 (hour-beginning).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordStamp {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

impl RecordStamp {
    /// The stamp's date.
    #[must_use]
    pub fn date(&self) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(self.year, u32::from(self.month), u32::from(self.day))
            .unwrap_or_else(|| {
                chrono::NaiveDate::from_ymd_opt(2000, 1, 1).expect("a valid fallback date")
            })
    }

    /// Whether the stamp is a Feb 29.
    #[must_use]
    pub fn is_feb29(&self) -> bool {
        self.month == 2 && self.day == 29
    }

    /// Evaluates the raw stamp fields as a naive datetime: the date at
    /// midnight plus the hour (24 ends the day at the next midnight) and
    /// minute (minute 60 names the end of the stamped hour rather than adding
    /// another hour).
    ///
    /// This method interprets only the raw [`RecordStamp`] fields without
    /// applying a format's [`StampConvention`]. For a series record's true
    /// absolute instant, including EPW's sub-hourly closing-minute convention
    /// where `hour = 1, minute = 15` denotes `00:15`, use
    /// [`WeatherTimeSeries::record_stamp_datetime`].
    #[must_use]
    pub fn stamp_datetime(&self) -> Option<chrono::NaiveDateTime> {
        let minute = if self.minute == 60 { 0 } else { self.minute };
        self.date()
            .and_hms_opt(0, 0, 0)?
            .checked_add_signed(chrono::Duration::hours(i64::from(self.hour)))?
            .checked_add_signed(chrono::Duration::minutes(i64::from(minute)))
    }
}

/// Detect the weather file format from its path extension and (for CSV) header content.
///
/// - `.epw` extension maps to [`WeatherFormat::Epw`].
/// - `.csv` extension triggers header sniffing:
///   - **PSM3**: line 1 starts with `Source` and has 10+ fields; line 3 contains
///     `Year`, `Month`, `Day`, `Hour`, `Minute` and at least one of `GHI`/`DNI`/`DHI`.
///   - **TMY3**: line 2 contains `Date (MM/DD/YYYY)`, `Time (HH:MM)`, and at least
///     one of `GHI (W/m^2)` / `DNI (W/m^2)` / `DHI (W/m^2)`.
///   - **ResStock CSV**: line 1 contains both `Dry Bulb Temperature` and
///     `Global Horizontal Radiation` (case-insensitive).
/// - Other extensions produce an error listing supported formats.
pub fn detect_weather_format(path: impl AsRef<Path>) -> Result<WeatherFormat, WeatherError> {
    let path = path.as_ref();
    detect_weather_format_with(path, || {
        let lines = read_header_lines(path, 3)?;
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        sniff_csv_format(&refs)
    })
}

/// Detect the format of in-memory weather content whose path (extension)
/// and first lines are already known: the content twin of
/// [`detect_weather_format`], sharing its sniffing rule so the two never
/// diverge. [`ParsedWeather::parse`] reads a weather file's bytes once and
/// calls this rather than re-reading the file.
///
/// [`ParsedWeather::parse`]: crate::ParsedWeather::parse
pub(crate) fn detect_weather_format_from_str(
    path: &Path,
    contents: &str,
) -> Result<WeatherFormat, WeatherError> {
    detect_weather_format_with(path, || {
        let lines: Vec<&str> = contents.lines().take(3).collect();
        sniff_csv_format(&lines)
    })
}

/// The one format decision both detection entry points share: the path's
/// extension names the family (`.epw` is EPW; `.csv` sniffs the header
/// through `sniff_csv`), and any other extension is the unsupported error
/// before the file is touched. The CSV sniffer is lazy so an `.epw` or an
/// unsupported extension opens no file.
fn detect_weather_format_with(
    path: &Path,
    sniff_csv: impl FnOnce() -> Result<WeatherFormat, WeatherError>,
) -> Result<WeatherFormat, WeatherError> {
    match weather_extension(path)? {
        WeatherExtension::Epw => Ok(WeatherFormat::Epw),
        WeatherExtension::Csv => sniff_csv(),
    }
}

/// The path extensions weather parsing accepts.
pub(crate) enum WeatherExtension {
    Epw,
    Csv,
}

/// Validate the path extension without touching the file.
/// `ParsedWeather::parse` uses this before its single read so an
/// unsupported path retains the public parser's error precedence.
pub(crate) fn weather_extension(path: &Path) -> Result<WeatherExtension, WeatherError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "epw" => return Ok(WeatherExtension::Epw),
        "csv" => return Ok(WeatherExtension::Csv),
        _ => {}
    }
    let ext_display = if ext.is_empty() {
        "(none)".to_string()
    } else {
        format!(".{ext}")
    };
    Err(WeatherError::Parse(format!(
        "unsupported weather file extension {ext_display}; supported formats: .epw, .csv (PSM3/TMY3/ResStock)"
    )))
}

/// The file's first `max` lines, CRLF-stripped, mapping I/O errors.
fn read_header_lines(path: &Path, max: usize) -> Result<Vec<String>, WeatherError> {
    let file = std::fs::File::open(path).map_err(|source| WeatherError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut lines = Vec::new();
    for line in std::io::BufReader::new(file).lines().take(max) {
        lines.push(line.map_err(|source| WeatherError::Io {
            path: path.display().to_string(),
            source,
        })?);
    }
    Ok(lines)
}

/// Detect whether a CSV's first lines are PSM3, TMY3, or ResStock format.
/// A branch that needs a line the content does not carry reports the
/// missing-line parse error.
fn sniff_csv_format(lines: &[&str]) -> Result<WeatherFormat, WeatherError> {
    let line1 = lines.first().copied().ok_or_else(|| missing_line(1))?;
    let fields: Vec<&str> = line1.split(',').collect();

    // PSM3: line 1 starts with "Source" and has 10+ fields.
    let looks_like_psm3_line1 = fields.first().is_some_and(|f| {
        f.trim()
            .trim_start_matches('\u{FEFF}')
            .eq_ignore_ascii_case("Source")
    }) && fields.len() >= 10;

    if looks_like_psm3_line1 {
        // Line 2: field values -- skip (we only need lines 1 and 3 for detection).
        let _line2 = lines.get(1).copied().ok_or_else(|| missing_line(2))?;

        // Line 3: column names -- must contain temporal and at least one solar column.
        let line3 = lines.get(2).copied().ok_or_else(|| missing_line(3))?;
        let cols: Vec<&str> = line3.split(',').map(str::trim).collect();
        let has = |name: &str| cols.iter().any(|c| c.eq_ignore_ascii_case(name));

        let has_temporal =
            has("Year") && has("Month") && has("Day") && has("Hour") && has("Minute");
        let has_solar = has("GHI") || has("DNI") || has("DHI");

        if has_temporal && has_solar {
            return Ok(WeatherFormat::Psm3);
        }
    }

    // ResStock: detectable from line 1 alone.
    if crate::resstock_csv::is_resstock_csv_header(line1) {
        return Ok(WeatherFormat::ResStockCsv);
    }

    // TMY3: line 1 is station metadata; line 2 is the column header.
    // The column header contains "Date (MM/DD/YYYY)" and solar columns.
    let line2 = lines.get(1).copied().ok_or_else(|| missing_line(2))?;
    if crate::tmy3::is_tmy3_column_header(line2) {
        return Ok(WeatherFormat::Tmy3);
    }

    Err(WeatherError::Parse(
        "CSV file does not appear to be PSM3/SAM, TMY3, or ResStock format; \
         expected NSRDB header, TMY3 column header, or ResStock columns"
            .to_string(),
    ))
}

/// The parse error a header-sniffing branch reports when the content has
/// fewer lines than it needs.
fn missing_line(line_num: usize) -> WeatherError {
    WeatherError::Parse(format!(
        "CSV file has fewer than {line_num} lines; cannot detect format"
    ))
}

/// A non-empty run of ASCII digits as a `u32`, `None` when the slice is
/// empty or holds a non-digit: the fixed-width timestamp fast paths'
/// primitive, so the parsers share one digit reader.
pub(crate) fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

/// Reads a weather file's header metadata with no data row read: the
/// format's own header (EPW's LOCATION line, the PSM3 field names and
/// values, the TMY3 station header), the same header functions the full
/// parsers call. A ResStock CSV has no embedded location, so its metadata
/// is the no-location placeholder its full parser starts from. The
/// fleet's alignment pre-pass reads a home's weather metadata through
/// this, before any home is parsed; the site-location resolution reads
/// only the location fields, which every header carries.
///
/// # Errors
///
/// [`WeatherError`] when the format is not supported, the file is
/// unreadable, or the header is malformed.
pub fn read_weather_meta(path: impl AsRef<Path>) -> Result<WeatherMeta, WeatherError> {
    let path = path.as_ref();
    match detect_weather_format(path)? {
        WeatherFormat::Epw => crate::epw::read_meta(path),
        WeatherFormat::Psm3 => crate::psm3::read_meta(path),
        WeatherFormat::Tmy3 => crate::tmy3::read_meta(path),
        WeatherFormat::ResStockCsv => Ok(WeatherMeta {
            location: String::new(),
            latitude: 0.0,
            longitude: 0.0,
            timezone_offset_h: 0.0,
            elevation_m: 0.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: RecordLabel::IntervalEnd,
            stamp_convention: StampConvention::Standard,
            data_period: DataPeriod::complete_year(),
            has_embedded_location: false,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: PressureSource::ElevationDerived,
            timezone_source: crate::WeatherTimezoneSource::Placeholder,
        }),
        WeatherFormat::External => Err(WeatherError::Validation(
            "external weather has no weather file header".to_string(),
        )),
    }
}

/// Parse a weather file, auto-detecting the format from its extension and header.
///
/// Supported formats:
/// - **EPW** (`.epw`): EnergyPlus Weather files, hourly data.
/// - **PSM3** (`.csv`): NREL NSRDB SAM CSV files at 5/15/30/60-min resolution.
/// - **TMY3** (`.csv`): NREL TMY3 CSV files, hourly data.
/// - **ResStock CSV** (`.csv`): ResStock simplified 8-column CSV files.
///
/// Format detection is performed by [`detect_weather_format`], then the file is
/// dispatched to the appropriate parser.
pub fn parse_weather(path: impl AsRef<Path>) -> Result<WeatherTimeSeries, WeatherError> {
    let path = path.as_ref();
    match detect_weather_format(path)? {
        WeatherFormat::Epw => crate::epw::parse_epw(path),
        WeatherFormat::Psm3 => crate::psm3::parse_psm3(path),
        WeatherFormat::Tmy3 => crate::tmy3::parse_tmy3(path),
        WeatherFormat::ResStockCsv => {
            // Default to sea-level elevation and equator when called through the
            // generic interface. Callers who know the site location should use
            // `parse_resstock_csv` or `parse_weather_with_location` directly.
            tracing::warn!(
                "ResStock CSV parsed with default sea-level elevation and equator location; \
                 use parse_weather_with_location for correct pressure and solar calculations"
            );
            crate::resstock_csv::parse_resstock_csv(path, 0.0, 0.0, 0.0, 0.0)
        }
        WeatherFormat::External => Err(WeatherError::Validation(
            "external weather has no weather file to parse".to_string(),
        )),
    }
}

/// Parse a weather file with a known site elevation.
///
/// Behaves identically to [`parse_weather`] for EPW and PSM3 formats
/// (which carry their own elevation metadata). For ResStock CSV files,
/// the provided `elevation_m` is used to estimate atmospheric pressure
/// via the ISA standard atmosphere model, and lat/lon/tz default to 0.0.
pub fn parse_weather_with_elevation(
    path: impl AsRef<Path>,
    elevation_m: f64,
) -> Result<WeatherTimeSeries, WeatherError> {
    parse_weather_with_location(path, elevation_m, 0.0, 0.0, 0.0)
}

/// Parse a weather file with full site location metadata.
///
/// Behaves identically to [`parse_weather`] for EPW and PSM3 formats
/// (which carry their own location metadata). For ResStock CSV files,
/// `elevation_m`, `latitude`, `longitude`, and `timezone_offset_h` are used
/// to populate [`WeatherMeta`] for downstream solar and pressure calculations.
///
/// When caller-provided coordinates are non-zero and differ from the file's
/// embedded location by more than 1.0°, a [`tracing::warn!`] is emitted
/// but the file's embedded location remains authoritative. Use
/// [`parse_weather_override_location`] when the file's metadata is known
/// wrong and must be replaced.
///
/// The 1.0° threshold follows EnergyPlus precedent — EnergyPlus's
/// WeatherManager.cc emits a warning for any coordinate difference between
/// the IDF `Site:Location` and the weather file's embedded coordinates.
pub fn parse_weather_with_location(
    path: impl AsRef<Path>,
    elevation_m: f64,
    latitude: f64,
    longitude: f64,
    timezone_offset_h: f64,
) -> Result<WeatherTimeSeries, WeatherError> {
    let path = path.as_ref();
    let result = match detect_weather_format(path)? {
        WeatherFormat::Epw => crate::epw::parse_epw(path),
        WeatherFormat::Psm3 => crate::psm3::parse_psm3(path),
        WeatherFormat::Tmy3 => crate::tmy3::parse_tmy3(path),
        WeatherFormat::ResStockCsv => crate::resstock_csv::parse_resstock_csv(
            path,
            elevation_m,
            latitude,
            longitude,
            timezone_offset_h,
        ),
        WeatherFormat::External => Err(WeatherError::Validation(
            "external weather has no weather file to parse".to_string(),
        )),
    }?;

    // Coordinate mismatch warning for formats with embedded location metadata.
    // EnergyPlus WeatherManager.cc emits a warning when the IDF Site:Location
    // coordinates differ from the EPW file's embedded location; HARES mirrors
    // this. When caller coordinates are all zero (no HPXML site data provided),
    // the check is skipped — the file is the sole source of location.
    let has_caller_coords = latitude.abs() + longitude.abs() > 0.0;
    if has_caller_coords {
        let lat_diff = (result.meta.latitude - latitude).abs();
        let lon_diff = (result.meta.longitude - longitude).abs();
        if lat_diff > 1.0 || lon_diff > 1.0 {
            tracing::warn!(
                file_location = %result.meta.location,
                file_latitude = result.meta.latitude,
                file_longitude = result.meta.longitude,
                caller_latitude = latitude,
                caller_longitude = longitude,
                "weather file location ({:.4}°, {:.4}°) differs from caller-provided site \
                 location ({:.4}°, {:.4}°) by more than 1.0°; \
                 the file's embedded location will be used",
                result.meta.latitude,
                result.meta.longitude,
                latitude,
                longitude,
            );
        }
    }

    Ok(result)
}

/// The one fail-closed latitude check every weather parser and the location
/// override share: finite and within the physical latitude range, with the
/// error naming the field and its bounds.
pub(crate) fn validate_latitude_deg(
    latitude_deg: f64,
    field_name: &str,
) -> Result<(), WeatherError> {
    if !crate::site_location::is_valid_latitude_deg(latitude_deg) {
        return Err(WeatherError::Validation(format!(
            "{field_name} must be finite and within [{}, {}] degrees, got {latitude_deg}",
            crate::site_location::LATITUDE_MIN_DEG,
            crate::site_location::LATITUDE_MAX_DEG,
        )));
    }
    Ok(())
}

/// The one fail-closed longitude check every weather parser and the location
/// override share: finite and within the physical longitude range, with the
/// error naming the field and its bounds.
pub(crate) fn validate_longitude_deg(
    longitude_deg: f64,
    field_name: &str,
) -> Result<(), WeatherError> {
    if !crate::site_location::is_valid_longitude_deg(longitude_deg) {
        return Err(WeatherError::Validation(format!(
            "{field_name} must be finite and within [{}, {}] degrees, got {longitude_deg}",
            crate::site_location::LONGITUDE_MIN_DEG,
            crate::site_location::LONGITUDE_MAX_DEG,
        )));
    }
    Ok(())
}

/// The fail-closed coordinate check shared by entry points that consume
/// caller-supplied latitude and longitude as site metadata.
pub(crate) fn validate_coordinates(latitude: f64, longitude: f64) -> Result<(), WeatherError> {
    validate_latitude_deg(latitude, "latitude")?;
    validate_longitude_deg(longitude, "longitude")?;
    Ok(())
}

/// The one fail-closed UTC-offset check every weather parser and the location
/// override share: finite and within the physical standard-time range, with
/// the error naming the field and its bounds.
pub(crate) fn validate_timezone_offset_h(
    timezone_offset_h: f64,
    field_name: &str,
) -> Result<(), WeatherError> {
    if !crate::site_location::is_valid_utc_offset_h(timezone_offset_h) {
        return Err(WeatherError::Validation(format!(
            "{field_name} must be finite and within [{}, {}] hours, got {timezone_offset_h}",
            crate::site_location::UTC_OFFSET_MIN_H,
            crate::site_location::UTC_OFFSET_MAX_H,
        )));
    }
    Ok(())
}

/// The one fail-closed elevation check the weather parsers and the location
/// override share: finite and within the physical range, with the error naming
/// the field and its bounds. A declared elevation outside the range cannot be
/// trusted to produce a physical ISA pressure, so it is rejected at the parse
/// boundary rather than silently clamped.
pub(crate) fn validate_elevation_m(elevation_m: f64, field_name: &str) -> Result<(), WeatherError> {
    if !crate::site_location::is_valid_elevation_m(elevation_m) {
        return Err(WeatherError::Validation(format!(
            "{field_name} must be finite and within [{}, {}] m, got {elevation_m}",
            crate::site_location::ELEVATION_MIN_M,
            crate::site_location::ELEVATION_MAX_M,
        )));
    }
    Ok(())
}

/// Parse a weather file and override its embedded location metadata with
/// caller-supplied values.
///
/// Use when the file's embedded latitude, longitude, elevation, or timezone
/// are known to be incorrect and must be replaced with the HPXML/IDF site
/// data. For the standard path (emit a warning on mismatch but keep the
/// file's location authoritative), use [`parse_weather_with_location`].
///
/// Parses the file via [`parse_weather`] (auto-detecting format), then
/// replaces `meta.latitude`, `meta.longitude`, `meta.elevation_m`, and
/// `meta.timezone_offset_h` with the caller-provided values. A series whose
/// [`PressureSource`] is [`PressureSource::ElevationDerived`] has its
/// `pressure_kpa` refilled at the new elevation; an explicit pressure column
/// is left bitwise untouched.
///
/// # Errors
///
/// [`WeatherError::Validation`] when a coordinate, timezone offset, or
/// elevation is not finite or is outside its physical range.
pub fn parse_weather_override_location(
    path: impl AsRef<Path>,
    latitude: f64,
    longitude: f64,
    elevation_m: f64,
    timezone_offset_h: f64,
) -> Result<WeatherTimeSeries, WeatherError> {
    validate_coordinates(latitude, longitude)?;
    validate_timezone_offset_h(timezone_offset_h, "timezone_offset_h")?;
    validate_elevation_m(elevation_m, "elevation_m")?;
    let mut weather = parse_weather(path)?;
    weather.meta.latitude = latitude;
    weather.meta.longitude = longitude;
    weather.meta.elevation_m = elevation_m;
    weather.meta.timezone_offset_h = timezone_offset_h;
    // A series whose pressure was synthesized from elevation must be refilled
    // at the new elevation; an explicit (measured or caller-supplied) pressure
    // column is authoritative and stays bitwise untouched.
    if weather.meta.pressure_source == PressureSource::ElevationDerived {
        weather
            .pressure_kpa
            .fill(hares_physics::air_properties::standard_pressure_kpa(
                elevation_m,
            ));
    }
    Ok(weather)
}

/// The timestamp convention of a weather file's records: which end of the
/// interval a record's stamp labels.
///
/// EPW, TMY3 and ResStock CSV stamp a record at its interval's end: a
/// record stamped `h` covers `(h - 1 h, h]`. PSM3 stamps a record at its
/// interval's start: a record stamped `t` covers `[t, t + interval)`, so
/// an hourly PSM3 record stamped `t` is the record of the hour ending
/// `t + 1 h`.
///
/// EnergyPlus reads every format's records as the hours they cover: the
/// hourly file's 24 records are hours 1 to 24 of the day, and a record's
/// value is reached at the end of its hour (Input Output Reference,
/// "Weather Data Hourly Interpolation",
/// `doc/input-output-reference/src/weather-data/weather-data-hourly-interpolation.tex`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordLabel {
    /// A record's stamp labels its interval's end: the record covers
    /// `(stamp - interval, stamp]`.
    IntervalEnd,
    /// A record's stamp labels its interval's start: the record covers
    /// `[stamp, stamp + interval)`.
    IntervalStart,
}

/// How a [`RecordStamp`]'s hour and minute fields map to an absolute clock
/// instant.
///
/// ResStock CSV, TMY3, PSM3, and synthetic series store direct clock fields
/// whose absolute instant is `date + hour * 1 h + (minute % 60) * 1 min`.
/// EPW instead stamps sub-hourly closing minutes inside the 1..=24 hour that
/// contains the interval: `hour = 1, minute = 15` closes `(00:00, 00:15]` at
/// `00:15`, whereas `hour = 1, minute = 60` (or `0`) closes the hour at
/// `01:00`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StampConvention {
    /// Direct clock fields (`date + hour + minute`, with minute 60 as the top
    /// of the stamped hour): ResStock CSV, TMY3, PSM3, and synthetic series.
    #[default]
    Standard,
    /// EPW closing-minute convention: `minute` in `1..=59` closes a sub-hourly
    /// interval inside `hour - 1`, while `minute` `0` or `60` closes `hour`.
    EpwClosingMinute,
}

/// Which hour's record the run's first hour interpolates from, when the
/// weather file is hourly and the run's step is shorter than an hour.
///
/// EnergyPlus Input Output Reference, RunPeriod, "First Hour Interpolation
/// Starting Values"
/// (`doc/input-output-reference/src/overview/group-location-climate-weather-file-access.tex:717-721`):
/// `Hour24` (the default) interpolates the first hour from hour 24 of the
/// first day; `Hour1` from hour 1. The option only affects the first hour
/// of the first day in the entire run period; the code sets the previous
/// hour's record from it once per environment
/// (`WeatherManager.cc:3050-3056`), for every field, solar included. The
/// same interpolation is used for repeated warm-up days
/// (`idd/Energy+.idd.in:1488`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstHour {
    /// Interpolate the run's first hour from hour 24 of the run's first
    /// day (EnergyPlus's default).
    #[default]
    Hour24,
    /// Interpolate the run's first hour from hour 1 of the run's first day.
    Hour1,
}

/// One weather field's interpolation method over an hourly file at a step
/// shorter than an hour, as EnergyPlus's interpolation loop computes it
/// (`WeatherManager.cc:3093-3121`). One exhaustive match over
/// [`WeatherField`] chooses the method; see
/// `docs/PHYSICS_DECISIONS.md`'s weather section for the field table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterpMethod {
    /// Linear last-hour interpolation between the previous hour's record
    /// and this hour's, evaluated for the step's end: dry bulb, dew point,
    /// relative humidity, pressure, wind speed, opaque sky cover,
    /// horizontal infrared (`WeatherManager.cc:3093-3105`).
    LastHour,
    /// The last-hour interpolation on the circle, shortest arc
    /// (`interpolateWindDirection`, `WeatherManager.cc:3174-3188`): wind
    /// direction.
    LastHourCircular,
    /// The last-hour interpolated depth divided by the steps per hour:
    /// liquid precipitation (`WeatherManager.cc:3119-3120`).
    LastHourDivided,
    /// The hour's record held across its steps: ground temperature (a
    /// monthly site series, not a weather-file hourly field in EnergyPlus)
    /// and surface albedo (EnergyPlus drops the file's albedo; holding the
    /// hour's record is a HARES choice).
    HourHold,
    /// EnergyPlus's solar midpoint interpolation: GHI, DNI and DHI
    /// (`WeatherManager.cc:8343-8375`, `:3107-3117`).
    SolarMidpoint,
    /// Recomputed from the step's interpolated inputs, never interpolated
    /// itself: sky temperature (`calcSky`, `WeatherManager.cc:3106-3113`).
    Recompute,
}

/// Every field's one method, chosen by one exhaustive match: the test
/// `every_weather_field_has_one_declared_method` checks the match against
/// the field table in `docs/PHYSICS_DECISIONS.md`'s weather section.
pub(crate) fn field_method(field: WeatherField) -> InterpMethod {
    match field {
        WeatherField::DryBulbC
        | WeatherField::DewPointC
        | WeatherField::RelHumidityPct
        | WeatherField::PressureKpa
        | WeatherField::WindSpeedMS
        | WeatherField::OpaqueSkyCover
        | WeatherField::HorizontalInfrared => InterpMethod::LastHour,
        WeatherField::WindDirDeg => InterpMethod::LastHourCircular,
        WeatherField::LiquidPrecipM => InterpMethod::LastHourDivided,
        WeatherField::GhiWM2 | WeatherField::DniWM2 | WeatherField::DhiWM2 => {
            InterpMethod::SolarMidpoint
        }
        WeatherField::SkyTempC => InterpMethod::Recompute,
        WeatherField::GroundTempC | WeatherField::SurfaceAlbedo => InterpMethod::HourHold,
    }
}

/// EnergyPlus's `SolarInterpolation` weight for step `ts` of `n` steps
/// per hour (1 to n), one function of `(n, ts)` reproducing the table
/// build at `WeatherManager.cc:8343-8375` for every n: for an even n the
/// step ending at the half hour takes 1.0 on its own hour and the weight
/// falls by 1/n per step each side; n = 3 takes 5/6, 5/6, 0.5; for an
/// odd n >= 5 the two middle steps take `1 - 1/(2n)`.
pub(crate) fn solar_interpolation_weight(n: usize, ts: usize) -> f64 {
    if n == 1 {
        return 0.5;
    }
    if n.is_multiple_of(2) {
        let halfpoint = n / 2;
        if ts == halfpoint {
            return 1.0;
        }
        let hpoint = halfpoint.abs_diff(ts);
        return 1.0 - hpoint as f64 * (1.0 / n as f64);
    }
    if n == 3 {
        return [5.0 / 6.0, 5.0 / 6.0, 0.5][ts - 1];
    }
    let tweight = 1.0 / n as f64;
    let halfpoint = n / 2;
    let tweight1 = 1.0 - tweight / 2.0;
    if ts == halfpoint || ts == halfpoint + 1 {
        return tweight1;
    }
    let hpoint = if ts < halfpoint {
        halfpoint - ts
    } else {
        ts - halfpoint - 1
    };
    tweight1 - hpoint as f64 * tweight
}

/// The daylight saving dates a weather file's header declares.
///
/// EnergyPlus's `HOLIDAYS/DAYLIGHT SAVINGS` header carries the start and end
/// of daylight saving in fields A2 and A3, either as numeric `month/day` or as
/// a named rule (`2nd Sunday in March`). Only the numeric form maps onto a
/// fixed-date [`DstWindow`]; a named rule is preserved as text so a caller
/// that falls back to the weather file's dates can refuse it rather than
/// silently substitute a wrong window.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WeatherDstDates {
    /// No daylight saving dates were supplied: the EPW A2/A3 tail is absent
    /// or `0,0`, the format carries none, or only the LOCATION header was read.
    #[default]
    Absent,
    /// A numeric `month/day` start and end that form a valid calendar window.
    Fixed(DstWindow),
    /// A non-numeric or named rule the parser cannot resolve to a fixed window;
    /// the raw header fields are kept for the diagnostic.
    Unsupported(String),
}

/// Provenance of the barometric pressure column in a [`WeatherTimeSeries`].
///
/// A consumer that resolves the site itself (a dwelling, a fleet) must know
/// whether `WeatherTimeSeries::pressure_kpa` is authoritative or a parse-time
/// placeholder, because a shared series parsed without a site cannot carry the
/// site's pressure. The variant is set once by the producer and preserved by
/// [`WeatherTimeSeries::resample`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PressureSource {
    /// Per-row pressure values in `WeatherTimeSeries::pressure_kpa` are
    /// authoritative: measured EPW/TMY3/PSM3 records, configured synthetic
    /// weather, or caller-supplied programmatic series.
    Explicit,
    /// `WeatherTimeSeries::pressure_kpa` was synthesized from the ISA standard
    /// atmosphere at parse-time elevation (ResStock CSV without a pressure
    /// column). Site-resolved consumers must derive constant barometric
    /// pressure from their resolved site elevation instead of reading the
    /// parse-time placeholder vector.
    ElevationDerived,
}

/// Provenance of the UTC offset in a [`WeatherTimeSeries`].
///
/// A consumer that resolves the site itself must know whether
/// `WeatherMeta::timezone_offset_h` is an explicit value (file header, caller
/// override, or synthetic site input), a coordinate-derived value that
/// synthetic weather generated for its own solar clock, or a parse-time
/// placeholder. In the latter two cases the site resolver must not treat the
/// offset as a weather-file source; it resolves the offset from its own site
/// coordinates with the usual provenance instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WeatherTimezoneSource {
    /// `timezone_offset_h` is an authoritative declared value, such as an
    /// EPW/TMY3/PSM3 header field or a synthetic site's explicit
    /// `utc_offset_h`.
    Explicit,
    /// `timezone_offset_h` was derived from coordinates for generated weather
    /// when the caller declared no explicit UTC offset. The site resolver
    /// ignores it and resolves the offset from its own coordinates.
    CoordinateDerived,
    /// `timezone_offset_h` is a placeholder rather than a declared value: the
    /// `0.0` written by a header-only ResStock CSV read (the format has no
    /// embedded location) or by a site-only metadata placeholder. The site
    /// resolver ignores it and resolves the offset from its own site
    /// coordinates.
    Placeholder,
}

/// Metadata extracted from an EPW header.
#[derive(Debug, Clone, PartialEq)]
pub struct WeatherMeta {
    pub location: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone_offset_h: f64,
    pub elevation_m: f64,
    /// Whether the EPW HOLIDAYS/DAYLIGHT SAVINGS header field A1 declares
    /// "Yes" for leap year observation. When `false`, Feb 29 data rows are
    /// discarded even if the file contains 8784 records. Non-EPW weather
    /// sources (TMY3, PSM3, ResStock CSV) default to `true` since they lack
    /// an equivalent header and their record counts determine leap behaviour.
    ///
    /// EnergyPlus: `WFAllowsLeapYears` (WeatherManager.cc:7889).
    /// Field A1 values as per EPW Data Dictionary: "Yes" or "No".
    pub wf_allows_leap_years: bool,
    /// Native timestep of the source file in seconds (e.g. 3600 for EPW, 300 for 5-min PSM3).
    pub source_step_secs: u32,
    /// Which end of the interval a record's stamp labels, per format: EPW,
    /// TMY3 and ResStock CSV are hour-ending (`IntervalEnd`); PSM3 is
    /// hour-beginning (`IntervalStart`). See [`RecordLabel`].
    pub record_label: RecordLabel,
    /// How each [`RecordStamp`]'s hour and minute fields map to an absolute
    /// instant. Set explicitly by each weather parser at parse time:
    /// [`StampConvention::EpwClosingMinute`] for EPW files and
    /// [`StampConvention::Standard`] for ResStock CSV, TMY3, PSM3, and
    /// synthetic series.
    pub stamp_convention: StampConvention,
    /// The file's declared data period (the EPW DATA PERIODS header's
    /// start and end day/month; the count-derived period for the formats
    /// without the header). Every file a run reads must declare a
    /// complete year: the water-mains annual mean and monthly range and
    /// the ground temperature the parsers derive from twelve monthly
    /// dry-bulb means need twelve complete months (the binding "Weather"
    /// section of the numeric-fixes ledger; EnergyPlus runs a partial
    /// typical period when the run lies inside it,
    /// `WeatherManager.cc:941-991`, but its weather-file water-mains
    /// correlation otherwise falls back to a fixed 10.0 C, and HARES
    /// substitutes no value it was not given).
    pub data_period: DataPeriod,
    /// Whether this weather format embeds its own site location (latitude,
    /// longitude, timezone) in its header. EPW, PSM3, and TMY3 do (`true`);
    /// ResStock CSV does not (`false`); its site-independent parse uses `0.0`
    /// placeholders that site resolution supplies from HPXML, an explicit
    /// override, or a direct location-aware parse.
    ///
    /// The site-location resolver uses this to distinguish a genuine
    /// equator/prime-meridian/UTC site from an absent value: a `0.0` from a
    /// format with `has_embedded_location == false` means "unknown", not
    /// "the prime meridian".
    pub has_embedded_location: bool,
    /// The weather station's WMO number, from the EPW LOCATION header
    /// (field N4) or the TMY3 header's station ID; `None` for formats that
    /// carry none (PSM3, ResStock CSV). OS-HPXML derives an HPXML's missing
    /// IECC climate zone from it.
    pub station_wmo: Option<String>,
    /// The daylight saving dates the file's header declares. Full EPW parses
    /// populate A2/A3; location-only header reads and formats without DST
    /// metadata use `Absent`. A home whose HPXML declares daylight saving
    /// without explicit dates falls back to a numeric EPW
    /// window; a named rule the parser cannot resolve stays `Unsupported`
    /// so the fallback fails closed instead of substituting a wrong window.
    pub dst_dates: WeatherDstDates,
    /// Whether `pressure_kpa` is authoritative or a parse-time placeholder.
    /// Required and non-defaulted: every producer must state its provenance,
    /// and `has_embedded_location` is orthogonal and never substitutes for it.
    pub pressure_source: PressureSource,
    /// Whether `timezone_offset_h` is authoritative, coordinate-derived, or a
    /// placeholder. Required and non-defaulted, parallel to
    /// `pressure_source`.
    pub timezone_source: WeatherTimezoneSource,
}

impl WeatherMeta {
    /// Heap storage owned by this metadata's strings.
    #[must_use]
    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        use crate::memory::{add, option_string_bytes, string_bytes};
        let mut bytes = string_bytes(&self.location);
        bytes = add(bytes, option_string_bytes(&self.station_wmo));
        if let WeatherDstDates::Unsupported(raw) = &self.dst_dates {
            bytes = add(bytes, string_bytes(raw));
        }
        bytes
    }
}

/// Addressable weather columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeatherField {
    DryBulbC,
    DewPointC,
    RelHumidityPct,
    PressureKpa,
    GhiWM2,
    DniWM2,
    DhiWM2,
    WindSpeedMS,
    WindDirDeg,
    OpaqueSkyCover,
    HorizontalInfrared,
    SkyTempC,
    GroundTempC,
    LiquidPrecipM,
    SurfaceAlbedo,
}

/// Error type for weather I/O and time-series operations.
#[derive(Debug, Error)]
pub enum WeatherError {
    #[error("io error reading `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parse error: {0}")]
    Parse(String),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("weather resampling error: {0}")]
    Resample(String),
}

/// Column-oriented weather time series.
#[derive(Debug, Clone, PartialEq)]
pub struct WeatherTimeSeries {
    pub meta: WeatherMeta,
    /// Design conditions parsed from the EPW header line 2, or `None`
    /// for formats that lack them (PSM3, TMY3, ResStock CSV).
    pub design_conditions: Option<DesignConditions>,
    /// Each record's dated stamp as the file states it (year, month,
    /// day, hour and minute), one per record, so an actual-year run is
    /// checked against the file's own dates. Empty for a series built in
    /// code or derived by resampling (whose rows are no longer the
    /// file's records).
    pub stamps: Vec<RecordStamp>,
    pub dry_bulb_c: Vec<f64>,
    pub dew_point_c: Vec<f64>,
    pub rel_humidity_pct: Vec<f64>,
    pub pressure_kpa: Vec<f64>,
    pub ghi_w_m2: Vec<f64>,
    pub dni_w_m2: Vec<f64>,
    pub dhi_w_m2: Vec<f64>,
    pub wind_speed_m_s: Vec<f64>,
    pub wind_dir_deg: Vec<f64>,
    pub opaque_sky_cover: Vec<f64>,
    pub horizontal_infrared_w_m2: Vec<f64>,
    pub sky_temp_c: Vec<f64>,
    pub ground_temp_c: Vec<f64>,
    /// Liquid precipitation depth per timestep (m).
    /// Parsed from EPW field 33; zero when data is unavailable.
    pub liquid_precip_m: Vec<f64>,
    /// Surface albedo (ground reflectance) [dimensionless, 0–1].
    /// `Some(vec)` when the source file provides per-timestep albedo (e.g. PSM3
    /// `Surface Albedo` column); `None` for formats that lack it (EPW, ResStock CSV).
    /// Consumers should fall back to `DEFAULT_GROUND_ALBEDO` (0.2) when `None`.
    pub surface_albedo: Option<Vec<f64>>,
}

/// One weather row's values, returned by value from the lazy block builder
/// so a caller never holds a borrow across a block cache lock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeatherRow {
    pub dry_bulb_c: f64,
    pub dew_point_c: f64,
    pub rel_humidity_pct: f64,
    pub pressure_kpa: f64,
    pub ghi_w_m2: f64,
    pub dni_w_m2: f64,
    pub dhi_w_m2: f64,
    pub wind_speed_m_s: f64,
    pub wind_dir_deg: f64,
    pub opaque_sky_cover: f64,
    pub horizontal_infrared_w_m2: f64,
    pub sky_temp_c: f64,
    pub ground_temp_c: f64,
    pub liquid_precip_m: f64,
    pub ground_albedo: f64,
}

impl WeatherRow {
    /// Read one channel by its field selector.
    #[must_use]
    pub fn get(&self, field: WeatherField) -> f64 {
        match field {
            WeatherField::DryBulbC => self.dry_bulb_c,
            WeatherField::DewPointC => self.dew_point_c,
            WeatherField::RelHumidityPct => self.rel_humidity_pct,
            WeatherField::PressureKpa => self.pressure_kpa,
            WeatherField::GhiWM2 => self.ghi_w_m2,
            WeatherField::DniWM2 => self.dni_w_m2,
            WeatherField::DhiWM2 => self.dhi_w_m2,
            WeatherField::WindSpeedMS => self.wind_speed_m_s,
            WeatherField::WindDirDeg => self.wind_dir_deg,
            WeatherField::OpaqueSkyCover => self.opaque_sky_cover,
            WeatherField::HorizontalInfrared => self.horizontal_infrared_w_m2,
            WeatherField::SkyTempC => self.sky_temp_c,
            WeatherField::GroundTempC => self.ground_temp_c,
            WeatherField::LiquidPrecipM => self.liquid_precip_m,
            WeatherField::SurfaceAlbedo => self.ground_albedo,
        }
    }
}

/// How a file record maps to a resampled weather row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordLayout {
    /// The file at the run's own step: the records are the rows.
    Direct,
    /// An hourly file at a step shorter than an hour: the record's row
    /// block is `record * steps_per_hour`, the step's own row inside it
    /// by its fraction of the hour.
    Interpolate { steps_per_hour: usize },
    /// An hourly file at a step longer than an hour: the row is the mean
    /// of `ratio` records, so the row is `record / ratio`.
    Downsample { ratio: usize },
}

impl RecordLayout {
    /// Resolve the file-to-row relation from the file's interval and the
    /// run's step.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Resample`] when either step is zero, a sub-hourly
    /// file's interval differs from the run's step, or the step conversion
    /// would not evenly divide (sub-hourly) or be a multiple of
    /// (super-hourly) the hourly source interval.
    pub fn new(file_step_secs: u32, run_step_secs: u32) -> Result<Self, WeatherError> {
        if file_step_secs == 0 || run_step_secs == 0 {
            return Err(WeatherError::Resample(format!(
                "weather step sizes must be positive: file interval {file_step_secs} s, \
                 run step {run_step_secs} s"
            )));
        }
        if file_step_secs == run_step_secs {
            return Ok(Self::Direct);
        }
        if file_step_secs != 3600 {
            return Err(WeatherError::Resample(format!(
                "the weather file's interval per record ({file_step_secs} s) does not match \
                 the run's step ({run_step_secs} s): a sub-hourly weather file's interval \
                 must equal the run's step, as in EnergyPlus (number of intervals per \
                 hour on Weather file does not match specified number of Time Steps \
                 Per Hour)"
            )));
        }
        if run_step_secs > 3600 {
            if !run_step_secs.is_multiple_of(3600) {
                return Err(WeatherError::Resample(format!(
                    "incompatible timestep: {run_step_secs} % {file_step_secs} != 0"
                )));
            }
            return Ok(Self::Downsample {
                ratio: run_step_secs as usize / 3600,
            });
        }
        if !3600u32.is_multiple_of(run_step_secs) {
            return Err(WeatherError::Resample(format!(
                "the step ({run_step_secs} s) must divide the hour: EnergyPlus allows only \
                 timesteps per hour evenly divisible into 60"
            )));
        }
        Ok(Self::Interpolate {
            steps_per_hour: 3600 / run_step_secs as usize,
        })
    }

    /// The resampled row for a file record at a step whose time of hour is
    /// `secs_in_hour`.
    #[must_use]
    pub fn row_for_record(&self, record: usize, secs_in_hour: usize, step_secs: u32) -> usize {
        match self {
            Self::Direct => record,
            Self::Interpolate { steps_per_hour } => {
                record * steps_per_hour + secs_in_hour / step_secs as usize
            }
            Self::Downsample { ratio } => record / ratio,
        }
    }
}

/// The eager weather size limit: a checked 64 MiB ceiling on explicit eager
/// grids (`ParsedWeather::resampled`, `resample_weather`).
pub const WEATHER_EAGER_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// How many lazy hourly interpolation rows one block holds.
const WEATHER_BLOCK_ROWS: usize = 900;

/// How many lazy hourly blocks stay strongly cached on one lazy grid.
const WEATHER_BLOCK_CAPACITY: usize = 4;

fn estimated_series_bytes(rows: usize, has_albedo: bool) -> Option<usize> {
    let columns = 14usize + usize::from(has_albedo);
    rows.checked_mul(columns)?
        .checked_mul(std::mem::size_of::<f64>())
}

/// The hourly interpolation's canonical row addressing: the one layout both
/// the materialized resample and the lazy block builder read.
#[derive(Debug, Clone, Copy)]
struct HourlyInterpolationLayout {
    steps_per_hour: usize,
    len: usize,
    first_hour_k: usize,
    first_hour_prev: usize,
}

impl HourlyInterpolationLayout {
    fn new(
        source: &WeatherTimeSeries,
        steps_per_hour: usize,
        first_hour: FirstHour,
        start: chrono::NaiveDateTime,
        addressing: &WeatherAddressing,
    ) -> Result<Self, WeatherError> {
        let len = source.len();
        if len == 0 {
            return Err(WeatherError::Resample(
                "the weather series is empty".to_string(),
            ));
        }
        if !len.is_multiple_of(24) {
            return Err(WeatherError::Resample(format!(
                "hourly weather must cover whole days: {len} records is not a multiple of 24"
            )));
        }
        let first_hour_k = addressing.record_at(start)?;
        let first_day = first_hour_k / 24;
        let first_hour_prev = match first_hour {
            FirstHour::Hour24 => first_day * 24 + 23,
            FirstHour::Hour1 => first_day * 24,
        };
        Ok(Self {
            steps_per_hour,
            len,
            first_hour_k,
            first_hour_prev,
        })
    }

    /// The step's record indices and EnergyPlus interpolation weights:
    /// `this` is the record for hour `k`, `prev` the first-hour rule's or
    /// previous hour's record, and `next` the solar midpoint's next hour
    /// (hour 24's next hour is hour 1 of the same day). The last-hour weight
    /// is `w = min(ts / n, 1)` and `wp = 1 - w`; the solar three-term weights
    /// keep the zero terms so the summation shape matches EnergyPlus.
    fn row_geometry(&self, row: usize) -> RowGeometry {
        let n = self.steps_per_hour;
        let k = row / n;
        let ts = row % n + 1;
        let prev = prev_record_index(k, self.first_hour_k, self.first_hour_prev, self.len);
        let w = (ts as f64 / n as f64).min(1.0);
        let wp = 1.0 - w;
        let solar_weight = solar_interpolation_weight(n, ts);
        let (solar_prev_w, solar_next_w) = if solar_weight == 1.0 {
            (0.0, 0.0)
        } else if 2 * ts < n {
            (1.0 - solar_weight, 0.0)
        } else {
            (0.0, 1.0 - solar_weight)
        };
        let next = if k % 24 == 23 { (k / 24) * 24 } else { k + 1 };
        RowGeometry {
            k,
            prev,
            next,
            w,
            wp,
            solar_weight,
            solar_prev_w,
            solar_next_w,
        }
    }

    /// One channel at one row: last-hour fields use `prev * wp + current * w`
    /// in that order, wind direction uses the circular shortest arc,
    /// precipitation divides the weighted hourly depth by the steps per hour,
    /// solar fields keep the three-term midpoint sum, held fields take the
    /// hour's record, and sky temperature is recomputed from the row's
    /// interpolated inputs.
    fn field_with_geometry(
        &self,
        source: &WeatherTimeSeries,
        field: WeatherField,
        geometry: RowGeometry,
    ) -> f64 {
        match field_method(field) {
            InterpMethod::LastHour => {
                source.get(field, geometry.prev) * geometry.wp
                    + source.get(field, geometry.k) * geometry.w
            }
            InterpMethod::LastHourCircular => circular_interp(
                source.wind_dir_deg[geometry.prev],
                source.wind_dir_deg[geometry.k],
                geometry.w,
            ),
            InterpMethod::LastHourDivided => {
                let weighted = source.liquid_precip_m[geometry.prev] * geometry.wp
                    + source.liquid_precip_m[geometry.k] * geometry.w;
                weighted / self.steps_per_hour as f64
            }
            InterpMethod::HourHold => source.get(field, geometry.k),
            InterpMethod::SolarMidpoint => {
                source.get(field, geometry.prev) * geometry.solar_prev_w
                    + source.get(field, geometry.k) * geometry.solar_weight
                    + source.get(field, geometry.next) * geometry.solar_next_w
            }
            InterpMethod::Recompute => {
                let horizontal_infrared =
                    self.field_with_geometry(source, WeatherField::HorizontalInfrared, geometry);
                let dry_bulb = self.field_with_geometry(source, WeatherField::DryBulbC, geometry);
                let dew_point = self.field_with_geometry(source, WeatherField::DewPointC, geometry);
                let rel_humidity =
                    self.field_with_geometry(source, WeatherField::RelHumidityPct, geometry);
                let opaque_sky_cover =
                    self.field_with_geometry(source, WeatherField::OpaqueSkyCover, geometry);
                compute_sky_temp_c(
                    horizontal_infrared,
                    dry_bulb,
                    dew_point,
                    rel_humidity,
                    opaque_sky_cover,
                    SkyTempModel::default(),
                )
            }
        }
    }

    fn field(&self, source: &WeatherTimeSeries, row: usize, field: WeatherField) -> f64 {
        let geometry = self.row_geometry(row);
        self.field_with_geometry(source, field, geometry)
    }

    fn row(&self, source: &WeatherTimeSeries, row_index: usize) -> WeatherRow {
        let geometry = self.row_geometry(row_index);
        let field = |field: WeatherField| self.field_with_geometry(source, field, geometry);
        let values = WeatherRow {
            dry_bulb_c: field(WeatherField::DryBulbC),
            dew_point_c: field(WeatherField::DewPointC),
            rel_humidity_pct: field(WeatherField::RelHumidityPct),
            pressure_kpa: field(WeatherField::PressureKpa),
            ghi_w_m2: field(WeatherField::GhiWM2),
            dni_w_m2: field(WeatherField::DniWM2),
            dhi_w_m2: field(WeatherField::DhiWM2),
            wind_speed_m_s: field(WeatherField::WindSpeedMS),
            wind_dir_deg: field(WeatherField::WindDirDeg),
            opaque_sky_cover: field(WeatherField::OpaqueSkyCover),
            horizontal_infrared_w_m2: field(WeatherField::HorizontalInfrared),
            sky_temp_c: 0.0,
            ground_temp_c: field(WeatherField::GroundTempC),
            liquid_precip_m: field(WeatherField::LiquidPrecipM),
            ground_albedo: field(WeatherField::SurfaceAlbedo),
        };
        WeatherRow {
            sky_temp_c: compute_sky_temp_c(
                values.horizontal_infrared_w_m2,
                values.dry_bulb_c,
                values.dew_point_c,
                values.rel_humidity_pct,
                values.opaque_sky_cover,
                SkyTempModel::default(),
            ),
            ..values
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RowGeometry {
    k: usize,
    prev: usize,
    next: usize,
    w: f64,
    wp: f64,
    solar_weight: f64,
    solar_prev_w: f64,
    solar_next_w: f64,
}

/// The lazy hourly-to-sub-hour weather grid: source hourly records stay at
/// their source allocation and each step's row is interpolated in bounded
/// shared blocks on demand.
pub struct LazyHourlyWeather {
    source: Arc<WeatherTimeSeries>,
    interpolation: HourlyInterpolationLayout,
    meta: WeatherMeta,
    blocks: crate::cache::BoundedSingleFlightCache<usize, Vec<WeatherRow>>,
    /// Identity a caller's last-block memo checks before reusing a row block.
    cache_identity: Arc<()>,
}

impl std::fmt::Debug for LazyHourlyWeather {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyHourlyWeather")
            .field("source_records", &self.source.len())
            .field("steps_per_hour", &self.interpolation.steps_per_hour)
            .field("rows", &self.len())
            .field("block_rows", &WEATHER_BLOCK_ROWS)
            .field("block_capacity", &WEATHER_BLOCK_CAPACITY)
            .finish()
    }
}

impl LazyHourlyWeather {
    fn new(
        source: Arc<WeatherTimeSeries>,
        target_step_secs: u32,
        first_hour: FirstHour,
        start: chrono::NaiveDateTime,
        addressing: &WeatherAddressing,
    ) -> Result<Self, WeatherError> {
        let steps_per_hour = (3600 / target_step_secs) as usize;
        let interpolation =
            HourlyInterpolationLayout::new(&source, steps_per_hour, first_hour, start, addressing)?;
        let meta = WeatherMeta {
            source_step_secs: target_step_secs,
            record_label: RecordLabel::IntervalEnd,
            stamp_convention: StampConvention::Standard,
            ..source.meta.clone()
        };
        let blocks = crate::cache::BoundedSingleFlightCache::new(
            crate::cache::CacheConfig {
                max_entries: WEATHER_BLOCK_CAPACITY,
                max_bytes: None,
                prune_interval: 64,
            },
            |rows: &Vec<WeatherRow>| rows.len() * std::mem::size_of::<WeatherRow>(),
        );
        Ok(Self {
            source,
            interpolation,
            meta,
            blocks,
            cache_identity: Arc::new(()),
        })
    }

    fn len(&self) -> usize {
        self.source.len() * self.interpolation.steps_per_hour
    }

    /// A conservative estimate of the bytes this lazy grid retains: the
    /// source series it pins, its metadata, and every block slot's maximum
    /// retained row payload. Arithmetic saturates at `usize::MAX`.
    fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, mul};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.source.estimated_retained_memory_bytes());
        bytes = add(bytes, self.meta.estimated_heap_bytes());
        bytes = add(
            bytes,
            mul(
                WEATHER_BLOCK_CAPACITY.saturating_mul(WEATHER_BLOCK_ROWS),
                std::mem::size_of::<WeatherRow>(),
            ),
        );
        bytes
    }

    /// The lazy grid's own retained bytes without the source series, which
    /// fleet accounting charges separately by `Arc` identity.
    fn estimated_memory_bytes_excluding_source(&self) -> usize {
        let full = self.estimated_memory_bytes();
        if full == usize::MAX {
            return usize::MAX;
        }
        full.saturating_sub(self.source.estimated_retained_memory_bytes())
    }

    fn block(&self, block_index: usize) -> Arc<Vec<WeatherRow>> {
        let start = block_index * WEATHER_BLOCK_ROWS;
        let end = (start + WEATHER_BLOCK_ROWS).min(self.len());
        let source = &self.source;
        let interpolation = &self.interpolation;
        let built = self.blocks.get_or_build(&block_index, || {
            let rows = (start..end)
                .map(|row| interpolation.row(source, row))
                .collect::<Vec<_>>();
            Ok::<Vec<WeatherRow>, std::convert::Infallible>(rows)
        });
        match built {
            Ok(block) => block,
            Err(never) => match never {},
        }
    }

    fn row_at(&self, row: usize) -> WeatherRow {
        let block_index = row / WEATHER_BLOCK_ROWS;
        let offset = row % WEATHER_BLOCK_ROWS;
        self.block(block_index)[offset]
    }

    fn row_at_cached(&self, row: usize, cache: &mut WeatherBlockCache) -> WeatherRow {
        let block_index = row / WEATHER_BLOCK_ROWS;
        let offset = row % WEATHER_BLOCK_ROWS;
        if let Some((cached_index, block, identity)) = &cache.last
            && *cached_index == block_index
            && Arc::ptr_eq(identity, &self.cache_identity)
        {
            return block[offset];
        }
        let block = self.block(block_index);
        let value = block[offset];
        cache.last = Some((block_index, block, Arc::clone(&self.cache_identity)));
        value
    }

    fn field_at(&self, field: WeatherField, row: usize) -> f64 {
        self.interpolation.field(&self.source, row, field)
    }
}

/// The per-evaluator last-block memo for [`ResampledWeather::row_at_cached`]:
/// holds the most recently read lazy block so intra-block steps bypass the
/// shared `SingleFlightCache` lookup, mutex, and LRU promotion entirely. The
/// grid's identity is checked beside the block index, so reuse with another
/// grid rebuilds instead of returning the previous grid's rows.
#[derive(Debug, Default, Clone)]
pub struct WeatherBlockCache {
    last: Option<(usize, Arc<Vec<WeatherRow>>, Arc<()>)>,
}

/// The resampled weather grid the environment evaluates: materialized for
/// same-step direct reads and small downsamples, lazy hourly blocks for
/// hourly-to-sub-hour layouts, with the mains climate computed once per
/// shared grid.
pub struct ResampledWeather {
    kind: ResampledWeatherKind,
    step_secs: u32,
    climate: OnceLock<(f64, f64)>,
}

#[derive(Debug)]
enum ResampledWeatherKind {
    Materialized(Arc<WeatherTimeSeries>),
    HourlyBlocks(Arc<LazyHourlyWeather>),
}

impl std::fmt::Debug for ResampledWeather {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match &self.kind {
            ResampledWeatherKind::Materialized(_) => "materialized",
            ResampledWeatherKind::HourlyBlocks(_) => "hourly_blocks",
        };
        f.debug_struct("ResampledWeather")
            .field("mode", &mode)
            .field("rows", &self.len())
            .field("step_secs", &self.step_secs)
            .finish()
    }
}

impl ResampledWeather {
    /// Resolve a source series to the run's step: same-step and downsample
    /// layouts materialize, hourly-to-sub-hour layouts stay lazy.
    ///
    /// # Errors
    ///
    /// [`WeatherError`] when the target step or interval is invalid, the
    /// file does not cover whole days, or a materialized downsample exceeds
    /// the 64 MiB eager limit.
    pub fn resample(
        source: Arc<WeatherTimeSeries>,
        target_step_secs: u32,
        first_hour: FirstHour,
        start: chrono::NaiveDateTime,
        weather_year: WeatherYear,
    ) -> Result<Self, WeatherError> {
        let addressing = source.resample_precheck(target_step_secs, weather_year)?;
        let layout = RecordLayout::new(source.meta.source_step_secs, target_step_secs)?;
        match layout {
            RecordLayout::Direct => Ok(Self {
                kind: ResampledWeatherKind::Materialized(source),
                step_secs: target_step_secs,
                climate: OnceLock::new(),
            }),
            RecordLayout::Downsample { ratio } => {
                if !source.len().is_multiple_of(ratio) {
                    return Err(WeatherError::Resample(format!(
                        "record count {} not divisible by downsample ratio {ratio}",
                        source.len()
                    )));
                }
                let rows = source.len() / ratio;
                let estimated = estimated_series_bytes(rows, source.surface_albedo.is_some());
                if estimated.is_none_or(|bytes| bytes > WEATHER_EAGER_LIMIT_BYTES) {
                    return Err(WeatherError::Resample(format!(
                        "the eager weather grid ({rows} rows) exceeds the {} MiB limit",
                        WEATHER_EAGER_LIMIT_BYTES / (1024 * 1024)
                    )));
                }
                let series = source.resample(target_step_secs, first_hour, start, weather_year)?;
                Ok(Self {
                    kind: ResampledWeatherKind::Materialized(Arc::new(series)),
                    step_secs: target_step_secs,
                    climate: OnceLock::new(),
                })
            }
            RecordLayout::Interpolate { .. } => {
                let lazy = LazyHourlyWeather::new(
                    source,
                    target_step_secs,
                    first_hour,
                    start,
                    &addressing,
                )?;
                Ok(Self {
                    kind: ResampledWeatherKind::HourlyBlocks(Arc::new(lazy)),
                    step_secs: target_step_secs,
                    climate: OnceLock::new(),
                })
            }
        }
    }

    /// Number of resampled rows.
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => series.len(),
            ResampledWeatherKind::HourlyBlocks(lazy) => lazy.len(),
        }
    }

    /// Whether the grid has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The materialized series when this grid is materialized.
    #[must_use]
    pub fn materialized_series(&self) -> Option<&Arc<WeatherTimeSeries>> {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => Some(series),
            ResampledWeatherKind::HourlyBlocks(_) => None,
        }
    }

    /// Whether this grid is a lazy hourly block grid.
    #[must_use]
    pub fn is_hourly_blocks(&self) -> bool {
        matches!(self.kind, ResampledWeatherKind::HourlyBlocks(_))
    }

    /// One row by value, with the caller's last-block memo for lazy grids:
    /// the shared block cache is consulted only when the block or grid
    /// changes, while materialized grids serve the row directly.
    ///
    /// # Panics
    ///
    /// Panics when `row` is out of bounds.
    #[must_use]
    pub fn row_at_cached(&self, row: usize, cache: &mut WeatherBlockCache) -> WeatherRow {
        match &self.kind {
            ResampledWeatherKind::Materialized(_) => self.row_at(row),
            ResampledWeatherKind::HourlyBlocks(lazy) => lazy.row_at_cached(row, cache),
        }
    }

    /// One row by value.
    ///
    /// # Panics
    ///
    /// Panics when `row` is out of bounds.
    #[must_use]
    pub fn row_at(&self, row: usize) -> WeatherRow {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => WeatherRow {
                dry_bulb_c: series.dry_bulb_c[row],
                dew_point_c: series.dew_point_c[row],
                rel_humidity_pct: series.rel_humidity_pct[row],
                pressure_kpa: series.pressure_kpa[row],
                ghi_w_m2: series.ghi_w_m2[row],
                dni_w_m2: series.dni_w_m2[row],
                dhi_w_m2: series.dhi_w_m2[row],
                wind_speed_m_s: series.wind_speed_m_s[row],
                wind_dir_deg: series.wind_dir_deg[row],
                opaque_sky_cover: series.opaque_sky_cover[row],
                horizontal_infrared_w_m2: series.horizontal_infrared_w_m2[row],
                sky_temp_c: series.sky_temp_c[row],
                ground_temp_c: series.ground_temp_c[row],
                liquid_precip_m: series.liquid_precip_m[row],
                ground_albedo: series
                    .surface_albedo
                    .as_ref()
                    .map_or(DEFAULT_GROUND_ALBEDO, |values| values[row]),
            },
            ResampledWeatherKind::HourlyBlocks(lazy) => lazy.row_at(row),
        }
    }

    /// One channel of one row.
    ///
    /// # Panics
    ///
    /// Panics when `row` is out of bounds.
    #[must_use]
    pub fn get(&self, field: WeatherField, row: usize) -> f64 {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => series.get(field, row),
            ResampledWeatherKind::HourlyBlocks(lazy) => lazy.field_at(field, row),
        }
    }

    /// One channel of one row, when the index is in bounds.
    #[must_use]
    pub fn get_checked(&self, field: WeatherField, row: usize) -> Option<f64> {
        (row < self.len()).then(|| self.get(field, row))
    }

    /// Whether a row carries a per-row surface albedo column.
    fn has_albedo(&self) -> bool {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => series.surface_albedo.is_some(),
            ResampledWeatherKind::HourlyBlocks(lazy) => lazy.source.surface_albedo.is_some(),
        }
    }

    /// The estimated size of materializing this grid, when it fits `usize`.
    #[must_use]
    pub fn estimated_materialized_bytes(&self) -> Option<usize> {
        estimated_series_bytes(self.len(), self.has_albedo())
    }

    /// A conservative estimate of the bytes retained by this resampled
    /// grid: the materialized series itself, or a lazy grid's source series
    /// and its bounded block cache. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::add;
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => add(
                std::mem::size_of::<Self>(),
                series.estimated_retained_memory_bytes(),
            ),
            ResampledWeatherKind::HourlyBlocks(lazy) => {
                add(std::mem::size_of::<Self>(), lazy.estimated_memory_bytes())
            }
        }
    }

    /// The grid's own retained bytes without any weather series it pins.
    /// Fleet accounting charges materialized and source series separately by
    /// `Arc` identity.
    #[doc(hidden)]
    #[must_use]
    pub fn estimated_memory_bytes_excluding_series(&self) -> usize {
        use crate::memory::add;
        match &self.kind {
            ResampledWeatherKind::Materialized(_) => std::mem::size_of::<Self>(),
            ResampledWeatherKind::HourlyBlocks(lazy) => add(
                std::mem::size_of::<Self>(),
                lazy.estimated_memory_bytes_excluding_source(),
            ),
        }
    }

    /// Materialize the grid as a [`WeatherTimeSeries`], enforcing the 64 MiB
    /// eager limit. A materialized grid returns its own shared allocation.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Resample`] when the eager grid exceeds the 64 MiB
    /// limit.
    pub fn materialize(&self) -> Result<Arc<WeatherTimeSeries>, WeatherError> {
        match &self.kind {
            ResampledWeatherKind::Materialized(series) => {
                let estimated = series.estimated_memory_bytes();
                if estimated.is_none_or(|bytes| bytes > WEATHER_EAGER_LIMIT_BYTES) {
                    return Err(WeatherError::Resample(format!(
                        "the eager weather grid ({} rows) exceeds the {} MiB limit",
                        series.len(),
                        WEATHER_EAGER_LIMIT_BYTES / (1024 * 1024)
                    )));
                }
                Ok(Arc::clone(series))
            }
            ResampledWeatherKind::HourlyBlocks(lazy) => {
                let rows = lazy.len();
                let estimated = estimated_series_bytes(rows, lazy.source.surface_albedo.is_some());
                if estimated.is_none_or(|bytes| bytes > WEATHER_EAGER_LIMIT_BYTES) {
                    return Err(WeatherError::Resample(format!(
                        "the eager weather grid ({rows} rows) exceeds the {} MiB limit",
                        WEATHER_EAGER_LIMIT_BYTES / (1024 * 1024)
                    )));
                }
                let source = &lazy.source;
                let interpolation = &lazy.interpolation;
                let mut series = WeatherTimeSeries {
                    meta: lazy.meta.clone(),
                    design_conditions: source.design_conditions,
                    stamps: Vec::new(),
                    dry_bulb_c: vec![0.0; rows],
                    dew_point_c: vec![0.0; rows],
                    rel_humidity_pct: vec![0.0; rows],
                    pressure_kpa: vec![0.0; rows],
                    ghi_w_m2: vec![0.0; rows],
                    dni_w_m2: vec![0.0; rows],
                    dhi_w_m2: vec![0.0; rows],
                    wind_speed_m_s: vec![0.0; rows],
                    wind_dir_deg: vec![0.0; rows],
                    opaque_sky_cover: vec![0.0; rows],
                    horizontal_infrared_w_m2: vec![0.0; rows],
                    sky_temp_c: vec![0.0; rows],
                    ground_temp_c: vec![0.0; rows],
                    liquid_precip_m: vec![0.0; rows],
                    surface_albedo: source.surface_albedo.as_ref().map(|_| vec![0.0; rows]),
                };
                for row in 0..rows {
                    let value = interpolation.row(source, row);
                    series.dry_bulb_c[row] = value.dry_bulb_c;
                    series.dew_point_c[row] = value.dew_point_c;
                    series.rel_humidity_pct[row] = value.rel_humidity_pct;
                    series.pressure_kpa[row] = value.pressure_kpa;
                    series.ghi_w_m2[row] = value.ghi_w_m2;
                    series.dni_w_m2[row] = value.dni_w_m2;
                    series.dhi_w_m2[row] = value.dhi_w_m2;
                    series.wind_speed_m_s[row] = value.wind_speed_m_s;
                    series.wind_dir_deg[row] = value.wind_dir_deg;
                    series.opaque_sky_cover[row] = value.opaque_sky_cover;
                    series.horizontal_infrared_w_m2[row] = value.horizontal_infrared_w_m2;
                    series.sky_temp_c[row] = value.sky_temp_c;
                    series.ground_temp_c[row] = value.ground_temp_c;
                    series.liquid_precip_m[row] = value.liquid_precip_m;
                    if let Some(albedo) = series.surface_albedo.as_mut() {
                        albedo[row] = value.ground_albedo;
                    }
                }
                Ok(Arc::new(series))
            }
        }
    }

    /// The water-mains climate inputs `(annual mean, monthly range)` computed
    /// once per shared grid by streaming rows in legacy sequential order.
    #[must_use]
    pub fn mains_climate(&self) -> (f64, f64) {
        *self.climate.get_or_init(|| match &self.kind {
            ResampledWeatherKind::Materialized(series) => {
                mains_climate_from_dry_bulb(series.len(), self.step_secs, |index| {
                    series.dry_bulb_c[index]
                })
            }
            ResampledWeatherKind::HourlyBlocks(lazy) => {
                let layout = &lazy.interpolation;
                let source = &lazy.source;
                let mut accumulator = MainsClimateAccumulator::new(lazy.len(), self.step_secs);
                let n = layout.steps_per_hour;
                let n_f = n as f64;
                for k in 0..layout.len {
                    let prev = prev_record_index(
                        k,
                        layout.first_hour_k,
                        layout.first_hour_prev,
                        layout.len,
                    );
                    let prev_value = source.dry_bulb_c[prev];
                    let current_value = source.dry_bulb_c[k];
                    for ts in 1..=n {
                        let w = (ts as f64 / n_f).min(1.0);
                        let wp = 1.0 - w;
                        accumulator.push(prev_value * wp + current_value * w);
                    }
                }
                accumulator.finish()
            }
        })
    }
}

/// Computes the water-mains climate inputs `(annual mean, monthly range)`
/// from a dry-bulb sequence read in row order without materializing the
/// sequence. The summation order is the legacy sequential order.
#[must_use]
pub fn mains_climate_from_dry_bulb(
    len: usize,
    step_secs: u32,
    mut value_at: impl FnMut(usize) -> f64,
) -> (f64, f64) {
    let mut accumulator = MainsClimateAccumulator::new(len, step_secs);
    for index in 0..len {
        accumulator.push(value_at(index));
    }
    accumulator.finish()
}

struct MainsClimateAccumulator {
    len: usize,
    samples_per_day: usize,
    month_index: usize,
    month_cursor: usize,
    month_sum: f64,
    month_means: Vec<f64>,
    total_sum: f64,
    month_days: [usize; 12],
}

impl MainsClimateAccumulator {
    fn new(len: usize, step_secs: u32) -> Self {
        let samples_per_day = usize::try_from(86_400 / step_secs.max(1)).unwrap_or(0);
        let is_leap = samples_per_day > 0 && len == 366 * samples_per_day;
        let month_days = crate::epw::monthly_day_counts(is_leap);
        Self {
            len,
            samples_per_day,
            month_index: 0,
            month_cursor: 0,
            month_sum: 0.0,
            month_means: Vec::with_capacity(12),
            total_sum: 0.0,
            month_days,
        }
    }

    fn push(&mut self, value: f64) {
        self.total_sum += value;
        if self.month_index < 12 && self.samples_per_day > 0 {
            let month_samples = self.month_days[self.month_index] * self.samples_per_day;
            self.month_sum += value;
            self.month_cursor += 1;
            if self.month_cursor == month_samples {
                self.month_means.push(self.month_sum / month_samples as f64);
                self.month_index += 1;
                self.month_cursor = 0;
                self.month_sum = 0.0;
            }
        }
    }

    fn finish(self) -> (f64, f64) {
        let annual_avg_c = if self.len == 0 {
            20.0
        } else {
            self.total_sum / self.len as f64
        };
        if self.samples_per_day == 0 {
            return (annual_avg_c, 0.0);
        }
        if self.month_means.len() >= 2 {
            let min = self
                .month_means
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            let max = self
                .month_means
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            let range = (max - min).max(0.0);
            return (annual_avg_c, range.max(1.0));
        }
        (annual_avg_c, 0.0)
    }
}

/// The unweighted cooling-month mask a climate cooling fan runs on:
/// `1.0` for a month whose mean dry-bulb is strictly above `63.0 °F`, else
/// `0.0`. The annual duty factor is the mask's mean (`sum(months) / 12.0`).
#[must_use]
pub fn ceiling_fan_months_from_monthly_dry_bulb(monthly_avg_c: &[f64; 12]) -> [f64; 12] {
    let mut months = [0.0_f64; 12];
    for (slot, &t_c) in months.iter_mut().zip(monthly_avg_c) {
        if hares_physics::units::temperature_c_to_f(t_c) > 63.0 {
            *slot = 1.0;
        }
    }
    months
}

impl WeatherTimeSeries {
    /// Number of timesteps in this series.
    #[must_use]
    pub fn len(&self) -> usize {
        self.dry_bulb_c.len()
    }

    /// Returns true when no samples are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The estimated materialized row payload in bytes, when it fits
    /// `usize`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> Option<usize> {
        estimated_series_bytes(self.len(), self.surface_albedo.is_some())
    }

    /// A conservative estimate of every byte this series retains: its
    /// struct, metadata, stamps, and each column's allocated capacity.
    /// Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_retained_memory_bytes(&self) -> usize {
        use crate::memory::{add, mul, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.meta.estimated_heap_bytes());
        bytes = add(bytes, std::mem::size_of::<DesignConditions>());
        bytes = add(
            bytes,
            mul(self.stamps.capacity(), std::mem::size_of::<RecordStamp>()),
        );
        let columns: [&Vec<f64>; 14] = [
            &self.dry_bulb_c,
            &self.dew_point_c,
            &self.rel_humidity_pct,
            &self.pressure_kpa,
            &self.ghi_w_m2,
            &self.dni_w_m2,
            &self.dhi_w_m2,
            &self.wind_speed_m_s,
            &self.wind_dir_deg,
            &self.opaque_sky_cover,
            &self.horizontal_infrared_w_m2,
            &self.sky_temp_c,
            &self.ground_temp_c,
            &self.liquid_precip_m,
        ];
        for column in columns {
            bytes = add(bytes, vec_bytes(column));
        }
        if let Some(albedo) = &self.surface_albedo {
            bytes = add(bytes, vec_bytes(albedo));
        }
        bytes
    }

    /// Whether the file carries Feb 29 records: any stamp dated Feb 29.
    /// A series without stamps (built in code) carries none.
    #[must_use]
    pub fn has_feb29(&self) -> bool {
        self.stamps.iter().any(RecordStamp::is_feb29)
    }

    /// A record stamp's absolute naive datetime under this series'
    /// [`StampConvention`].
    ///
    /// Under [`StampConvention::EpwClosingMinute`], a sub-hourly closing
    /// minute (`1..=59`) inside hour `h` closes an interval in hour `h - 1`,
    /// whereas minute `0` or `60` closes hour `h`. Under
    /// [`StampConvention::Standard`] (ResStock CSV, TMY3, PSM3, and synthetic
    /// series), the raw stamp fields are already absolute clock times.
    #[must_use]
    pub fn record_stamp_datetime(&self, stamp: &RecordStamp) -> Option<chrono::NaiveDateTime> {
        let stamp_time = stamp.stamp_datetime()?;
        match self.meta.stamp_convention {
            StampConvention::Standard => Some(stamp_time),
            StampConvention::EpwClosingMinute => {
                if stamp.minute != 0 && stamp.minute != 60 {
                    stamp_time.checked_sub_signed(chrono::Duration::hours(1))
                } else {
                    Some(stamp_time)
                }
            }
        }
    }

    /// The start instant of the interval covered by `stamp` under this series'
    /// [`StampConvention`] and [`RecordLabel`].
    #[must_use]
    pub fn record_interval_start(&self, stamp: &RecordStamp) -> Option<chrono::NaiveDateTime> {
        let stamp_time = self.record_stamp_datetime(stamp)?;
        let interval = chrono::Duration::seconds(i64::from(self.meta.source_step_secs.max(1)));
        match self.meta.record_label {
            RecordLabel::IntervalEnd => stamp_time.checked_sub_signed(interval),
            RecordLabel::IntervalStart => Some(stamp_time),
        }
    }

    /// The position of the record stamped at absolute time `t` (an hour
    /// field of 24 is the day's last hour, ending at the next midnight).
    /// `None` when no record carries that stamp.
    #[must_use]
    pub fn find_stamp(&self, t: chrono::NaiveDateTime) -> Option<usize> {
        self.stamps
            .iter()
            .position(|stamp| self.record_stamp_datetime(stamp) == Some(t))
    }

    /// The file's own year: the calendar year whose hours the file's
    /// records cover. The covered interval runs from the first record's
    /// interval start to the last record's interval end (an
    /// [`RecordLabel::IntervalEnd`] file's covered interval starts one
    /// interval before its first stamp; an [`RecordLabel::IntervalStart`]
    /// file's ends one interval after its last stamp), and the year that
    /// owns most of those hours is the file's own year: for an
    /// `IntervalEnd` AMY 2018 file stamped 2018-01-01 01:00 to
    /// 2019-01-01 00:00 the covered hours are the hours of 2018, not the
    /// year of the last stamp. `None` when the series carries no dated
    /// stamps (a series built in code).
    #[must_use]
    pub fn file_year(&self) -> Option<i32> {
        use chrono::Datelike;

        let interval = chrono::Duration::seconds(i64::from(self.meta.source_step_secs.max(1)));
        let covered_start = self.record_interval_start(self.stamps.first()?)?;
        let covered_end = self
            .record_interval_start(self.stamps.last()?)?
            .checked_add_signed(interval)?;
        // The covered interval's seconds per calendar year; the majority
        // year is the file's own year. A complete-year file covers one
        // calendar year exactly, so this loop is two iterations there.
        let mut best_year = covered_start.year();
        let mut best_secs: i64 = -1;
        let mut year = covered_start.year();
        while year <= covered_end.year() {
            let year_start = chrono::NaiveDate::from_ymd_opt(year, 1, 1)
                .expect("Jan 1 is a real date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight is a real time");
            let next_start = chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
                .expect("Jan 1 is a real date")
                .and_hms_opt(0, 0, 0)
                .expect("midnight is a real time");
            let lo = covered_start.max(year_start);
            let hi = covered_end.min(next_start);
            let secs = (hi - lo).num_seconds().max(0);
            if secs > best_secs {
                best_secs = secs;
                best_year = year;
            }
            year += 1;
        }
        Some(best_year)
    }

    /// Full-year monthly mean dry-bulb temperatures [°C], indexed January
    /// to December, or `None` when the series does not populate all twelve
    /// calendar months.
    ///
    /// An unstamped series at a native hourly step (or a sub-hourly divisor
    /// of an hour) is a regular full-year array and resolves through the
    /// month-boundary arithmetic the weather parsers share. A stamped series
    /// groups each record by the calendar month of the interval it covers,
    /// reading its [`RecordLabel`] so an interval-end record on the first
    /// moment of a month belongs to the month it closed, and handles leap
    /// years and sub-hourly records. A partial series never substitutes an
    /// annual mean: it returns `None` so climate-dependent callers fail
    /// closed.
    #[must_use]
    pub fn monthly_avg_dry_bulb_c(&self) -> Option<[f64; 12]> {
        if self.dry_bulb_c.is_empty() {
            return None;
        }
        let step = self.meta.source_step_secs;
        if step == 0 || 3600 % step != 0 {
            return None;
        }
        let records_per_hour = (3600 / step) as usize;
        if !self.stamps.is_empty() {
            if self.stamps.len() != self.dry_bulb_c.len() {
                return None;
            }
            let standard_len = 365 * 24 * records_per_hour;
            let leap_len = 366 * 24 * records_per_hour;
            let is_leap = if self.dry_bulb_c.len() == standard_len {
                false
            } else if self.dry_bulb_c.len() == leap_len {
                true
            } else {
                return None;
            };
            let day_counts = crate::epw::monthly_day_counts(is_leap);
            let mut sums = [0.0_f64; 12];
            let mut counts = [0_usize; 12];
            for (value, stamp) in self.dry_bulb_c.iter().zip(&self.stamps) {
                let covered_start = self.record_interval_start(stamp)?;
                let month = covered_start.month0() as usize;
                if month >= 12 {
                    return None;
                }
                sums[month] += *value;
                counts[month] += 1;
            }
            let mut monthly = [0.0_f64; 12];
            for (month, slot) in monthly.iter_mut().enumerate() {
                let expected = day_counts[month] * 24 * records_per_hour;
                if counts[month] != expected {
                    return None;
                }
                *slot = sums[month] / counts[month] as f64;
            }
            return Some(monthly);
        }
        crate::epw::monthly_average_dry_bulb(&self.dry_bulb_c, false, records_per_hour).or_else(
            || crate::epw::monthly_average_dry_bulb(&self.dry_bulb_c, true, records_per_hour),
        )
    }

    /// Indexed access into a specific weather column.
    ///
    /// # Panics
    /// Panics if `timestep_index` is out of bounds.
    #[must_use]
    pub fn get(&self, field: WeatherField, timestep_index: usize) -> f64 {
        match field {
            WeatherField::DryBulbC => self.dry_bulb_c[timestep_index],
            WeatherField::DewPointC => self.dew_point_c[timestep_index],
            WeatherField::RelHumidityPct => self.rel_humidity_pct[timestep_index],
            WeatherField::PressureKpa => self.pressure_kpa[timestep_index],
            WeatherField::GhiWM2 => self.ghi_w_m2[timestep_index],
            WeatherField::DniWM2 => self.dni_w_m2[timestep_index],
            WeatherField::DhiWM2 => self.dhi_w_m2[timestep_index],
            WeatherField::WindSpeedMS => self.wind_speed_m_s[timestep_index],
            WeatherField::WindDirDeg => self.wind_dir_deg[timestep_index],
            WeatherField::OpaqueSkyCover => self.opaque_sky_cover[timestep_index],
            WeatherField::HorizontalInfrared => self.horizontal_infrared_w_m2[timestep_index],
            WeatherField::SkyTempC => self.sky_temp_c[timestep_index],
            WeatherField::GroundTempC => self.ground_temp_c[timestep_index],
            WeatherField::LiquidPrecipM => self.liquid_precip_m[timestep_index],
            WeatherField::SurfaceAlbedo => self
                .surface_albedo
                .as_ref()
                .map_or(DEFAULT_GROUND_ALBEDO, |v| v[timestep_index]),
        }
    }

    /// The fail-closed checks every resample request runs before any
    /// work: the target step is non-zero and the weather-year addressing
    /// resolves (a complete data period, and dated records for an
    /// actual-year run). [`crate::ParsedWeather::resampled`] calls this
    /// before its same-step fast path, so an invalid request fails
    /// identically whether or not the source is already at the target
    /// step.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Resample`] when `target_step_secs` is zero, and
    /// the errors [`WeatherAddressing::new`] returns.
    pub(crate) fn resample_precheck(
        &self,
        target_step_secs: u32,
        weather_year: WeatherYear,
    ) -> Result<WeatherAddressing, WeatherError> {
        if target_step_secs == 0 {
            return Err(WeatherError::Resample(
                "target_step_secs must be > 0".to_string(),
            ));
        }
        WeatherAddressing::new(self, weather_year)
    }

    /// Resolve the series to the run's step, by the EnergyPlus weather
    /// rules:
    ///
    /// - A file at the run's own step: the records are the steps, used
    ///   directly (clone).
    /// - A sub-hourly file (more than one record per hour) at any other
    ///   step: an error naming both intervals. EnergyPlus refuses the run
    ///   the same way: "Number of intervals per hour on Weather file does
    ///   not match specified number of Time Steps Per Hour"
    ///   (`WeatherManager.cc:715-722`).
    /// - An hourly file at a step longer than an hour: the interval mean
    ///   of the records the step covers (EnergyPlus has no timestep
    ///   longer than an hour, so this is a HARES convention).
    /// - An hourly file at a step shorter than an hour: EnergyPlus's
    ///   interpolation
    ///   (`WeatherManager.cc:3043-3128`): every point field is linear
    ///   last-hour interpolation evaluated for the step's end, the wind
    ///   direction interpolates on the circle, the precipitation is the
    ///   weighted depth divided by the steps per hour, the solar fields
    ///   take the midpoint interpolation (the hourly average is the
    ///   hour's midpoint value), the sky temperature is recomputed from
    ///   the interpolated inputs, and the ground temperature and surface
    ///   albedo hold the hour's record.
    ///
    /// `first_hour` and `start` drive the first-hour rule: the first hour
    /// of the run interpolates from hour 24 of the run's first day
    /// (`FirstHour::Hour24`, the default) or hour 1 (`FirstHour::Hour1`),
    /// never from a record before the run's first day.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Resample`] when the intervals are incompatible or
    /// the file does not cover whole days.
    pub fn resample(
        &self,
        target_step_secs: u32,
        first_hour: FirstHour,
        start: chrono::NaiveDateTime,
        weather_year: WeatherYear,
    ) -> Result<Self, WeatherError> {
        // The calendar-date addressing the run's reads use (the typical
        // and actual year rules): the interpolation's first-hour rule and
        // the construction checks resolve records through it.
        let addressing = self.resample_precheck(target_step_secs, weather_year)?;
        let layout = RecordLayout::new(self.meta.source_step_secs, target_step_secs)?;

        match layout {
            RecordLayout::Direct => Ok(self.clone()),
            RecordLayout::Downsample { ratio } => {
                // Downsampling: an hourly file at a step longer than an hour
                // keeps the interval mean of the records the step covers.
                if !self.len().is_multiple_of(ratio) {
                    return Err(WeatherError::Resample(format!(
                        "record count {} not divisible by downsample ratio {ratio}",
                        self.len()
                    )));
                }

                // Instantaneous fields -> mean.
                let dry_bulb_c = mean_downsample(&self.dry_bulb_c, ratio);
                let dew_point_c = mean_downsample(&self.dew_point_c, ratio);
                let rel_humidity_pct = mean_downsample(&self.rel_humidity_pct, ratio);
                let pressure_kpa = mean_downsample(&self.pressure_kpa, ratio);
                let horizontal_infrared_w_m2 =
                    mean_downsample(&self.horizontal_infrared_w_m2, ratio);
                let ground_temp_c = mean_downsample(&self.ground_temp_c, ratio);
                let opaque_sky_cover = mean_downsample(&self.opaque_sky_cover, ratio);

                // Recompute sky temperature from downsampled inputs (same rationale as
                // the interpolation: T_sky is non-linear in its inputs, so averaging
                // T_sky is inconsistent with averaging the input fields).
                let sky_temp_c: Vec<f64> = dry_bulb_c
                    .iter()
                    .zip(&dew_point_c)
                    .zip(&rel_humidity_pct)
                    .zip(&horizontal_infrared_w_m2)
                    .zip(&opaque_sky_cover)
                    .map(|((((&db, &dp), &rh), &ir), &osc)| {
                        compute_sky_temp_c(ir, db, dp, rh, osc, SkyTempModel::default())
                    })
                    .collect();

                Ok(Self {
                    meta: WeatherMeta {
                        source_step_secs: target_step_secs,
                        record_label: RecordLabel::IntervalEnd,
                        stamp_convention: StampConvention::Standard,
                        ..self.meta.clone()
                    },
                    design_conditions: self.design_conditions,
                    stamps: Vec::new(),
                    dry_bulb_c,
                    dew_point_c,
                    rel_humidity_pct,
                    pressure_kpa,
                    horizontal_infrared_w_m2,
                    sky_temp_c,
                    ground_temp_c,
                    opaque_sky_cover,
                    wind_speed_m_s: mean_downsample(&self.wind_speed_m_s, ratio),
                    wind_dir_deg: mean_downsample(&self.wind_dir_deg, ratio),
                    // Solar fields -> mean (average irradiance preserves energy).
                    ghi_w_m2: mean_downsample(&self.ghi_w_m2, ratio),
                    dni_w_m2: mean_downsample(&self.dni_w_m2, ratio),
                    dhi_w_m2: mean_downsample(&self.dhi_w_m2, ratio),
                    // Accumulated depth -> sum.
                    liquid_precip_m: sum_downsample(&self.liquid_precip_m, ratio),
                    // Surface property -> mean. Mean is acceptable for downsampling albedo
                    // because reflected solar is linear in albedo: mean(albedo) * GHI equals
                    // mean(albedo * GHI) when GHI is constant within the block.
                    surface_albedo: self
                        .surface_albedo
                        .as_ref()
                        .map(|v| mean_downsample(v, ratio)),
                })
            }
            RecordLayout::Interpolate { steps_per_hour } => {
                // An hourly file at a step shorter than an hour: the EnergyPlus
                // interpolation.
                self.interpolate_hourly_records(steps_per_hour, first_hour, start, &addressing)
            }
        }
    }

    /// The EnergyPlus interpolation of an hourly file at a step shorter
    /// than an hour: one output row per step, the point fields linear
    /// last-hour interpolation evaluated for the step's end
    /// (`Value_TimeStep = LastHourValue * Weight_LastHour +
    /// ThisHourValue * Weight_ThisHour`, `Weight_ThisHour =
    /// CurrentTimeStep / NumberOfTimeStepsInHour`; Input Output Reference,
    /// "Weather Data Hourly Interpolation"), the wind direction on the
    /// circle, the precipitation divided by the steps per hour, the sky
    /// temperature recomputed from the row's interpolated inputs
    /// (`calcSky`, `WeatherManager.cc:3106-3113`), and the held fields at
    /// the hour's record.
    ///
    /// The previous hour's record of the run's first hour is the record
    /// `first_hour` names (hour 24 or hour 1 of the run's first day,
    /// `WeatherManager.cc:3050-3056`); every later hour interpolates from
    /// the previous hour's own record, day boundaries included (the
    /// previous day's hour 24), and the file's first hour carries the
    /// file's last record for runs that read past the year's end. No step
    /// reads a record before the run's first day.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Resample`] when the file does not cover whole days.
    fn interpolate_hourly_records(
        &self,
        steps_per_hour: usize,
        first_hour: FirstHour,
        start: chrono::NaiveDateTime,
        addressing: &WeatherAddressing,
    ) -> Result<Self, WeatherError> {
        let layout =
            HourlyInterpolationLayout::new(self, steps_per_hour, first_hour, start, addressing)?;
        let rows = layout.len * layout.steps_per_hour;
        let mut out = Self {
            meta: WeatherMeta {
                source_step_secs: u32::try_from(3600 / layout.steps_per_hour)
                    .expect("the steps per hour divide 3600"),
                record_label: RecordLabel::IntervalEnd,
                stamp_convention: StampConvention::Standard,
                ..self.meta.clone()
            },
            design_conditions: self.design_conditions,
            stamps: Vec::new(),
            dry_bulb_c: vec![0.0; rows],
            dew_point_c: vec![0.0; rows],
            rel_humidity_pct: vec![0.0; rows],
            pressure_kpa: vec![0.0; rows],
            ghi_w_m2: vec![0.0; rows],
            dni_w_m2: vec![0.0; rows],
            dhi_w_m2: vec![0.0; rows],
            wind_speed_m_s: vec![0.0; rows],
            wind_dir_deg: vec![0.0; rows],
            opaque_sky_cover: vec![0.0; rows],
            horizontal_infrared_w_m2: vec![0.0; rows],
            sky_temp_c: vec![0.0; rows],
            ground_temp_c: vec![0.0; rows],
            liquid_precip_m: vec![0.0; rows],
            surface_albedo: self.surface_albedo.as_ref().map(|_| vec![0.0; rows]),
        };
        for row in 0..rows {
            let value = layout.row(self, row);
            out.dry_bulb_c[row] = value.dry_bulb_c;
            out.dew_point_c[row] = value.dew_point_c;
            out.rel_humidity_pct[row] = value.rel_humidity_pct;
            out.pressure_kpa[row] = value.pressure_kpa;
            out.ghi_w_m2[row] = value.ghi_w_m2;
            out.dni_w_m2[row] = value.dni_w_m2;
            out.dhi_w_m2[row] = value.dhi_w_m2;
            out.wind_speed_m_s[row] = value.wind_speed_m_s;
            out.wind_dir_deg[row] = value.wind_dir_deg;
            out.opaque_sky_cover[row] = value.opaque_sky_cover;
            out.horizontal_infrared_w_m2[row] = value.horizontal_infrared_w_m2;
            out.sky_temp_c[row] = value.sky_temp_c;
            out.ground_temp_c[row] = value.ground_temp_c;
            out.liquid_precip_m[row] = value.liquid_precip_m;
            if let Some(albedo) = out.surface_albedo.as_mut() {
                albedo[row] = value.ground_albedo;
            }
        }
        let solar_weights: Vec<f64> = (1..=layout.steps_per_hour)
            .map(|ts| solar_interpolation_weight(layout.steps_per_hour, ts))
            .collect();
        tracing::debug!(
            steps_per_hour = layout.steps_per_hour,
            weights = ?solar_weights,
            "the solar interpolation weights"
        );
        for day in 0..layout.len / 24 {
            let k = day * 24;
            let prev =
                prev_record_index(k, layout.first_hour_k, layout.first_hour_prev, layout.len);
            tracing::debug!(
                day,
                first_step_record = k,
                previous_record = prev,
                weight_this_hour = 1.0 / layout.steps_per_hour as f64,
                "weather interpolation, the day's first step"
            );
        }
        Ok(out)
    }
}

/// The previous hour's record index for the interpolation of hour `k`:
/// the run's first hour reads the record the first-hour rule names, every
/// other hour the previous hour's own record, day boundaries included;
/// the file's first hour carries the file's last record for runs that
/// read past the year's end.
fn prev_record_index(k: usize, first_hour_k: usize, first_hour_prev: usize, len: usize) -> usize {
    if k == first_hour_k {
        first_hour_prev
    } else if k == 0 {
        len - 1
    } else {
        k - 1
    }
}

/// The calendar-date addressing of a weather file's records: which file
/// record a run step at a given local standard time reads. Records are
/// addressed by the local standard time date and hour (the site's
/// standard offset), never by the civil time of a `civil_timezone` with
/// daylight saving, and never by a running index.
///
/// `Typical`: the file's month, day and hour address the records
/// whatever the stamps' years (a run past Dec 31 continues at Jan 1 of
/// the file, wrap by day of year). `Actual`: the run is checked against
/// the file's own dated stamps.
#[derive(Debug, Clone)]
pub struct WeatherAddressing {
    year: WeatherYear,
    /// The file's interval per record, in seconds.
    file_interval_secs: u32,
    records_per_hour: usize,
    /// The file's day count (its record count divided by 24 times its
    /// records per hour).
    file_days: usize,
    /// The file's record count.
    file_len: usize,
    /// `Actual` only: (record date, the record's position within its
    /// day) -> the record's row. The key's position-within-day is the
    /// record's own slot (its stamp's hour at the file's interval), so a
    /// step at local standard time `t` looks up `(t's date, t's seconds
    /// of day / interval)`.
    actual_index: Option<std::collections::HashMap<(chrono::NaiveDate, u32), usize>>,
    /// `Actual` only: the file's dated range, from its first stamp's
    /// interval start to its last stamp's interval end. An `IntervalEnd`
    /// file's range runs from its first stamp less one interval to its
    /// last stamp.
    actual_range: Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)>,
}

impl WeatherAddressing {
    /// Heap storage retained by actual-year record addressing.
    #[must_use]
    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        self.actual_index
            .as_ref()
            .map_or(0, crate::memory::hash_map_bytes)
    }

    /// The addressing for one parsed file under one weather-year rule.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] when the file's data period is not a
    /// complete year (naming the period and the inputs that need a
    /// complete year), or `Actual` is requested over a file with no
    /// dated stamps.
    pub fn new(series: &WeatherTimeSeries, year: WeatherYear) -> Result<Self, WeatherError> {
        let period = series.meta.data_period;
        if !period.is_complete_year() {
            return Err(WeatherError::Validation(format!(
                "the weather file's data period {period} is not a complete year: every weather \
                 file must cover Jan 1 to Dec 31, because the water mains annual mean and \
                 monthly range and the ground temperature derived from twelve monthly dry-bulb \
                 means need a complete year; EnergyPlus runs a partial typical period when the \
                 run lies inside it, but HARES derives the mains from the weather file and \
                 substitutes no value it was not given"
            )));
        }
        let file_interval_secs = series.meta.source_step_secs;
        let records_per_hour = usize::from((3600 / file_interval_secs.max(1)) as u16).max(1);
        let file_days = series.len() / (24 * records_per_hour);
        let file_len = series.len();
        let (actual_index, actual_range) = match year {
            WeatherYear::Typical => (None, None),
            WeatherYear::Actual => {
                if series.stamps.len() != series.len() || series.stamps.is_empty() {
                    return Err(WeatherError::Validation(
                        "an actual-year run needs a weather file with dated records; this \
                         weather series carries none"
                            .to_string(),
                    ));
                }
                use chrono::Timelike;

                let mut index = std::collections::HashMap::with_capacity(series.len());
                let interval_secs = file_interval_secs.max(1);
                for (i, stamp) in series.stamps.iter().enumerate() {
                    let covered_start = series.record_interval_start(stamp).ok_or_else(|| {
                        WeatherError::Validation(format!(
                            "weather record {i} has an invalid timestamp: \
                             {:04}-{:02}-{:02} {:02}:{:02}",
                            stamp.year, stamp.month, stamp.day, stamp.hour, stamp.minute
                        ))
                    })?;
                    let secs_of_day = covered_start.hour() * 3600
                        + covered_start.minute() * 60
                        + covered_start.second();
                    let slot = secs_of_day / interval_secs;
                    index.insert((covered_start.date(), slot), i);
                }
                let interval = chrono::Duration::seconds(i64::from(interval_secs));
                let first_start = series
                    .record_interval_start(&series.stamps[0])
                    .expect("validated first stamp above");
                let last_start = series
                    .record_interval_start(series.stamps.last().expect("non-empty"))
                    .expect("validated last stamp above");
                let range = (first_start, last_start + interval);
                (Some(index), Some(range))
            }
        };
        Ok(Self {
            year,
            file_interval_secs,
            records_per_hour,
            file_days,
            file_len,
            actual_index,
            actual_range,
        })
    }

    /// The weather-year rule the addressing was built under.
    #[must_use]
    pub fn year(&self) -> WeatherYear {
        self.year
    }

    /// The file's day count.
    #[must_use]
    pub fn file_days(&self) -> usize {
        self.file_days
    }

    /// The file's dated range, for `Actual`: from the first stamp's
    /// interval start to the last stamp's interval end.
    #[must_use]
    pub fn actual_range(&self) -> Option<(chrono::NaiveDateTime, chrono::NaiveDateTime)> {
        self.actual_range
    }

    /// The day index (0-based) of `date` in the file's own calendar: a
    /// 366-day file is indexed by the leap calendar's ordinal, a 365-day
    /// file (and any shorter series) by the shared 365-day ordinal, whose
    /// leap-year rule maps a date after Feb 29 one slot back. The modulo
    /// wraps a day index past the file's own days at the file's Jan 1
    /// (wrap by day of year) and keeps short series addressable.
    #[must_use]
    pub fn typical_day_index(&self, date: chrono::NaiveDate) -> u32 {
        let ordinal = if self.file_days == 366 {
            // The file's own leap calendar: the month-and-day slot of a
            // 366-day file, independent of the run year.
            chrono::NaiveDate::from_ymd_opt(2020, date.month(), date.day())
                .expect("a real month and day")
                .ordinal()
        } else {
            hares_types::schedule_day_ordinal(&date)
        };
        (ordinal - 1) % self.file_days.max(1) as u32
    }

    /// The file record (0-based row) the run step starting at `t` (local
    /// standard time) reads.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] when `Actual` addressing finds no
    /// record for the step's date and hour: the step lies outside the
    /// file's dated records.
    pub fn record_at(&self, t: chrono::NaiveDateTime) -> Result<usize, WeatherError> {
        use chrono::Timelike;
        let secs_of_day = t.hour() * 3600 + t.minute() * 60 + t.second();
        let slot = secs_of_day / self.file_interval_secs;
        match &self.actual_index {
            None => {
                let day = self.typical_day_index(t.date());
                // The modulo wraps a slot past the file's own records at
                // the file's Jan 1 and keeps a short (sub-year) series
                // addressable; for a complete-year file the index is
                // always inside and the modulo is a no-op.
                Ok((day as usize * 24 * self.records_per_hour + slot as usize)
                    % self.file_len.max(1))
            }
            Some(index) => index.get(&(t.date(), slot)).copied().ok_or_else(|| {
                WeatherError::Validation(format!(
                    "no weather record covers local standard time {t}: the step's date and hour \
                     are outside the file's dated records"
                ))
            }),
        }
    }

    /// Whether the run's calendar interval `[start, end)` can be addressed
    /// by this file under the `Actual` rule: every Feb 29 the interval
    /// includes must have records (a run that includes a leap year with a
    /// file that has no Feb 29 fails naming the year), and the interval's
    /// first and last steps must lie inside the file's dated records.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] naming the year or both ranges.
    pub fn check_actual_run(
        &self,
        start: chrono::NaiveDateTime,
        end: chrono::NaiveDateTime,
        step_secs: u32,
    ) -> Result<(), WeatherError> {
        let Some(range) = self.actual_range else {
            return Ok(());
        };
        // Every Feb 29 the run includes must have records.
        for year in start.year()..=end.year() {
            if !is_leap(year) {
                continue;
            }
            let Some(feb29) = chrono::NaiveDate::from_ymd_opt(year, 2, 29) else {
                continue;
            };
            let feb29_start = feb29.and_hms_opt(0, 0, 0).expect("midnight");
            let feb29_end = feb29
                .succ_opt()
                .expect("a date after Feb 29")
                .and_hms_opt(0, 0, 0)
                .expect("midnight");
            if feb29_start < end && feb29_end > start {
                let covered = self
                    .actual_index
                    .as_ref()
                    .map(|index| index.keys().any(|(date, _)| *date == feb29))
                    .unwrap_or(false);
                if !covered {
                    return Err(WeatherError::Validation(format!(
                        "the actual-year run includes {year}, a leap year, but the weather file \
                         has no Feb 29 records: an actual-year run over a file that does not \
                         cover Feb 29 of a leap year cannot simulate that day"
                    )));
                }
            }
        }
        // The interval's first and last steps must lie inside the file's
        // dated records.
        let last_step = end - chrono::Duration::seconds(i64::from(step_secs));
        for t in [start, last_step] {
            if self.record_at(t).is_err() {
                return Err(WeatherError::Validation(format!(
                    "the actual-year run {} to {} lies outside the weather file's dated records \
                     {} to {}: the run's first and last steps must lie inside the file's own \
                     dates",
                    start.date(),
                    end,
                    range.0,
                    range.1
                )));
            }
        }
        Ok(())
    }
}

fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// The circular interpolation of one direction pair at one weight: the
/// shortest arc, as the engine's circular interpolation has always
/// computed it (EnergyPlus's `interpolateWindDirection`,
/// `WeatherManager.cc:3174-3188`). An endpoint outside `[0, 360)` (a
/// sentinel or NaN) falls back to holding the previous hour's value.
fn circular_interp(prev: f64, cur: f64, weight: f64) -> f64 {
    fn is_valid_angle(v: f64) -> bool {
        v.is_finite() && (0.0..360.0).contains(&v)
    }
    if !is_valid_angle(prev) || !is_valid_angle(cur) {
        return prev;
    }
    let delta = ((cur - prev + 180.0).rem_euclid(360.0)) - 180.0;
    (prev + weight * delta).rem_euclid(360.0)
}

impl std::fmt::Display for RecordLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::IntervalEnd => "interval_end",
            Self::IntervalStart => "interval_start",
        })
    }
}

/// Downsample by computing the mean of consecutive `ratio`-sized blocks.
///
/// Used for instantaneous fields (temperature, pressure, humidity, wind) and
/// period-average solar irradiance when aggregating sub-hourly data to coarser
/// resolution. For solar, mean of sub-interval averages equals the average over
/// the coarser interval, preserving total energy (energy = mean_irradiance x duration).
fn mean_downsample(values: &[f64], ratio: usize) -> Vec<f64> {
    let inv = 1.0 / ratio as f64;
    values
        .chunks_exact(ratio)
        .map(|chunk| chunk.iter().sum::<f64>() * inv)
        .collect()
}

/// Downsample by summing consecutive `ratio`-sized blocks.
///
/// Used for accumulated fields (e.g. precipitation depth) where the
/// coarser-resolution value must equal the total over the sub-intervals.
fn sum_downsample(values: &[f64], ratio: usize) -> Vec<f64> {
    values
        .chunks_exact(ratio)
        .map(|chunk| chunk.iter().sum::<f64>())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        DataPeriod, FirstHour, PressureSource, RecordLabel, StampConvention, WeatherDstDates,
        WeatherError, WeatherField, WeatherMeta, WeatherTimeSeries, WeatherYear,
        ceiling_fan_months_from_monthly_dry_bulb, solar_interpolation_weight,
    };
    use chrono::NaiveDate;
    use chrono::{Datelike, Timelike as _};

    /// The start every test's resample reads from: the file's own first
    /// midnight, unless a test's first-hour rule needs another day.
    fn start_midnight(day: u32) -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2019, 1, day)
            .expect("a valid date")
            .and_hms_opt(0, 0, 0)
            .expect("a valid midnight")
    }

    fn meta() -> WeatherMeta {
        WeatherMeta {
            location: "Test Site".to_string(),
            latitude: 39.74,
            longitude: -104.99,
            timezone_offset_h: -7.0,
            elevation_m: 1600.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: RecordLabel::IntervalEnd,
            stamp_convention: StampConvention::Standard,
            data_period: DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: PressureSource::Explicit,
            timezone_source: crate::WeatherTimezoneSource::Explicit,
        }
    }

    /// A one-day hourly series (24 records) with the hour values the
    /// field-wise `hour_values` closures set, every other field 0.0.
    fn hourly_series(hour_values: &[f64]) -> WeatherTimeSeries {
        assert_eq!(hour_values.len(), 24, "the test series covers one day");
        WeatherTimeSeries {
            meta: meta(),
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: hour_values.to_vec(),
            dew_point_c: vec![0.0; 24],
            rel_humidity_pct: vec![0.0; 24],
            pressure_kpa: vec![0.0; 24],
            ghi_w_m2: vec![0.0; 24],
            dni_w_m2: vec![0.0; 24],
            dhi_w_m2: vec![0.0; 24],
            wind_speed_m_s: vec![0.0; 24],
            wind_dir_deg: vec![0.0; 24],
            opaque_sky_cover: vec![0.0; 24],
            horizontal_infrared_w_m2: vec![0.0; 24],
            sky_temp_c: vec![0.0; 24],
            ground_temp_c: vec![0.0; 24],
            liquid_precip_m: vec![0.0; 24],
            surface_albedo: None,
        }
    }

    /// A two-day hourly series (48 records): day 1's values then day 2's.
    fn two_day_series(day1: &[f64], day2: &[f64]) -> WeatherTimeSeries {
        let mut series = hourly_series(day1);
        series.dry_bulb_c.extend_from_slice(day2);
        for column in [
            &mut series.dew_point_c,
            &mut series.rel_humidity_pct,
            &mut series.pressure_kpa,
            &mut series.ghi_w_m2,
            &mut series.dni_w_m2,
            &mut series.dhi_w_m2,
            &mut series.wind_speed_m_s,
            &mut series.wind_dir_deg,
            &mut series.opaque_sky_cover,
            &mut series.horizontal_infrared_w_m2,
            &mut series.sky_temp_c,
            &mut series.ground_temp_c,
            &mut series.liquid_precip_m,
        ] {
            column.extend(std::iter::repeat_n(0.0, 24));
        }
        series
    }

    #[test]
    fn get_returns_column_value() {
        let mut series = hourly_series(&[10.0; 24]);
        series.wind_dir_deg[1] = 190.0;
        assert_eq!(series.get(WeatherField::WindDirDeg, 1), 190.0);
        assert_eq!(series.get(WeatherField::PressureKpa, 0), 0.0);
    }

    /// The point fields' published weights: four steps per hour read
    /// `last * (1 - ts/N) + this * ts/N` for ts 1 to 4, bitwise.
    #[test]
    fn point_weights_match_io_reference_four_steps() {
        // Day 1 hour 24 at 0.0, day 2 hour 1 at 4.0; the run starts on
        // day 1, so the day-2 hour-1 steps are no first hour: they read
        // the previous day's hour-24 record as last hour.
        let mut day1 = vec![0.0; 24];
        let mut day2 = vec![0.0; 24];
        day1[23] = 0.0;
        day2[0] = 4.0;
        let series = two_day_series(&day1, &day2);
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        assert_eq!(out.len(), 48 * 4);
        let n = 4.0_f64;
        for ts in 1..=4_usize {
            let w = (ts as f64 / n).min(1.0);
            let expected = 0.0 * (1.0 - w) + 4.0 * w;
            assert_eq!(
                out.dry_bulb_c[24 * 4 + ts - 1],
                expected,
                "the day-2 hour-1 step {ts} reads the published weight"
            );
        }
    }

    /// Six steps per hour read the published 1/6-to-6/6 weights.
    #[test]
    fn point_weights_match_io_reference_six_steps() {
        let day1 = vec![0.0; 24];
        let mut day2 = vec![0.0; 24];
        day2[0] = 6.0;
        let series = two_day_series(&day1, &day2);
        let out = series
            .resample(
                600,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let n = 6.0_f64;
        for ts in 1..=6_usize {
            let w = (ts as f64 / n).min(1.0);
            let expected = 0.0 * (1.0 - w) + 6.0 * w;
            assert_eq!(
                out.dry_bulb_c[24 * 6 + ts - 1],
                expected,
                "the day-2 hour-1 step {ts} reads the published weight"
            );
        }
    }

    /// The wind direction interpolates on the circle with the same
    /// weights: 350 degrees to 10 degrees over four steps reads 355, 0,
    /// 5 and 10.
    #[test]
    fn wind_direction_interpolates_on_the_circle() {
        let mut series = hourly_series(&[0.0; 24]);
        series.wind_dir_deg = vec![0.0; 24];
        series.wind_dir_deg[0] = 350.0;
        series.wind_dir_deg[1] = 10.0;
        // The run's first hour is hour 1; read hour 2's rows, whose
        // previous hour is hour 1: 350 to 10 over four steps.
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let expected = [355.0, 0.0, 5.0, 10.0];
        for (ts, expected_value) in expected.iter().enumerate() {
            assert_eq!(
                out.wind_dir_deg[4 + ts],
                *expected_value,
                "the hour-2 step {} interpolates on the circle",
                ts + 1
            );
        }
    }

    /// The precipitation is the weighted hourly depth divided by the
    /// steps per hour: hourly depths 2.0 mm then 6.0 mm at 900 s read
    /// (2.0*0.75 + 6.0*0.25)/4 and so on to 6.0/4.
    #[test]
    fn precipitation_is_interpolated_then_divided_by_steps_per_hour() {
        let mut series = hourly_series(&[0.0; 24]);
        series.liquid_precip_m = vec![0.0; 24];
        series.liquid_precip_m[0] = 2.0;
        series.liquid_precip_m[1] = 6.0;
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let n = 4.0_f64;
        for (ts, (w_prev, w_this)) in [(0.75, 0.25), (0.5, 0.5), (0.25, 0.75), (0.0, 1.0)]
            .iter()
            .enumerate()
        {
            let expected_value = (2.0 * w_prev + 6.0 * w_this) / n;
            assert_eq!(
                out.liquid_precip_m[4 + ts],
                expected_value,
                "the hour-2 step {} divides the weighted depth by the steps per hour",
                ts + 1
            );
        }
    }

    /// A sub-hourly file whose interval differs from the step is a
    /// construction error naming both intervals.
    #[test]
    fn subhourly_file_interval_must_equal_the_step() {
        let mut series = hourly_series(&[0.0; 24]);
        series.meta.source_step_secs = 900;
        for step in [300, 1800] {
            let err = series
                .resample(
                    step,
                    FirstHour::default(),
                    start_midnight(1),
                    WeatherYear::Typical,
                )
                .expect_err("the interval mismatch is an error");
            assert!(err.to_string().contains("900"), "{err}");
            assert!(err.to_string().contains(&step.to_string()), "{err}");
        }
    }

    /// A step that does not divide the hour is an error.
    #[test]
    fn resample_rejects_non_divisor_step() {
        let series = hourly_series(&[0.0; 24]);
        let err = series
            .resample(
                7,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect_err("non-divisor timestep should fail");
        assert!(matches!(err, WeatherError::Resample(_)));
        assert!(err.to_string().contains("divide the hour"), "{err}");
    }

    #[test]
    fn resample_same_resolution_returns_clone() {
        let series = hourly_series(&[0.0; 24]);
        let resampled = series
            .resample(
                3600,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("same-res should succeed");
        assert_eq!(resampled, series);
    }

    /// An hourly file at a step longer than an hour keeps the interval
    /// mean of the records the step covers.
    #[test]
    fn resample_downsample_mean() {
        let mut day1 = vec![0.0; 24];
        day1[0] = 10.0;
        day1[1] = 12.0;
        day1[2] = 14.0;
        day1[3] = 16.0;
        let series = two_day_series(&day1, &[0.0; 24]);
        let down = series
            .resample(
                7200,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("downsample should succeed");
        assert_eq!(down.len(), 24);
        // The two-hour step's mean covers records 0 and 1: 10 and 12.
        assert!((down.dry_bulb_c[0] - 11.0).abs() < 1e-12);
        assert_eq!(down.meta.source_step_secs, 7200);
    }

    /// The ground temperature and surface albedo hold the hour's record.
    #[test]
    fn ground_and_albedo_hold_the_hours_record() {
        let mut series = hourly_series(&[0.0; 24]);
        series.ground_temp_c = (0..24).map(|h| 10.0 + h as f64 * 0.1).collect();
        series.surface_albedo = Some((0..24).map(|h| 0.2 + h as f64 * 0.01).collect());
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        for h in 0..24 {
            for ts in 1..=4 {
                let row = h * 4 + ts - 1;
                assert_eq!(out.ground_temp_c[row], 10.0 + h as f64 * 0.1);
                assert_eq!(
                    out.surface_albedo.as_ref().expect("albedo")[row],
                    0.2 + h as f64 * 0.01
                );
            }
        }
    }

    /// The solar weights reproduce EnergyPlus's table for four and six
    /// steps: records 400 (previous hour), 800 (this hour), 0 (next
    /// hour); the four 900 s steps of the this-hour read 700, 800, 600,
    /// 400; the six 600 s steps read the N = 6 weights' values.
    #[test]
    fn solar_weights_match_energyplus_four_steps() {
        let mut series = hourly_series(&[0.0; 24]);
        series.ghi_w_m2 = vec![0.0; 24];
        series.ghi_w_m2[0] = 400.0;
        series.ghi_w_m2[1] = 800.0;
        // The run starts at hour 2: hour 2's rows read prev = hour 1
        // (400), this = hour 2 (800), next = hour 3 (0).
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let expected = [700.0, 800.0, 600.0, 400.0];
        for (ts, expected_value) in expected.iter().enumerate() {
            assert_eq!(
                out.ghi_w_m2[4 + ts],
                *expected_value,
                "the hour-2 step {} reads the published solar weight",
                ts + 1
            );
        }
    }

    /// Six steps per hour: the N = 6 weights (4/6, 5/6, 1.0, 5/6, 4/6,
    /// 3/6) on records 400 previous, 800 this, 0 next.
    #[test]
    fn solar_weights_match_energyplus_six_steps() {
        let mut series = hourly_series(&[0.0; 24]);
        series.ghi_w_m2 = vec![0.0; 24];
        series.ghi_w_m2[0] = 400.0;
        series.ghi_w_m2[1] = 800.0;
        let out = series
            .resample(
                600,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let weights: Vec<f64> = (1..=6)
            .map(|ts| solar_interpolation_weight(6, ts))
            .collect();
        for ts in 1..=6_usize {
            let wgt = weights[ts - 1];
            let (prev_w, next_w) = if wgt == 1.0 {
                (0.0, 0.0)
            } else if 2 * ts < 6 {
                (1.0 - wgt, 0.0)
            } else {
                (0.0, 1.0 - wgt)
            };
            let expected = 400.0 * prev_w + 800.0 * wgt + 0.0 * next_w;
            assert_eq!(
                out.ghi_w_m2[6 + ts - 1],
                expected,
                "the hour-2 step {ts} reads the published solar weight"
            );
        }
    }

    /// The weight function reproduces EnergyPlus's odd-N tables: 5/6,
    /// 5/6, 0.5 for N = 3, and `1 - 1/10` for the two middle steps of
    /// N = 5.
    #[test]
    fn solar_weights_match_energyplus_odd_steps() {
        let n3: Vec<f64> = (1..=3)
            .map(|ts| solar_interpolation_weight(3, ts))
            .collect();
        assert_eq!(n3, vec![5.0 / 6.0, 5.0 / 6.0, 0.5]);
        let n5: Vec<f64> = (1..=5)
            .map(|ts| solar_interpolation_weight(5, ts))
            .collect();
        assert_eq!(n5[1], 1.0 - 1.0 / 10.0);
        assert_eq!(n5[2], 1.0 - 1.0 / 10.0);
        // The even and odd tables' boundary steps: N = 1 takes 0.5.
        assert_eq!(solar_interpolation_weight(1, 1), 0.5);
    }

    /// After the half hour of hour 24, the next-hour value is hour 1 of
    /// the same day's records, never the next day's hour 1.
    #[test]
    fn solar_hour24_takes_hour1_of_the_same_day_after_the_half_hour() {
        let mut day1 = vec![0.0; 24];
        let mut day2 = vec![0.0; 24];
        day1[0] = 100.0;
        day1[22] = 300.0;
        day1[23] = 500.0;
        day2[0] = 900.0;
        let mut series = two_day_series(&day1, &day2);
        // The GHI records: day 1's hours 1, 23 and 24, and the next
        // day's hour 1, carry the test's values.
        series.ghi_w_m2 = vec![0.0; 48];
        series.ghi_w_m2[0] = 100.0;
        series.ghi_w_m2[22] = 300.0;
        series.ghi_w_m2[23] = 500.0;
        series.ghi_w_m2[24] = 900.0;
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let expected = [
            500.0 * 0.75 + 300.0 * 0.25,
            500.0,
            500.0 * 0.75 + 100.0 * 0.25,
            500.0 * 0.5 + 100.0 * 0.5,
        ];
        for (ts, expected_value) in expected.iter().enumerate() {
            assert_eq!(
                out.ghi_w_m2[23 * 4 + ts],
                *expected_value,
                "the hour-24 step {} blends with the same day's hour 1, never the next day's",
                ts + 1
            );
        }
    }

    /// The run's first hour's solar previous-hour record is the record
    /// the first-hour rule names: hour 24 of the first day by default,
    /// hour 1 under `Hour1`.
    #[test]
    fn solar_first_hour_uses_hour24_of_the_first_day() {
        let mut series = hourly_series(&[0.0; 24]);
        series.ghi_w_m2[0] = 100.0;
        series.ghi_w_m2[1] = 200.0;
        series.ghi_w_m2[23] = 500.0;
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        // Under Hour24: the first hour's previous-hour record is hour 24
        // (500). The four steps read (100 * 0.75 + 500 * 0.25), 100,
        // (100 * 0.75 + 200 * 0.25) and (100 * 0.5 + 200 * 0.5).
        let expected = [
            100.0 * 0.75 + 500.0 * 0.25,
            100.0,
            100.0 * 0.75 + 200.0 * 0.25,
            100.0 * 0.5 + 200.0 * 0.5,
        ];
        for (ts, expected_value) in expected.iter().enumerate() {
            assert_eq!(
                out.ghi_w_m2[ts],
                *expected_value,
                "the run's first hour's step {} reads the first-day rule's record",
                ts + 1
            );
        }
        // Under Hour1: the previous-hour record is hour 1 itself, so the
        // first step reads 100 throughout and the rest are unchanged.
        let out_hour1 = series
            .resample(
                900,
                FirstHour::Hour1,
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        assert_eq!(out_hour1.ghi_w_m2[0], 100.0);
        assert_eq!(out_hour1.ghi_w_m2[1], 100.0);
        assert_eq!(out_hour1.ghi_w_m2[2], 100.0 * 0.75 + 200.0 * 0.25);
        assert_eq!(out_hour1.ghi_w_m2[3], 100.0 * 0.5 + 200.0 * 0.5);
    }

    /// The warm-up days repeat the run's first day: the per-step weather
    /// evaluation is a function of the step index, and a warm-up day
    /// replays the run's first day's step indices (the loop resets the
    /// clock's step counter), so the first hour of warm-up day 1, of
    /// warm-up day 2 and of the run's first day each read the same four
    /// solar values. The rows the second day's indices would carry if the
    /// clock did not reset are different (they read the previous day's
    /// hour 24), so a loop that forgot the reset would fail here.
    #[test]
    fn warmup_days_repeat_the_first_hour_rule() {
        let mut series = hourly_series(&[0.0; 24]);
        series.ghi_w_m2[0] = 100.0;
        series.ghi_w_m2[1] = 200.0;
        series.ghi_w_m2[23] = 500.0;
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        // The first hour's four steps, the rows steps 0 to 3 read on every
        // warm-up day and on the run's first day alike: (200, 100, 125,
        // 150) under Hour24.
        let first_hour: Vec<f64> = out.ghi_w_m2[..4].to_vec();
        let expected = [
            100.0 * 0.75 + 500.0 * 0.25,
            100.0,
            100.0 * 0.75 + 200.0 * 0.25,
            100.0 * 0.5 + 200.0 * 0.5,
        ];
        assert_eq!(
            first_hour, expected,
            "the first hour's rows carry the first-hour rule"
        );
        // Every warm-up day replays the run's first day's step indices (the
        // loop resets the clock's step counter), so the first hour of
        // warm-up day 1, of warm-up day 2 and of the run's first day each
        // read these same four rows: the evaluation is a function of the
        // step index, and the rows are the table's own 0 to 3.
        assert_eq!(
            out.ghi_w_m2[..4],
            expected,
            "the rows the warm-up days and the run's first day read are the table's first four"
        );
    }

    #[test]
    fn detect_epw_by_extension() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("test.epw");
        std::fs::write(&path, "dummy").expect("write temp file");
        let fmt = super::detect_weather_format(&path).expect("should detect EPW");
        assert_eq!(fmt, super::WeatherFormat::Epw);
    }

    #[test]
    fn detect_psm3_csv() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("weather.csv");
        let header = "\
Source,Location ID,City,State,Country,Latitude,Longitude,Time Zone,Elevation,Local Time Zone\n\
NSRDB,155561,-,-,-,40.53,-105.06,-7,1525,-7\n\
Year,Month,Day,Hour,Minute,DHI,DNI,GHI,Temperature,Pressure,Dew Point,Relative Humidity,Wind Speed,Wind Direction\n";
        std::fs::write(&path, header).expect("write temp file");
        let fmt = super::detect_weather_format(&path).expect("should detect PSM3");
        assert_eq!(fmt, super::WeatherFormat::Psm3);
    }

    #[test]
    fn reject_unknown_csv() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("data.csv");
        std::fs::write(&path, "col1,col2,col3\n1,2,3\n").expect("write temp file");
        let err = super::detect_weather_format(&path).expect_err("should reject non-PSM3 CSV");
        assert!(
            err.to_string().contains("PSM3"),
            "error should mention PSM3: {err}"
        );
    }

    #[test]
    fn reject_unknown_extension() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("data.json");
        std::fs::write(&path, "{}").expect("write temp file");
        let err = super::detect_weather_format(&path).expect_err("should reject .json");
        assert!(
            err.to_string().contains("supported formats"),
            "error should list supported formats: {err}"
        );
    }

    /// The sky temperature is recomputed from each row's interpolated
    /// inputs, never interpolated itself: T_sky is a non-linear function
    /// of its inputs, so direct interpolation violates the chain rule
    /// (E+ WeatherManager.cc:3106-3113).
    #[test]
    fn sky_temp_recomputed_from_interpolated_inputs() {
        use crate::epw::{SkyTempModel, compute_sky_temp_c};

        let mut series = hourly_series(&[0.0; 24]);
        series.horizontal_infrared_w_m2 = (0..24).map(|h| 200.0 + f64::from(h) * 5.0).collect();
        series.dry_bulb_c = (0..24).map(|h| 10.0 + f64::from(h)).collect();
        series.dew_point_c = (0..24).map(|h| 5.0 + f64::from(h) * 0.2).collect();
        series.opaque_sky_cover = vec![4.0; 24];
        series.rel_humidity_pct = vec![50.0; 24];

        let resampled = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        assert_eq!(resampled.len(), 96);

        for i in 0..resampled.len() {
            let expected = compute_sky_temp_c(
                resampled.horizontal_infrared_w_m2[i],
                resampled.dry_bulb_c[i],
                resampled.dew_point_c[i],
                resampled.rel_humidity_pct[i],
                resampled.opaque_sky_cover[i],
                SkyTempModel::default(),
            );
            assert_eq!(
                resampled.sky_temp_c[i], expected,
                "row {i}: recomputed sky_temp_c must equal compute_sky_temp_c \
                 from interpolated inputs"
            );
        }
    }

    /// The real ResStock AMY CSV fixture's path.
    fn resstock_fixture_path() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv")
    }

    /// Parse the real ResStock AMY CSV fixture as the production zero-location
    /// path does, giving an hourly series with an estimated opaque sky cover.
    fn resstock_fixture_series() -> WeatherTimeSeries {
        crate::resstock_csv::parse_resstock_csv(resstock_fixture_path(), 0.0, 0.0, 0.0, 0.0)
            .expect("the ResStock fixture parses")
    }

    /// The standalone generic parser still warns when it must use placeholder
    /// location metadata; only the routine site-resolved input path is quiet.
    #[test]
    fn standalone_resstock_parse_warns_about_placeholder_location() {
        let warnings = crate::hpxml::test_support::captured_warnings(|| {
            super::parse_weather(resstock_fixture_path()).expect("the ResStock fixture parses");
        });
        assert!(
            warnings.contains("ResStock CSV parsed with default sea-level elevation")
                && warnings.contains("use parse_weather_with_location"),
            "the standalone parser explains its placeholder location at warn: {warnings}"
        );
    }

    /// A ResStock CSV parsed through the site-aware entry point carries the
    /// single-source ISA pressure at the requested elevation in every row and
    /// is tagged `ElevationDerived`, so a site-resolved consumer knows the
    /// column is a placeholder it may supersede.
    #[test]
    fn resstock_parse_with_location_fills_elevation_pressure() {
        let elevation_m = 1609.344;
        let series = super::parse_weather_with_location(
            resstock_fixture_path(),
            elevation_m,
            39.7,
            -105.0,
            -7.0,
        )
        .expect("the ResStock fixture parses with a site location");
        assert_eq!(series.meta.elevation_m, elevation_m);
        assert_eq!(
            series.meta.pressure_source,
            PressureSource::ElevationDerived
        );
        let expected = hares_physics::air_properties::standard_pressure_kpa(elevation_m);
        assert!(
            series.pressure_kpa.iter().all(|&p| p == expected),
            "every row carries standard_pressure_kpa({elevation_m})"
        );
    }

    /// Headerless ResStock weather consumes the caller's coordinates during
    /// site resolution, so both location-parser boundaries reject values that
    /// cannot describe a physical site instead of admitting them to solar
    /// geometry. The override entry point applies the same rule to every
    /// format because it replaces the file's coordinates.
    #[test]
    fn location_parsers_reject_invalid_coordinates() {
        for (latitude, longitude, field) in [
            (f64::NAN, -105.0, "latitude"),
            (f64::INFINITY, -105.0, "latitude"),
            (-90.1, -105.0, "latitude"),
            (90.1, -105.0, "latitude"),
            (39.7, f64::NAN, "longitude"),
            (39.7, f64::NEG_INFINITY, "longitude"),
            (39.7, -180.1, "longitude"),
            (39.7, 180.1, "longitude"),
        ] {
            let direct = super::parse_weather_with_location(
                resstock_fixture_path(),
                1609.344,
                latitude,
                longitude,
                -7.0,
            );
            let overridden = super::parse_weather_override_location(
                resstock_fixture_path(),
                latitude,
                longitude,
                1609.344,
                -7.0,
            );
            for result in [direct, overridden] {
                let err = match result {
                    Ok(_) => panic!("an invalid coordinate must fail the parse"),
                    Err(err) => err,
                };
                assert!(
                    matches!(err, WeatherError::Validation(_)),
                    "expected a validation error, got {err:?}"
                );
                assert!(
                    err.to_string().contains(field),
                    "the error names {field}: {err}"
                );
            }
        }
    }

    /// Same-step, interpolated, and downsampled grids all preserve either
    /// pressure provenance, so no resample branch loses the producer's tag.
    #[test]
    fn resample_preserves_pressure_source() {
        let assert_preserved = |series: &WeatherTimeSeries, expected: PressureSource| {
            for target_step_secs in [3600, 900, 7200] {
                let out = series
                    .resample(
                        target_step_secs,
                        FirstHour::default(),
                        start_midnight(1),
                        WeatherYear::Typical,
                    )
                    .expect("resampling succeeds at every supported layout");
                assert_eq!(
                    out.meta.pressure_source, expected,
                    "target step {target_step_secs}"
                );
            }
        };

        let elevation_derived = super::parse_weather_with_location(
            resstock_fixture_path(),
            1609.344,
            39.7,
            -105.0,
            -7.0,
        )
        .expect("the ResStock fixture parses with a site location");
        assert_preserved(&elevation_derived, PressureSource::ElevationDerived);
        assert_preserved(&hourly_series(&[0.0; 24]), PressureSource::Explicit);
    }

    /// Overriding a ResStock series' location refills the elevation-derived
    /// pressure column at the new elevation.
    #[test]
    fn parse_weather_override_location_refills_elevation_derived_pressure() {
        let elevation_m = 1609.344;
        let series = super::parse_weather_override_location(
            resstock_fixture_path(),
            39.7,
            -105.0,
            elevation_m,
            -7.0,
        )
        .expect("the ResStock fixture parses with an overridden location");
        assert_eq!(series.meta.elevation_m, elevation_m);
        assert_eq!(
            series.meta.pressure_source,
            PressureSource::ElevationDerived
        );
        let expected = hares_physics::air_properties::standard_pressure_kpa(elevation_m);
        assert!(
            series.pressure_kpa.iter().all(|&p| p == expected),
            "every row carries standard_pressure_kpa({elevation_m})"
        );
    }

    /// The location override rejects a non-finite or out-of-range elevation
    /// fail-closed, before the file is parsed.
    #[test]
    fn parse_weather_override_location_rejects_invalid_elevation() {
        for elevation_m in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -500.1, 9000.1] {
            let err = super::parse_weather_override_location(
                resstock_fixture_path(),
                39.7,
                -105.0,
                elevation_m,
                -7.0,
            )
            .expect_err("an out-of-range elevation is an error");
            assert!(
                matches!(err, WeatherError::Validation(_)),
                "expected a validation error, got {err:?}"
            );
            assert!(
                err.to_string().contains("elevation_m"),
                "the error names the field: {err}"
            );
        }
    }

    /// Both physical elevation boundaries remain valid override inputs and
    /// refill an elevation-derived series at the requested boundary.
    #[test]
    fn parse_weather_override_location_accepts_elevation_boundaries() {
        for elevation_m in [-500.0, -86.0, 9000.0] {
            let series = super::parse_weather_override_location(
                resstock_fixture_path(),
                39.7,
                -105.0,
                elevation_m,
                -7.0,
            )
            .expect("a boundary elevation is inside the physical range");
            let expected = hares_physics::air_properties::standard_pressure_kpa(elevation_m);
            assert_eq!(series.meta.elevation_m, elevation_m);
            assert!(
                series.pressure_kpa.iter().all(|&p| p == expected),
                "every row carries standard_pressure_kpa({elevation_m})"
            );
        }
    }

    /// TMY3 and PSM3 pressure columns are measured, so their series are
    /// `Explicit` and a location override leaves the pressure vector bitwise
    /// untouched (only an elevation-derived series is refilled).
    #[test]
    fn parse_weather_override_location_leaves_explicit_pressure_untouched() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for relative in [
            "data/examples/703165TY.csv",
            "tests/fixtures/weather/psm3_15min_2019.csv",
        ] {
            let path = root.join(relative);
            let direct = super::parse_weather(&path)
                .unwrap_or_else(|err| panic!("{relative} must parse: {err}"));
            assert_eq!(direct.meta.pressure_source, PressureSource::Explicit);
            let overridden =
                super::parse_weather_override_location(&path, 33.45, -112.07, 331.0, -7.0)
                    .unwrap_or_else(|err| panic!("{relative} must parse with an override: {err}"));
            assert_eq!(
                overridden.pressure_kpa, direct.pressure_kpa,
                "{relative}: an explicit pressure column is never refilled"
            );
        }
    }

    /// A ResStock-parsed series carries its estimated opaque sky cover into
    /// upsampling: the cover interpolates, the source range survives, and the
    /// sky temperature is recomputed from the interpolated inputs.
    #[test]
    fn resstock_cover_propagates_through_upsampling() {
        use crate::epw::{SkyTempModel, compute_sky_temp_c};

        let source = resstock_fixture_series();
        assert!(
            source.opaque_sky_cover.iter().any(|&value| value > 0.0),
            "the fixture carries an estimated cover"
        );
        let out = source
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("upsampling a ResStock series succeeds");
        assert_eq!(out.len(), source.len() * 4);

        // The last step of each hour reads its record's cover exactly, so the
        // source range survives the interpolation.
        let range = |values: &[f64]| {
            values
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
                    (lo.min(v), hi.max(v))
                })
        };
        assert_eq!(
            range(&out.opaque_sky_cover),
            range(&source.opaque_sky_cover),
            "the last step of each hour reads its record's cover"
        );

        // Within an hour whose cover differs from the previous hour, each
        // step carries the published linear weight rather than a held value.
        let hour = (1..source.len())
            .find(|&k| source.opaque_sky_cover[k] != source.opaque_sky_cover[k - 1])
            .expect("the fixture has adjacent hours with different cover");
        let previous = source.opaque_sky_cover[hour - 1];
        let current = source.opaque_sky_cover[hour];
        for ts in 1..=4 {
            let weight = ts as f64 / 4.0;
            let expected = previous * (1.0 - weight) + current * weight;
            assert_eq!(
                out.opaque_sky_cover[hour * 4 + ts - 1],
                expected,
                "hour {hour}, step {ts}: cover interpolates between hourly records"
            );
        }

        for i in 0..out.len() {
            let expected = compute_sky_temp_c(
                out.horizontal_infrared_w_m2[i],
                out.dry_bulb_c[i],
                out.dew_point_c[i],
                out.rel_humidity_pct[i],
                out.opaque_sky_cover[i],
                SkyTempModel::default(),
            );
            assert_eq!(out.sky_temp_c[i], expected, "row {i}: sky temp recomputed");
        }
    }

    /// Downsampling a ResStock-parsed series means the cover over each step and
    /// recomputes the sky temperature from the mean inputs.
    #[test]
    fn resstock_cover_propagates_through_downsampling() {
        use crate::epw::{SkyTempModel, compute_sky_temp_c};

        let source = resstock_fixture_series();
        let out = source
            .resample(
                7200,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("downsampling a ResStock series succeeds");
        assert_eq!(out.len(), source.len() / 2);

        for k in 0..out.len() {
            let expected =
                (source.opaque_sky_cover[2 * k] + source.opaque_sky_cover[2 * k + 1]) / 2.0;
            assert_eq!(
                out.opaque_sky_cover[k], expected,
                "row {k}: the two-hour step means the cover"
            );
            let sky = compute_sky_temp_c(
                out.horizontal_infrared_w_m2[k],
                out.dry_bulb_c[k],
                out.dew_point_c[k],
                out.rel_humidity_pct[k],
                out.opaque_sky_cover[k],
                SkyTempModel::default(),
            );
            assert_eq!(out.sky_temp_c[k], sky, "row {k}: sky temp recomputed");
        }
    }

    /// The first hour of the run interpolates from hour 24 of the run's
    /// first day, by default: at 900 s the four steps of hour 1 read
    /// `h24 * 0.75 + h1 * 0.25` and so on, never a record from before the
    /// run's first day.
    #[test]
    fn first_hour_uses_hour24_of_the_first_day_by_default() {
        let mut series = hourly_series(&[0.0; 24]);
        series.dry_bulb_c[0] = 4.0;
        series.dry_bulb_c[23] = 40.0;
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let n = 4.0_f64;
        for ts in 1..=4_usize {
            let w = (ts as f64 / n).min(1.0);
            let expected = 40.0 * (1.0 - w) + 4.0 * w;
            assert_eq!(
                out.dry_bulb_c[ts - 1],
                expected,
                "the run's first hour's step {ts} interpolates from the first day's hour 24"
            );
        }
    }

    /// With `Hour1` selected, the first hour's previous-hour record is the
    /// hour-1 record itself: the first hour's steps read the hour-1
    /// record's value throughout.
    #[test]
    fn first_hour_uses_hour1_when_selected() {
        let mut series = hourly_series(&[0.0; 24]);
        series.dry_bulb_c[0] = 4.0;
        series.dry_bulb_c[23] = 40.0;
        let out = series
            .resample(
                900,
                FirstHour::Hour1,
                start_midnight(1),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        for ts in 1..=4_usize {
            assert_eq!(
                out.dry_bulb_c[ts - 1],
                4.0,
                "the run's first hour's step {ts} reads the hour-1 record"
            );
        }
        // The second hour interpolates from hour 1 normally.
        assert_eq!(out.dry_bulb_c[4], 4.0 * 0.75 + 0.0 * 0.25);
    }

    /// A run whose first day is not the file's first day applies the
    /// first-hour rule to the run's own first day.
    #[test]
    fn first_hour_rule_uses_the_runs_first_day() {
        let mut day1 = vec![0.0; 24];
        let mut day2 = vec![0.0; 24];
        day1[23] = 111.0;
        day2[0] = 4.0;
        day2[23] = 222.0;
        let series = two_day_series(&day1, &day2);
        let out = series
            .resample(
                900,
                FirstHour::default(),
                start_midnight(2),
                WeatherYear::Typical,
            )
            .expect("resample should succeed");
        let n = 4.0_f64;
        for ts in 1..=4_usize {
            let w = (ts as f64 / n).min(1.0);
            let expected = 222.0 * (1.0 - w) + 4.0 * w;
            assert_eq!(
                out.dry_bulb_c[24 * 4 + ts - 1],
                expected,
                "the run's first hour (day 2's hour 1) interpolates from day 2's hour 24"
            );
        }
    }

    /// Every weather field has one declared method, and the match reads
    /// the field table: linear last-hour for the point fields, the circle
    /// for the wind direction, the divided depth for precipitation, the
    /// hour's record for ground temperature and albedo, the recomputation
    /// for the sky temperature.
    #[test]
    fn every_weather_field_has_one_declared_method() {
        use super::{InterpMethod, field_method};
        let expected: &[(WeatherField, InterpMethod)] = &[
            (WeatherField::DryBulbC, InterpMethod::LastHour),
            (WeatherField::DewPointC, InterpMethod::LastHour),
            (WeatherField::RelHumidityPct, InterpMethod::LastHour),
            (WeatherField::PressureKpa, InterpMethod::LastHour),
            (WeatherField::WindSpeedMS, InterpMethod::LastHour),
            (WeatherField::OpaqueSkyCover, InterpMethod::LastHour),
            (WeatherField::HorizontalInfrared, InterpMethod::LastHour),
            (WeatherField::WindDirDeg, InterpMethod::LastHourCircular),
            (WeatherField::LiquidPrecipM, InterpMethod::LastHourDivided),
            (WeatherField::GhiWM2, InterpMethod::SolarMidpoint),
            (WeatherField::DniWM2, InterpMethod::SolarMidpoint),
            (WeatherField::DhiWM2, InterpMethod::SolarMidpoint),
            (WeatherField::SkyTempC, InterpMethod::Recompute),
            (WeatherField::GroundTempC, InterpMethod::HourHold),
            (WeatherField::SurfaceAlbedo, InterpMethod::HourHold),
        ];
        for (field, method) in expected {
            assert_eq!(&field_method(*field), method, "{field:?}");
        }
    }

    /// The circular interpolation's shortest arc: 350 to 10 degrees
    /// crosses 0, and an endpoint outside [0, 360) holds the previous
    /// hour's value.
    #[test]
    fn circular_interp_shortest_arc_and_sentinels() {
        use super::circular_interp;
        assert_eq!(circular_interp(350.0, 10.0, 0.5), 0.0);
        assert_eq!(circular_interp(350.0, 10.0, 1.0), 10.0);
        assert_eq!(circular_interp(10.0, 350.0, 0.5), 0.0);
        assert_eq!(circular_interp(180.0, 190.0, 0.5), 185.0);
        // A sentinel endpoint holds the previous hour's value.
        assert_eq!(circular_interp(180.0, f64::NAN, 0.5), 180.0);
        assert_eq!(circular_interp(180.0, -9999.0, 0.5), 180.0);
        assert_eq!(circular_interp(180.0, 360.0, 0.5), 180.0);
    }

    /// A stamped hourly series: `count` records whose stamps run from
    /// the stated first stamp (year, month, day, hour 1) forward one
    /// hour per record, under the stated record label.
    fn stamped_series(
        year: i32,
        month: u32,
        day: u32,
        count: usize,
        label: RecordLabel,
    ) -> WeatherTimeSeries {
        use super::RecordStamp;
        use chrono::Datelike;
        use chrono::Timelike;

        let start = NaiveDate::from_ymd_opt(year, month, day)
            .expect("a valid start date")
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let stamps = (0..count)
            .map(|k| {
                let t = start + chrono::Duration::hours(k as i64 + 1);
                RecordStamp {
                    year: t.year(),
                    month: t.month() as u8,
                    day: t.day() as u8,
                    hour: t.hour() as u8,
                    minute: 0,
                }
            })
            .collect();
        let mut series = hourly_series(&[0.0; 24]);
        series.stamps = stamps;
        series.meta.record_label = label;
        // Pad every column from the helper's one day to the record count
        // so the series is self-consistent.
        for column in [
            &mut series.dry_bulb_c,
            &mut series.dew_point_c,
            &mut series.rel_humidity_pct,
            &mut series.pressure_kpa,
            &mut series.ghi_w_m2,
            &mut series.dni_w_m2,
            &mut series.dhi_w_m2,
            &mut series.wind_speed_m_s,
            &mut series.wind_dir_deg,
            &mut series.opaque_sky_cover,
            &mut series.horizontal_infrared_w_m2,
            &mut series.sky_temp_c,
            &mut series.ground_temp_c,
            &mut series.liquid_precip_m,
        ] {
            column.extend(core::iter::repeat_n(0.0, count.saturating_sub(24)));
        }
        series
    }

    /// The file's own year of the B-9 evidence file's shape: an
    /// `IntervalEnd` AMY 2018 file stamped 2018-01-01 01:00 to
    /// 2019-01-01 00:00 covers the hours of 2018, not the year of its
    /// last stamp.
    #[test]
    fn file_year_of_an_interval_end_amy_file_is_the_year_its_hours_cover() {
        use chrono::Datelike;

        let series = stamped_series(2018, 1, 1, 8760, RecordLabel::IntervalEnd);
        let first = series.stamps.first().expect("stamps").date();
        let last = series.stamps.last().expect("stamps").date();
        assert_eq!((first.year(), first.month(), first.day()), (2018, 1, 1));
        assert_eq!(
            (last.year(), last.month(), last.day()),
            (2019, 1, 1),
            "the last stamp is the next Jan 1 midnight, the hour-ending convention"
        );
        assert_eq!(
            series.file_year(),
            Some(2018),
            "the covered hours are the hours of 2018, not the last stamp's year"
        );
    }

    /// An `IntervalStart` file's covered interval ends one interval after
    /// its last stamp: a 2019 file stamped Jan 1 00:00 to Dec 31 23:00
    /// covers the hours of 2019.
    #[test]
    fn file_year_of_an_interval_start_file_is_the_year_its_hours_cover() {
        let series = stamped_series(2019, 1, 1, 8760, RecordLabel::IntervalStart);
        assert_eq!(series.file_year(), Some(2019));
    }

    /// A series with no dated stamps (built in code) carries no file
    /// year.
    #[test]
    fn file_year_of_a_series_without_stamps_is_none() {
        let series = hourly_series(&[0.0; 24]);
        assert_eq!(series.file_year(), None);
    }

    fn set_series_len(series: &mut WeatherTimeSeries, len: usize) {
        for column in [
            &mut series.dry_bulb_c,
            &mut series.dew_point_c,
            &mut series.rel_humidity_pct,
            &mut series.pressure_kpa,
            &mut series.ghi_w_m2,
            &mut series.dni_w_m2,
            &mut series.dhi_w_m2,
            &mut series.wind_speed_m_s,
            &mut series.wind_dir_deg,
            &mut series.opaque_sky_cover,
            &mut series.horizontal_infrared_w_m2,
            &mut series.sky_temp_c,
            &mut series.ground_temp_c,
            &mut series.liquid_precip_m,
        ] {
            column.resize(len, 0.0);
        }
        if let Some(albedo) = series.surface_albedo.as_mut() {
            albedo.resize(len, 0.0);
        }
    }

    fn unstamped_full_year(
        step_secs: u32,
        is_leap: bool,
        value: impl Fn(usize) -> f64,
    ) -> WeatherTimeSeries {
        use crate::epw::monthly_day_counts;
        let day_counts = monthly_day_counts(is_leap);
        let records_per_hour = (3600 / step_secs) as usize;
        let mut series = hourly_series(&[0.0; 24]);
        series.meta.source_step_secs = step_secs;
        series.stamps.clear();
        let mut dry_bulb = Vec::new();
        for (month, &days) in day_counts.iter().enumerate() {
            let records = days * 24 * records_per_hour;
            dry_bulb.extend(std::iter::repeat_n(value(month), records));
        }
        let len = dry_bulb.len();
        set_series_len(&mut series, len);
        series.dry_bulb_c = dry_bulb;
        series
    }

    fn stamped_full_year(
        year: i32,
        is_leap: bool,
        label: RecordLabel,
        step_secs: u32,
        value: impl Fn(usize) -> f64,
    ) -> WeatherTimeSeries {
        use crate::epw::monthly_day_counts;
        use chrono::{Datelike, Timelike};
        let days: usize = monthly_day_counts(is_leap).iter().sum();
        let interval = chrono::Duration::seconds(i64::from(step_secs));
        let records_per_day = (86_400 / i64::from(step_secs)) as usize;
        let n = days * records_per_day;
        let start = NaiveDate::from_ymd_opt(year, 1, 1)
            .expect("valid year start")
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let mut stamps = Vec::with_capacity(n);
        let mut dry_bulb = Vec::with_capacity(n);
        for i in 0..n {
            let covered_start = start + interval * (i as i32);
            let stamp = match label {
                RecordLabel::IntervalEnd => covered_start + interval,
                RecordLabel::IntervalStart => covered_start,
            };
            stamps.push(super::RecordStamp {
                year: stamp.year(),
                month: stamp.month() as u8,
                day: stamp.day() as u8,
                hour: stamp.hour() as u8,
                minute: stamp.minute() as u8,
            });
            dry_bulb.push(value(covered_start.month0() as usize));
        }
        let mut series = hourly_series(&[0.0; 24]);
        series.meta.source_step_secs = step_secs;
        series.meta.record_label = label;
        series.meta.stamp_convention = StampConvention::Standard;
        set_series_len(&mut series, n);
        series.stamps = stamps;
        series.dry_bulb_c = dry_bulb;
        series
    }

    fn assert_monthly(series: &WeatherTimeSeries, expected: impl Fn(usize) -> f64) {
        let got = series
            .monthly_avg_dry_bulb_c()
            .expect("all twelve months are populated");
        for (month, value) in got.iter().enumerate() {
            let want = expected(month);
            assert!(
                (value - want).abs() <= 1e-12,
                "month {month}: expected {want}, got {value}"
            );
        }
    }

    #[test]
    fn monthly_average_dry_bulb_unstamped_native_steps_cover_standard_and_leap_years() {
        let standard = unstamped_full_year(3600, false, |m| 10.0 + m as f64);
        assert_monthly(&standard, |m| 10.0 + m as f64);

        let leap = unstamped_full_year(3600, true, |m| 10.0 + m as f64);
        assert_monthly(&leap, |m| 10.0 + m as f64);

        let sub_hourly = unstamped_full_year(900, false, |m| 20.0 + m as f64);
        assert_monthly(&sub_hourly, |m| 20.0 + m as f64);
    }

    #[test]
    fn monthly_average_dry_bulb_stamped_series_reads_the_covered_interval_month() {
        let interval_end = stamped_full_year(2020, true, RecordLabel::IntervalEnd, 3600, |m| {
            10.0 + m as f64
        });
        assert_monthly(&interval_end, |m| 10.0 + m as f64);

        let interval_start = stamped_full_year(2019, false, RecordLabel::IntervalStart, 900, |m| {
            20.0 + m as f64
        });
        assert_monthly(&interval_start, |m| 20.0 + m as f64);

        let sub_hourly_end = stamped_full_year(2004, true, RecordLabel::IntervalEnd, 1800, |m| {
            30.0 + m as f64
        });
        assert_monthly(&sub_hourly_end, |m| 30.0 + m as f64);
    }

    #[test]
    fn monthly_average_dry_bulb_incomplete_or_non_native_series_is_none() {
        let mut partial = stamped_full_year(2019, false, RecordLabel::IntervalEnd, 3600, |_| 10.0);
        set_series_len(&mut partial, 4000);
        partial.stamps.truncate(4000);
        assert!(partial.monthly_avg_dry_bulb_c().is_none());

        let mut short_unstamped = unstamped_full_year(3600, false, |_| 10.0);
        set_series_len(&mut short_unstamped, 4000);
        assert!(short_unstamped.monthly_avg_dry_bulb_c().is_none());

        let mut mismatched =
            stamped_full_year(2019, false, RecordLabel::IntervalEnd, 3600, |_| 10.0);
        mismatched.dry_bulb_c.pop();
        assert!(mismatched.monthly_avg_dry_bulb_c().is_none());

        let mut non_native = unstamped_full_year(3600, false, |_| 10.0);
        non_native.meta.source_step_secs = 7200;
        assert!(non_native.monthly_avg_dry_bulb_c().is_none());

        let empty = WeatherTimeSeries {
            dry_bulb_c: Vec::new(),
            ..hourly_series(&[0.0; 24])
        };
        assert!(empty.monthly_avg_dry_bulb_c().is_none());
    }

    #[test]
    fn monthly_average_dry_bulb_rejects_a_truncated_final_month() {
        let mut partial = stamped_full_year(2019, false, RecordLabel::IntervalEnd, 3600, |m| {
            10.0 + m as f64
        });
        // January through November plus one December record still populate
        // every month, but do not provide a full-year December average.
        let keep = 334 * 24 + 1;
        set_series_len(&mut partial, keep);
        partial.stamps.truncate(keep);
        assert!(partial.monthly_avg_dry_bulb_c().is_none());
    }

    #[test]
    fn monthly_average_dry_bulb_reads_epw_minute_sixty_as_the_hour_end() {
        use chrono::Datelike;

        let mut epw = stamped_full_year(2020, true, RecordLabel::IntervalEnd, 3600, |m| {
            10.0 + m as f64
        });
        for stamp in &mut epw.stamps {
            if stamp.hour == 0 {
                let previous = stamp.date().pred_opt().expect("a preceding day");
                stamp.year = previous.year();
                stamp.month = previous.month() as u8;
                stamp.day = previous.day() as u8;
                stamp.hour = 24;
            }
            stamp.minute = 60;
        }
        assert_monthly(&epw, |m| 10.0 + m as f64);
    }

    #[test]
    fn monthly_average_dry_bulb_reads_epw_subhourly_closing_minutes() {
        use chrono::{Datelike, Timelike};

        let mut epw = stamped_full_year(2020, true, RecordLabel::IntervalEnd, 900, |m| {
            10.0 + m as f64
        });
        epw.meta.stamp_convention = StampConvention::EpwClosingMinute;
        for stamp in &mut epw.stamps {
            let end = stamp.stamp_datetime().expect("a valid synthetic stamp");
            let covered_start = end - chrono::Duration::seconds(900);
            stamp.year = covered_start.year();
            stamp.month = covered_start.month() as u8;
            stamp.day = covered_start.day() as u8;
            stamp.hour = covered_start.hour() as u8 + 1;
            stamp.minute = if end.minute() == 0 {
                60
            } else {
                end.minute() as u8
            };
        }
        let first_stamp = NaiveDate::from_ymd_opt(2020, 1, 1)
            .expect("valid date")
            .and_hms_opt(0, 15, 0)
            .expect("valid time");
        assert_eq!(epw.record_stamp_datetime(&epw.stamps[0]), Some(first_stamp));
        assert_eq!(epw.find_stamp(first_stamp), Some(0));
        assert_eq!(epw.file_year(), Some(2020));
        assert_monthly(&epw, |m| 10.0 + m as f64);
    }

    #[test]
    fn ceiling_fan_months_use_the_strict_63f_threshold() {
        use hares_physics::units::temperature_f_to_c;
        let at_63 = temperature_f_to_c(63.0);
        let mut monthly = [15.0; 12];
        monthly[0] = at_63;
        monthly[1] = at_63 - 1e-6;
        monthly[2] = at_63 + 1e-6;
        monthly[3] = 40.0;
        monthly[4] = -10.0;
        let mask = ceiling_fan_months_from_monthly_dry_bulb(&monthly);
        assert_eq!(
            mask,
            [0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
    }

    /// A synthetic multi-day hourly series with nonlinear, varied channels
    /// (including precip, a wind-direction wrap, solar energy and optional
    /// per-row albedo) for the lazy-vs-eager differential checks.
    fn differential_hourly_series(days: usize, albedo: bool) -> WeatherTimeSeries {
        let rows = days * 24;
        let mut series = WeatherTimeSeries {
            meta: meta(),
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: vec![0.0; rows],
            dew_point_c: vec![0.0; rows],
            rel_humidity_pct: vec![0.0; rows],
            pressure_kpa: vec![0.0; rows],
            ghi_w_m2: vec![0.0; rows],
            dni_w_m2: vec![0.0; rows],
            dhi_w_m2: vec![0.0; rows],
            wind_speed_m_s: vec![0.0; rows],
            wind_dir_deg: vec![0.0; rows],
            opaque_sky_cover: vec![0.0; rows],
            horizontal_infrared_w_m2: vec![0.0; rows],
            sky_temp_c: vec![0.0; rows],
            ground_temp_c: vec![0.0; rows],
            liquid_precip_m: vec![0.0; rows],
            surface_albedo: None,
        };
        series.dry_bulb_c = (0..rows)
            .map(|i| 5.0 + 12.5 * libm::sin(i as f64 * 0.37) + (i % 7) as f64 * 0.125)
            .collect();
        series.dew_point_c = (0..rows)
            .map(|i| -3.0 + 6.0 * libm::cos(i as f64 * 0.21) + (i % 5) as f64 * 0.0625)
            .collect();
        series.rel_humidity_pct = (0..rows)
            .map(|i| 35.0 + 40.0 * libm::sin(i as f64 * 0.11).abs())
            .collect();
        series.pressure_kpa = (0..rows).map(|i| 98.0 + (i % 13) as f64 * 0.25).collect();
        series.ghi_w_m2 = (0..rows)
            .map(|i| (i % 24) as f64 * 37.5 + (i % 5) as f64)
            .collect();
        series.dni_w_m2 = (0..rows)
            .map(|i| (i % 24) as f64 * 29.25 + (i % 3) as f64 * 1.5)
            .collect();
        series.dhi_w_m2 = (0..rows).map(|i| (i % 24) as f64 * 8.125 + 0.25).collect();
        series.wind_speed_m_s = (0..rows).map(|i| 0.5 + (i % 11) as f64 * 0.375).collect();
        series.wind_dir_deg = (0..rows)
            .map(|i| {
                if i % 9 == 0 {
                    359.5
                } else {
                    (i % 17) as f64 * 21.25
                }
            })
            .collect();
        series.opaque_sky_cover = (0..rows).map(|i| (i % 10) as f64 * 0.7).collect();
        series.horizontal_infrared_w_m2 =
            (0..rows).map(|i| 220.0 + (i % 19) as f64 * 2.5).collect();
        series.ground_temp_c = (0..rows).map(|i| 8.0 + (i % 31) as f64 * 0.0625).collect();
        series.liquid_precip_m = (0..rows)
            .map(|i| if i % 23 == 0 { 0.011 } else { 0.0 })
            .collect();
        series.surface_albedo = albedo.then(|| {
            (0..rows)
                .map(|i| 0.12 + (i % 7) as f64 * 0.01)
                .collect::<Vec<_>>()
        });
        series
    }

    #[test]
    fn lazy_hourly_blocks_match_eager_resample_bitwise() {
        use super::{
            FirstHour, ResampledWeather, WeatherField, WeatherYear, mains_climate_from_dry_bulb,
        };
        let source = Arc::new(differential_hourly_series(2, true));
        let fields = [
            WeatherField::DryBulbC,
            WeatherField::DewPointC,
            WeatherField::RelHumidityPct,
            WeatherField::PressureKpa,
            WeatherField::GhiWM2,
            WeatherField::DniWM2,
            WeatherField::DhiWM2,
            WeatherField::WindSpeedMS,
            WeatherField::WindDirDeg,
            WeatherField::OpaqueSkyCover,
            WeatherField::HorizontalInfrared,
            WeatherField::SkyTempC,
            WeatherField::GroundTempC,
            WeatherField::LiquidPrecipM,
            WeatherField::SurfaceAlbedo,
        ];
        for first_hour in [FirstHour::Hour24, FirstHour::Hour1] {
            for step_secs in [900u32, 300, 60, 1] {
                let start = NaiveDate::from_ymd_opt(2024, 2, 28)
                    .expect("date")
                    .and_hms_opt(0, 30, 0)
                    .expect("time");
                let eager = source
                    .resample(step_secs, first_hour, start, WeatherYear::Typical)
                    .expect("the eager resample succeeds");
                let grid = ResampledWeather::resample(
                    Arc::clone(&source),
                    step_secs,
                    first_hour,
                    start,
                    WeatherYear::Typical,
                )
                .expect("the lazy grid resolves");
                assert!(grid.is_hourly_blocks(), "sub-hour grids stay lazy");
                assert_eq!(grid.len(), eager.len());
                for row in 0..eager.len() {
                    let row_value = grid.row_at(row);
                    for field in fields {
                        let value = row_value.get(field);
                        let expected = eager.get(field, row);
                        assert_eq!(
                            value.to_bits(),
                            expected.to_bits(),
                            "first_hour {first_hour:?}, step {step_secs}, row {row}, field {field:?}: row_at diverges"
                        );
                        let read = grid.get(field, row);
                        assert_eq!(
                            read.to_bits(),
                            expected.to_bits(),
                            "first_hour {first_hour:?}, step {step_secs}, row {row}, field {field:?}: get diverges"
                        );
                    }
                }
                let (avg, range) = grid.mains_climate();
                let (expected_avg, expected_range) =
                    mains_climate_from_dry_bulb(eager.len(), step_secs, |index| {
                        eager.dry_bulb_c[index]
                    });
                assert_eq!(avg.to_bits(), expected_avg.to_bits());
                assert_eq!(range.to_bits(), expected_range.to_bits());
                let materialized = grid.materialize().expect("the small grid materializes");
                assert_eq!(
                    materialized.dry_bulb_c, eager.dry_bulb_c,
                    "the materialized lazy grid equals the eager resample"
                );
                assert_eq!(materialized.sky_temp_c, eager.sky_temp_c);
            }
        }
    }

    /// The per-evaluator last-block memo returns every row bitwise equal to
    /// the stateless read, including across forward, backward, and
    /// out-of-order block transitions.
    #[test]
    fn cached_row_read_matches_uncached_across_block_transitions() {
        use super::{FirstHour, ResampledWeather, WeatherBlockCache, WeatherField, WeatherYear};
        let source = Arc::new(differential_hourly_series(2, true));
        let start = NaiveDate::from_ymd_opt(2024, 1, 1)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("time");
        let grid = ResampledWeather::resample(
            Arc::clone(&source),
            60,
            FirstHour::Hour24,
            start,
            WeatherYear::Typical,
        )
        .expect("the lazy grid resolves");
        assert!(grid.is_hourly_blocks(), "a 60 s grid stays lazy");
        let fields = [
            WeatherField::DryBulbC,
            WeatherField::DewPointC,
            WeatherField::RelHumidityPct,
            WeatherField::PressureKpa,
            WeatherField::GhiWM2,
            WeatherField::DniWM2,
            WeatherField::DhiWM2,
            WeatherField::WindSpeedMS,
            WeatherField::WindDirDeg,
            WeatherField::OpaqueSkyCover,
            WeatherField::HorizontalInfrared,
            WeatherField::SkyTempC,
            WeatherField::GroundTempC,
            WeatherField::LiquidPrecipM,
            WeatherField::SurfaceAlbedo,
        ];
        let mut cache = WeatherBlockCache::default();
        for row in [0, 1, 899, 900, 901, 1799, 1800, 5, 2700, grid.len() - 1] {
            let cached = grid.row_at_cached(row, &mut cache);
            let uncached = grid.row_at(row);
            for field in fields {
                assert_eq!(
                    cached.get(field).to_bits(),
                    uncached.get(field).to_bits(),
                    "row {row} field {field:?}: cached read diverges"
                );
            }
        }
    }

    /// A memo is safe to reuse across grids: equal block indices on different
    /// weather sources must not return the previously read grid's rows.
    #[test]
    fn block_memo_does_not_reuse_rows_across_weather_grids() {
        use super::{FirstHour, ResampledWeather, WeatherBlockCache, WeatherYear};
        let start = NaiveDate::from_ymd_opt(2024, 1, 1)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("time");
        let first = ResampledWeather::resample(
            Arc::new(differential_hourly_series(2, true)),
            60,
            FirstHour::Hour24,
            start,
            WeatherYear::Typical,
        )
        .expect("the first lazy grid resolves");
        let mut second_source = differential_hourly_series(2, true);
        second_source.dry_bulb_c.fill(42.0);
        let second = ResampledWeather::resample(
            Arc::new(second_source),
            60,
            FirstHour::Hour24,
            start,
            WeatherYear::Typical,
        )
        .expect("the second lazy grid resolves");
        let mut cache = WeatherBlockCache::default();

        let _ = first.row_at_cached(0, &mut cache);
        let cached = second.row_at_cached(0, &mut cache);
        let expected = second.row_at(0);

        assert_eq!(cached.dry_bulb_c.to_bits(), expected.dry_bulb_c.to_bits());
        assert_eq!(cached.dry_bulb_c.to_bits(), 42.0_f64.to_bits());
    }

    #[test]
    fn lazy_hourly_blocks_match_eager_across_year_end_and_actual_stamps() {
        use super::{FirstHour, RecordStamp, ResampledWeather, WeatherYear};
        let mut source = differential_hourly_series(2, false);
        let start_date = NaiveDate::from_ymd_opt(2023, 12, 31).expect("date");
        source.stamps = (0..source.len())
            .map(|index| {
                let at = start_date.and_hms_opt(0, 0, 0).expect("time")
                    + chrono::Duration::hours(index as i64);
                RecordStamp {
                    year: at.year(),
                    month: at.month() as u8,
                    day: at.day() as u8,
                    hour: at.hour() as u8 + 1,
                    minute: 0,
                }
            })
            .collect();
        let source = Arc::new(source);
        let start = NaiveDate::from_ymd_opt(2023, 12, 31)
            .expect("date")
            .and_hms_opt(23, 0, 0)
            .expect("time");
        for step_secs in [900u32, 300, 60, 1] {
            let eager = source
                .resample(step_secs, FirstHour::Hour24, start, WeatherYear::Actual)
                .expect("actual-year eager resample");
            let grid = ResampledWeather::resample(
                Arc::clone(&source),
                step_secs,
                FirstHour::Hour24,
                start,
                WeatherYear::Actual,
            )
            .expect("actual-year lazy grid");
            for row in 0..eager.len() {
                assert_eq!(
                    grid.get(super::WeatherField::DryBulbC, row).to_bits(),
                    eager.dry_bulb_c[row].to_bits(),
                    "step {step_secs}, row {row}"
                );
            }
        }
    }

    /// The streaming mains climate matches the legacy slice computation
    /// bitwise across standard and leap full-year series, including every
    /// monthly mean boundary.
    #[test]
    fn lazy_mains_climate_matches_eager_across_standard_and_leap_years() {
        use super::{FirstHour, ResampledWeather, WeatherYear, mains_climate_from_dry_bulb};
        for days in [365usize, 366] {
            let source = Arc::new(differential_hourly_series(days, false));
            for step_secs in [3600u32, 900, 300, 60] {
                let start = NaiveDate::from_ymd_opt(2024, 1, 1)
                    .expect("date")
                    .and_hms_opt(0, 0, 0)
                    .expect("time");
                let eager = source
                    .resample(step_secs, FirstHour::Hour24, start, WeatherYear::Typical)
                    .expect("eager resample");
                let grid = ResampledWeather::resample(
                    Arc::clone(&source),
                    step_secs,
                    FirstHour::Hour24,
                    start,
                    WeatherYear::Typical,
                )
                .expect("lazy grid");
                let (avg, range) = grid.mains_climate();
                let (expected_avg, expected_range) =
                    mains_climate_from_dry_bulb(eager.len(), step_secs, |index| {
                        eager.dry_bulb_c[index]
                    });
                assert_eq!(
                    avg.to_bits(),
                    expected_avg.to_bits(),
                    "days {days}, step {step_secs}: annual mean"
                );
                assert_eq!(
                    range.to_bits(),
                    expected_range.to_bits(),
                    "days {days}, step {step_secs}: monthly range"
                );
            }
        }
    }

    /// At one second the full eager grid exceeds the explicit memory guard.
    /// The row-by-row oracle checks the streaming annual and monthly sums
    /// over standard and leap years without materializing that grid.
    #[test]
    fn streaming_mains_climate_matches_lazy_rows_at_one_second_over_full_years() {
        use super::{
            FirstHour, ResampledWeather, WeatherField, WeatherYear, mains_climate_from_dry_bulb,
        };
        for days in [365usize, 366] {
            let source = Arc::new(differential_hourly_series(days, false));
            let start = NaiveDate::from_ymd_opt(2024, 1, 1)
                .expect("date")
                .and_hms_opt(0, 0, 0)
                .expect("time");
            let grid = ResampledWeather::resample(
                source,
                1,
                FirstHour::Hour24,
                start,
                WeatherYear::Typical,
            )
            .expect("the one-second lazy grid resolves");
            let (expected_avg, expected_range) =
                mains_climate_from_dry_bulb(grid.len(), 1, |index| {
                    grid.get(WeatherField::DryBulbC, index)
                });
            let (avg, range) = grid.mains_climate();
            assert_eq!(
                avg.to_bits(),
                expected_avg.to_bits(),
                "days {days}: annual mean"
            );
            assert_eq!(
                range.to_bits(),
                expected_range.to_bits(),
                "days {days}: monthly range"
            );
        }
    }

    #[test]
    fn record_layout_rejects_non_divisible_hourly_steps() {
        use super::{RecordLayout, WeatherError};

        let err = RecordLayout::new(3600, 700)
            .expect_err("sub-hourly step not dividing 3600 s must be rejected");
        assert!(
            matches!(&err, WeatherError::Resample(msg) if msg.contains("divide the hour")),
            "unexpected error for (3600, 700): {err:?}"
        );

        let err = RecordLayout::new(3600, 5400)
            .expect_err("super-hourly step not a multiple of 3600 s must be rejected");
        assert!(
            matches!(&err, WeatherError::Resample(msg) if msg.contains("incompatible timestep")),
            "unexpected error for (3600, 5400): {err:?}"
        );

        assert!(
            matches!(RecordLayout::new(3600, 0), Err(WeatherError::Resample(_))),
            "zero run step must be rejected"
        );
        assert!(
            matches!(RecordLayout::new(0, 0), Err(WeatherError::Resample(_))),
            "zero file and run step must be rejected"
        );
    }

    #[test]
    fn memory_estimators_are_positive_and_monotonic() {
        let small = differential_hourly_series(1, false);
        let large = differential_hourly_series(2, false);
        let small_bytes = small.estimated_retained_memory_bytes();
        let large_bytes = large.estimated_retained_memory_bytes();
        assert!(small_bytes > 0);
        assert!(large_bytes > small_bytes);
        assert!(
            large.estimated_memory_bytes().expect("fits usize")
                > small.estimated_memory_bytes().expect("fits usize")
        );

        let start = NaiveDate::from_ymd_opt(2024, 1, 1)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("time");
        use super::ResampledWeather;
        let source = Arc::new(small);
        let materialized = ResampledWeather::resample(
            Arc::clone(&source),
            3600,
            FirstHour::Hour24,
            start,
            WeatherYear::Typical,
        )
        .expect("same-step grid");
        let lazy =
            ResampledWeather::resample(source, 900, FirstHour::Hour24, start, WeatherYear::Typical)
                .expect("lazy grid");
        assert!(materialized.estimated_memory_bytes() > 0);
        assert!(lazy.estimated_memory_bytes() > 0);
        assert!(
            materialized.estimated_memory_bytes() >= large_bytes / 2,
            "the materialized grid counts its retained series"
        );
    }

    #[test]
    fn lazy_weather_estimator_counts_cloned_metadata() {
        use super::ResampledWeather;

        let start = NaiveDate::from_ymd_opt(2024, 1, 1)
            .expect("date")
            .and_hms_opt(0, 0, 0)
            .expect("time");
        let short_source = Arc::new(differential_hourly_series(1, false));
        let mut long_series = differential_hourly_series(1, false);
        long_series.meta.station_wmo = Some("725650".to_string());
        long_series.meta.dst_dates =
            WeatherDstDates::Unsupported("2nd Sunday in March, 1st Sunday in November".to_string());
        let long_source = Arc::new(long_series);
        let lazy_overhead = |source: &Arc<WeatherTimeSeries>| {
            let grid = ResampledWeather::resample(
                Arc::clone(source),
                900,
                FirstHour::Hour24,
                start,
                WeatherYear::Typical,
            )
            .expect("lazy grid");
            grid.estimated_memory_bytes() - source.estimated_retained_memory_bytes()
        };
        let short_overhead = lazy_overhead(&short_source);
        let long_overhead = lazy_overhead(&long_source);
        let added_metadata = crate::memory::option_string_bytes(&long_source.meta.station_wmo)
            + match &long_source.meta.dst_dates {
                WeatherDstDates::Unsupported(raw) => crate::memory::string_bytes(raw),
                _ => 0,
            };

        assert!(
            long_overhead >= short_overhead + added_metadata,
            "the lazy grid must count its own cloned station and DST strings"
        );
    }
}
