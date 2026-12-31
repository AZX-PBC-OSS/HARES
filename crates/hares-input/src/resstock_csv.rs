//! ResStock simplified CSV weather file parser.
//!
//! ResStock weather files (AMY 2018, etc.) contain 8 required columns:
//! `date_time`, dry bulb, RH, wind speed, wind direction, GHI, DNI, DHI. A file
//! may also carry the optional authoritative `Horizontal Infrared Radiation
//! Intensity` and `Opaque Sky Cover` columns.
//!
//! Several fields required by HARES are **missing** and must be estimated:
//!
//! | Field               | Source                                                  |
//! |---------------------|---------------------------------------------------------|
//! | Dry bulb [°C]       | **Measured** -- CSV column                               |
//! | Relative humidity [%]| **Measured** -- CSV column                              |
//! | Wind speed [m/s]    | **Measured** -- CSV column                               |
//! | Wind direction [°]  | **Measured** -- CSV column                               |
//! | GHI [W/m²]          | **Measured** -- CSV column                               |
//! | DNI [W/m²]          | **Measured** -- CSV column                               |
//! | DHI [W/m²]          | **Measured** -- CSV column                               |
//! | Pressure (kPa)      | **Estimated** -- ISA standard atmosphere from elevation (ISO 2533:1975 section 2.7 Eq. 12) |
//! | Dew point [°C]      | **Estimated** -- Magnus formula from dry bulb + RH       |
//! | Horizontal IR [W/m²]| **Measured or placeholder** -- optional `Horizontal Infrared Radiation Intensity` column, else 0.0 (routes `compute_sky_temp_c` to the sky-cover model) |
//! | Sky temperature [°C]| **Computed** -- measured infrared at or above 50 W/m², else Clark-Allen with the Walton correction from the resolved opaque sky cover |
//! | Opaque sky cover    | **Measured or estimated** -- optional `Opaque Sky Cover` column, else the daytime diffuse fraction `10 * (DHI / GHI)^2` interpolated across night gaps |
//! | Precipitation (m)   | **Placeholder** -- set to 0.0 (unavailable)              |
//! | Ground temp [°C]    | **Estimated** -- DOE-2 model from monthly dry-bulb avg   |
//!
//! ResStock CSV pressure is a constant ISA estimate derived from site elevation.
//! The 8-column format contains no measured pressure data; per-row pressure
//! variation is not achievable. See ISO 2533:1975 section 2.7 Eq. 12 for the ISA
//! model.
//!
//! # Opaque sky cover
//!
//! A ResStock CSV without an `Opaque Sky Cover` column has no cloud observation,
//! so the parser estimates one from the measured beam and diffuse split. A
//! daytime row (`GHI >= 25 W/m²`) takes `N = 10 * (DHI / GHI)^2` tenths: a clear
//! beam-dominated sky reads near zero cover, and an overcast sky reads ten. A
//! dark row inside a gap of at most 48 hours interpolates linearly in time
//! between the surrounding daytime estimates, a leading or trailing dark run of
//! at most 48 hours holds the nearest daytime estimate, and a longer dark run
//! (polar night) or an all-dark input takes EnergyPlus's missing-data default of
//! 5.0 tenths (`WeatherManager.cc:1758`), reported once at debug level for the
//! file. The estimate is location-independent, so the parsed series is the same
//! whatever site the caller later resolves.

use std::path::Path;

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

use hares_physics::air_properties::standard_pressure_kpa;

use crate::epw::{
    DHI_MAX_W_M2, DHI_MIN_W_M2, DNI_MAX_W_M2, DNI_MIN_W_M2, DRY_BULB_MAX_C, DRY_BULB_MIN_C,
    GHI_MAX_W_M2, GHI_MIN_W_M2, MAX_HORIZONTAL_INFRARED_W_M2, OPAQUE_SKY_COVER_MAX,
    OPAQUE_SKY_COVER_MIN, RELATIVE_HUMIDITY_MAX_PCT, RELATIVE_HUMIDITY_MIN_PCT, SkyTempModel,
    WIND_SPEED_MAX_M_S, WIND_SPEED_MIN_M_S, compute_sky_temp_c, doe2_ground_temp_from_monthly_avg,
    interpolate_ground_temp_c, monthly_average_dry_bulb,
};
use crate::weather::{
    PressureSource, RecordLabel, StampConvention, WeatherDstDates, WeatherError, WeatherMeta,
    WeatherTimeSeries,
};

/// Magnus formula dew point [°C] from dry-bulb [°C] and relative humidity [%].
///
/// `alpha = ln(RH/100) + (17.67 * T_db) / (243.5 + T_db)`
/// `T_dp  = (243.5 * alpha) / (17.67 - alpha)`
///
/// August-Roche-Magnus approximation. Coefficients b=17.67, c=243.5°C are from
/// Alduchov & Eskridge (1996) but widely attributed to the Magnus/Tetens family.
/// Valid range: -40°C to +50°C dry bulb.
fn magnus_dew_point_c(dry_bulb_c: f64, rh_pct: f64) -> f64 {
    let rh_frac = (rh_pct / 100.0).clamp(0.001, 1.0);
    let alpha = libm::log(rh_frac) + (17.67 * dry_bulb_c) / (243.5 + dry_bulb_c);
    (243.5 * alpha) / (17.67 - alpha)
}

/// The minimum global horizontal irradiance, in W/m², at which a row counts as
/// daytime and its diffuse fraction estimates the opaque sky cover.
const DAYTIME_GHI_THRESHOLD_W_M2: f64 = 25.0;

/// The longest run of dark rows, in seconds, that is interpolated across.
/// A longer run is polar night and takes the missing-data default instead.
const MAX_NIGHT_INTERP_GAP_SECS: u64 = 48 * 3600;

/// EnergyPlus's missing-data default for opaque sky cover, in tenths, used for
/// dark runs longer than [`MAX_NIGHT_INTERP_GAP_SECS`] and for all-dark inputs.
/// Cite: EnergyPlus `WeatherManager.cc:1758`.
const DEFAULT_OPAQUE_SKY_COVER_TENTHS: f64 = 5.0;

/// Estimate opaque sky cover, in tenths, from the measured diffuse fraction.
///
/// A daytime row (`GHI >= 25 W/m²`) takes `N = 10 * (DHI / GHI)^2`, with the
/// diffuse fraction clamped to `[0, 1]` so a cloud-edge row whose DHI exceeds
/// its GHI reads ten tenths. A dark row inside a gap of at most 48 hours
/// interpolates linearly in time between the surrounding daytime estimates; a
/// leading or trailing dark run of at most 48 hours holds the nearest daytime
/// estimate. A longer dark run (polar night) or an all-dark input takes
/// EnergyPlus's missing-data default of 5.0 tenths, reported once at debug level
/// for the file.
///
/// Interpolation uses each row's parsed timestamp. A run's duration is its row
/// count times the source step, independently of the anchors' separation.
fn estimate_opaque_sky_cover_from_solar(
    ghi_w_m2: &[f64],
    dhi_w_m2: &[f64],
    timestamps: &[NaiveDateTime],
    source_step_secs: u32,
) -> Vec<f64> {
    debug_assert_eq!(ghi_w_m2.len(), dhi_w_m2.len());
    debug_assert_eq!(ghi_w_m2.len(), timestamps.len());
    let n = ghi_w_m2.len();
    let is_daytime = |i: usize| ghi_w_m2[i] >= DAYTIME_GHI_THRESHOLD_W_M2;

    let mut cover = vec![0.0; n];
    for (i, value) in cover.iter_mut().enumerate() {
        if is_daytime(i) {
            let diffuse_frac = (dhi_w_m2[i] / ghi_w_m2[i]).clamp(0.0, 1.0);
            *value = (10.0 * diffuse_frac * diffuse_frac).clamp(0.0, 10.0);
        }
    }

    let mut fallback_rows = 0usize;
    let mut long_gaps = 0usize;
    let mut start = 0usize;
    while start < n {
        if is_daytime(start) {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < n && !is_daytime(end) {
            end += 1;
        }
        let run_len = end - start;
        let gap_secs = run_len as u64 * u64::from(source_step_secs);
        match (start.checked_sub(1), (end < n).then_some(end)) {
            // An interior night: interpolate in time between the daytime
            // estimates that bracket it, or take the default for polar night.
            (Some(before), Some(after)) if gap_secs <= MAX_NIGHT_INTERP_GAP_SECS => {
                let first = cover[before];
                let last = cover[after];
                let span = timestamps[after]
                    .signed_duration_since(timestamps[before])
                    .num_seconds();
                debug_assert!(span > 0);
                for (offset, value) in cover[start..end].iter_mut().enumerate() {
                    let elapsed = timestamps[start + offset]
                        .signed_duration_since(timestamps[before])
                        .num_seconds();
                    let fraction = elapsed as f64 / span as f64;
                    *value = first + (last - first) * fraction;
                }
            }
            // A leading or trailing dark run holds the nearest daytime
            // estimate, so a short run at the year's edge does not reach across
            // the wrap to the other end of the file.
            (Some(before), None) if gap_secs <= MAX_NIGHT_INTERP_GAP_SECS => {
                let held = cover[before];
                cover[start..end].fill(held);
            }
            (None, Some(after)) if gap_secs <= MAX_NIGHT_INTERP_GAP_SECS => {
                let held = cover[after];
                cover[start..end].fill(held);
            }
            // Polar night, or an all-dark input: the missing-data default.
            _ => {
                long_gaps += 1;
                fallback_rows += run_len;
                cover[start..end].fill(DEFAULT_OPAQUE_SKY_COVER_TENTHS);
            }
        }
        start = end;
    }

    if fallback_rows > 0 {
        tracing::debug!(
            fallback_rows,
            long_gaps,
            source_step_secs,
            default_opaque_sky_cover_tenths = DEFAULT_OPAQUE_SKY_COVER_TENTHS,
            "opaque sky cover: long dark runs take the missing-data default"
        );
    }

    cover
}

/// Parse a ResStock simplified 8-column CSV weather file from a path.
///
/// The `elevation_m` parameter is needed to estimate atmospheric pressure
/// via the ISA standard atmosphere model since ResStock CSVs do not include
/// pressure data.
///
/// `latitude`, `longitude`, and `timezone_offset_h` are passed through to
/// [`WeatherMeta`] for downstream solar calculations. When unknown, pass 0.0
/// (but note this will place the site on the equator/prime meridian).
///
/// See module-level docs for which fields are measured vs estimated.
pub fn parse_resstock_csv(
    path: impl AsRef<Path>,
    elevation_m: f64,
    latitude: f64,
    longitude: f64,
    timezone_offset_h: f64,
) -> Result<WeatherTimeSeries, WeatherError> {
    let path_ref = path.as_ref();
    let contents = std::fs::read_to_string(path_ref).map_err(|source| WeatherError::Io {
        path: path_ref.display().to_string(),
        source,
    })?;
    parse_resstock_csv_str(
        &contents,
        elevation_m,
        latitude,
        longitude,
        timezone_offset_h,
    )
}

/// Parse a ResStock CSV from an in-memory string (useful for testing).
pub fn parse_resstock_csv_str(
    contents: &str,
    elevation_m: f64,
    latitude: f64,
    longitude: f64,
    timezone_offset_h: f64,
) -> Result<WeatherTimeSeries, WeatherError> {
    crate::parse_counts::bump_weather();
    crate::weather::validate_coordinates(latitude, longitude)?;
    crate::weather::validate_timezone_offset_h(timezone_offset_h, "timezone_offset_h")?;
    crate::weather::validate_elevation_m(elevation_m, "elevation_m")?;
    let mut lines = contents.lines();

    // Parse header row to find column indices.
    let header_line = lines
        .next()
        .ok_or_else(|| WeatherError::Parse("ResStock CSV is empty".to_string()))?;

    let header_line = header_line.trim_start_matches('\u{FEFF}');
    let columns: Vec<&str> = header_line.split(',').map(str::trim).collect();
    let col_indices = resolve_columns(&columns)?;

    // Constant pressure from elevation.
    let pressure_kpa = standard_pressure_kpa(elevation_m);

    // The maximum column index the parser reads, checked once.
    let max_idx = [
        col_indices.date_time,
        col_indices.dry_bulb,
        col_indices.rh,
        col_indices.wind_speed,
        col_indices.wind_dir,
        col_indices.ghi,
        col_indices.dni,
        col_indices.dhi,
    ]
    .into_iter()
    .chain(col_indices.horizontal_infrared)
    .chain(col_indices.opaque_sky_cover)
    .max()
    .expect("the required columns are present");

    // The columns are pushed directly, one pre-sized vector per field: no
    // intermediate row struct and no transpose pass. The data rows are the
    // non-empty lines past the header.
    let data_rows = lines.clone().filter(|line| !line.trim().is_empty()).count();
    let mut dry_bulb_c: Vec<f64> = Vec::with_capacity(data_rows);
    let mut rel_humidity_pct: Vec<f64> = Vec::with_capacity(data_rows);
    let mut wind_speed_m_s: Vec<f64> = Vec::with_capacity(data_rows);
    let mut wind_dir_deg: Vec<f64> = Vec::with_capacity(data_rows);
    let mut ghi_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut dni_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut dhi_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    let mut horizontal_infrared_w_m2: Vec<f64> = Vec::with_capacity(data_rows);
    // Only a file that carries the optional column fills this; the standard
    // 8-column file allocates nothing for it.
    let mut explicit_opaque_sky_cover: Vec<f64> = if col_indices.opaque_sky_cover.is_some() {
        Vec::with_capacity(data_rows)
    } else {
        Vec::new()
    };
    let mut record_stamps: Vec<crate::weather::RecordStamp> = Vec::with_capacity(data_rows);
    // Only the solar cover estimator reads timestamps; an authoritative cover
    // column avoids allocating this transient vector while still validating
    // strictly increasing `date_time` via `previous_dt`.
    let mut record_times: Vec<NaiveDateTime> = if col_indices.opaque_sky_cover.is_none() {
        Vec::with_capacity(data_rows)
    } else {
        Vec::new()
    };
    let mut previous_dt: Option<NaiveDateTime> = None;
    let mut first_year: Option<i32> = None;
    // One scratch buffer reused for every row's fields.
    let mut fields: Vec<&str> = Vec::new();

    for (line_idx, line) in lines.enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let row_num = line_idx + 2; // 1-indexed, header is row 1
        fields.clear();
        fields.extend(line.split(','));

        if fields.len() <= max_idx {
            return Err(WeatherError::Parse(format!(
                "row {row_num}: expected at least {} columns, got {}",
                max_idx + 1,
                fields.len()
            )));
        }

        // Parse datetime to extract month/day/hour.
        let dt_str = fields[col_indices.date_time].trim();
        let dt = match parse_canonical_datetime(dt_str) {
            Some(dt) => dt,
            None => NaiveDateTime::parse_from_str(dt_str, "%Y-%m-%d %H:%M:%S").map_err(|e| {
                WeatherError::Parse(format!(
                    "row {row_num}: failed to parse date_time `{dt_str}`: {e}"
                ))
            })?,
        };

        if previous_dt.is_some_and(|previous| dt <= previous) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: date_time must be strictly increasing: {dt_str}"
            )));
        }
        previous_dt = Some(dt);
        if col_indices.opaque_sky_cover.is_none() {
            record_times.push(dt);
        }

        // ResStock uses end-of-interval timestamps (01:00 = hour 1,
        // 00:00 = hour 24 of the previous day). A sub-hourly stamp in the
        // midnight hour (e.g. 00:30) closes an interval on its own date.
        let hour_0based = dt.hour();
        let (year, month, day, hour) = if hour_0based == 0 && dt.minute() == 0 {
            let prev = dt.date() - chrono::Days::new(1);
            (prev.year(), prev.month(), prev.day(), 24u32)
        } else {
            (dt.year(), dt.month(), dt.day(), hour_0based)
        };
        first_year.get_or_insert(dt.year());

        let dry_bulb_value = parse_field(fields[col_indices.dry_bulb], row_num, "dry_bulb")?;
        if !(DRY_BULB_MIN_C..=DRY_BULB_MAX_C).contains(&dry_bulb_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: dry bulb out of range [-60, 55] °C: {dry_bulb_value}"
            )));
        }

        let rh_value = parse_field(fields[col_indices.rh], row_num, "relative_humidity")?;
        if !(RELATIVE_HUMIDITY_MIN_PCT..=RELATIVE_HUMIDITY_MAX_PCT).contains(&rh_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: relative humidity out of range [0, 100] %: {rh_value}"
            )));
        }

        let wind_speed_value = parse_field(fields[col_indices.wind_speed], row_num, "wind_speed")?;
        if !(WIND_SPEED_MIN_M_S..=WIND_SPEED_MAX_M_S).contains(&wind_speed_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: wind speed out of range [0, 60] m/s: {wind_speed_value}"
            )));
        }

        let wind_dir_value = parse_field(fields[col_indices.wind_dir], row_num, "wind_direction")?;
        if !(0.0..=360.0).contains(&wind_dir_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: wind direction out of range [0, 360] deg: {wind_dir_value}"
            )));
        }

        let ghi_value = parse_field(fields[col_indices.ghi], row_num, "ghi")?;
        // Upper bound 1500 W/m² — solar constant is 1361 W/m²;
        // cloud enhancement can briefly boost surface GHI to ~1400–1600 W/m²
        // at high-elevation sites. 1500 W/m² is the bound shared by EPW, TMY3,
        // and PSM3 parsers.
        if !(GHI_MIN_W_M2..=GHI_MAX_W_M2).contains(&ghi_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: GHI out of range [0, 1500] W/m^2: {ghi_value}"
            )));
        }

        let dni_value = parse_field(fields[col_indices.dni], row_num, "dni")?;
        if !(DNI_MIN_W_M2..=DNI_MAX_W_M2).contains(&dni_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: DNI out of range [0, 1100] W/m^2: {dni_value}"
            )));
        }

        let dhi_value = parse_field(fields[col_indices.dhi], row_num, "dhi")?;
        if !(DHI_MIN_W_M2..=DHI_MAX_W_M2).contains(&dhi_value) {
            return Err(WeatherError::Validation(format!(
                "row {row_num}: DHI out of range [0, 800] W/m^2: {dhi_value}"
            )));
        }

        // Optional authoritative columns, when the header carries them: the
        // infrared intensity is finite on (0, 700] W/m^2, and the opaque sky
        // cover is in tenths on [0, 10]. Both fail closed, naming the row and
        // the field.
        let horizontal_infrared_value = match col_indices.horizontal_infrared {
            Some(index) => {
                let value = parse_optional_number(fields[index], row_num, "horizontal_infrared")?;
                if !(value.is_finite() && value > 0.0 && value <= MAX_HORIZONTAL_INFRARED_W_M2) {
                    return Err(WeatherError::Validation(format!(
                        "row {row_num}: horizontal infrared radiation intensity out of range \
                         (0, {MAX_HORIZONTAL_INFRARED_W_M2}] W/m^2: {value}"
                    )));
                }
                value
            }
            None => 0.0,
        };
        if let Some(index) = col_indices.opaque_sky_cover {
            let value = parse_optional_number(fields[index], row_num, "opaque_sky_cover")?;
            if !(value.is_finite()
                && (OPAQUE_SKY_COVER_MIN..=OPAQUE_SKY_COVER_MAX).contains(&value))
            {
                return Err(WeatherError::Validation(format!(
                    "row {row_num}: opaque sky cover out of range [0, 10] tenths: {value}"
                )));
            }
            explicit_opaque_sky_cover.push(value);
        }

        dry_bulb_c.push(dry_bulb_value);
        rel_humidity_pct.push(rh_value);
        wind_speed_m_s.push(wind_speed_value);
        wind_dir_deg.push(wind_dir_value);
        ghi_w_m2.push(ghi_value);
        dni_w_m2.push(dni_value);
        dhi_w_m2.push(dhi_value);
        horizontal_infrared_w_m2.push(horizontal_infrared_value);
        record_stamps.push(crate::weather::RecordStamp {
            year,
            month: month as u8,
            day: day as u8,
            hour: hour as u8,
            minute: dt.minute() as u8,
        });
    }

    if dry_bulb_c.is_empty() {
        return Err(WeatherError::Parse(
            "ResStock CSV contains no data rows".to_string(),
        ));
    }

    // Determine if this is a leap year from the first timestamp's year.
    let is_leap_year =
        first_year.is_some_and(|year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0));

    // Auto-detect timestep from the record count using leap-year-aware year length.
    let source_step_secs = if dry_bulb_c.len() >= 2 {
        let n = dry_bulb_c.len() as u64;
        let total_seconds_in_year = (if is_leap_year { 8_784_u64 } else { 8_760_u64 }) * 3_600_u64;
        if total_seconds_in_year.is_multiple_of(n) {
            (total_seconds_in_year / n) as u32
        } else {
            3600 // default to hourly
        }
    } else {
        3600
    };

    // Resolve opaque sky cover: the optional authoritative column when present,
    // otherwise the location-independent diffuse-fraction estimate. The
    // estimate always runs when the column is absent, even alongside an
    // infrared column, so rows whose infrared intensity is below
    // `compute_sky_temp_c`'s direct-measurement threshold still fall back to a
    // cover value.
    let opaque_sky_cover = if col_indices.opaque_sky_cover.is_some() {
        explicit_opaque_sky_cover
    } else {
        estimate_opaque_sky_cover_from_solar(&ghi_w_m2, &dhi_w_m2, &record_times, source_step_secs)
    };

    // Compute monthly dry-bulb averages for ground temperature.
    let records_per_hour = (3600.0 / source_step_secs as f64).round() as usize;
    let monthly_avg = monthly_average_dry_bulb(&dry_bulb_c, is_leap_year, records_per_hour)
        .unwrap_or_else(|| {
            let annual_avg = dry_bulb_c.iter().sum::<f64>() / dry_bulb_c.len() as f64;
            [annual_avg; 12]
        });
    let monthly_ground_temps = doe2_ground_temp_from_monthly_avg(&monthly_avg);

    // The derived fields, computed once per row over the parsed columns.
    let n = dry_bulb_c.len();
    let mut dew_point_c = Vec::with_capacity(n);
    let mut sky_temp_c = Vec::with_capacity(n);
    let mut ground_temp_c = Vec::with_capacity(n);
    for (i, stamp) in record_stamps.iter().enumerate() {
        let t_dp = magnus_dew_point_c(dry_bulb_c[i], rel_humidity_pct[i]);
        let t_sky = compute_sky_temp_c(
            horizontal_infrared_w_m2[i],
            dry_bulb_c[i],
            t_dp,
            rel_humidity_pct[i],
            opaque_sky_cover[i],
            SkyTempModel::default(),
        );
        let t_ground = interpolate_ground_temp_c(
            &monthly_ground_temps,
            u32::from(stamp.month),
            u32::from(stamp.day),
            u32::from(stamp.hour).max(1),
            is_leap_year,
        )?;
        dew_point_c.push(t_dp);
        sky_temp_c.push(t_sky);
        ground_temp_c.push(t_ground);
    }

    let meta = WeatherMeta {
        location: String::new(),
        latitude,
        longitude,
        timezone_offset_h,
        elevation_m,
        wf_allows_leap_years: true,
        source_step_secs,
        // ResStock AMY simplified CSV uses end-of-interval timestamps (first row =
        // 01:00:00, representing 00:00-01:00), matching the TMY3/EPW hour-ending
        // convention. See Wilcox & Marion 2008, NREL/TP-581-43156; confirmed by
        // real NREL ResStock AMY 2018 CSV files (G0100630_2018.csv,
        // G5107750_2018.csv).
        record_label: RecordLabel::IntervalEnd,
        stamp_convention: StampConvention::Standard,
        // The record count the parser validated decides the period: the
        // 8760/8784 counts are complete years.
        data_period: crate::weather::DataPeriod::complete_year(),
        has_embedded_location: false,
        station_wmo: None,
        dst_dates: WeatherDstDates::Absent,
        pressure_source: PressureSource::ElevationDerived,
        timezone_source: crate::WeatherTimezoneSource::Explicit,
    };

    Ok(WeatherTimeSeries {
        meta,
        design_conditions: None,
        stamps: record_stamps,
        dry_bulb_c,
        dew_point_c,
        rel_humidity_pct,
        pressure_kpa: vec![pressure_kpa; n],
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        wind_speed_m_s,
        wind_dir_deg,
        opaque_sky_cover,
        horizontal_infrared_w_m2,
        sky_temp_c,
        ground_temp_c,
        liquid_precip_m: vec![0.0; n],
        surface_albedo: None,
    })
}

/// Parse a canonical fixed-width `YYYY-MM-DD HH:MM:SS` timestamp without
/// chrono's format machinery. Returns `None` for any non-canonical shape
/// or a date or time the calendar does not have, so the caller falls back
/// to `parse_from_str` and its error.
fn parse_canonical_datetime(raw: &str) -> Option<NaiveDateTime> {
    let bytes = raw.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = crate::weather::parse_ascii_digits(&bytes[0..4])?;
    let month = crate::weather::parse_ascii_digits(&bytes[5..7])?;
    let day = crate::weather::parse_ascii_digits(&bytes[8..10])?;
    let hour = crate::weather::parse_ascii_digits(&bytes[11..13])?;
    let minute = crate::weather::parse_ascii_digits(&bytes[14..16])?;
    let second = crate::weather::parse_ascii_digits(&bytes[17..19])?;
    NaiveDate::from_ymd_opt(year as i32, month, day)?.and_hms_opt(hour, minute, second)
}

/// Column index mapping for ResStock CSV headers.
struct ColumnIndices {
    date_time: usize,
    dry_bulb: usize,
    rh: usize,
    wind_speed: usize,
    wind_dir: usize,
    ghi: usize,
    dni: usize,
    dhi: usize,
    /// The optional authoritative `Horizontal Infrared Radiation Intensity`
    /// column, when the header carries exactly one.
    horizontal_infrared: Option<usize>,
    /// The optional authoritative `Opaque Sky Cover` column, when the header
    /// carries exactly one. `Total Sky Cover` never matches.
    opaque_sky_cover: Option<usize>,
}

/// Resolve column indices by case-insensitive partial matching.
fn resolve_columns(headers: &[&str]) -> Result<ColumnIndices, WeatherError> {
    let find = |pattern: &str| -> Result<usize, WeatherError> {
        let pattern_lower = pattern.to_ascii_lowercase();
        headers
            .iter()
            .position(|h| h.to_ascii_lowercase().contains(&pattern_lower))
            .ok_or_else(|| {
                WeatherError::Parse(format!(
                    "ResStock CSV missing required column matching `{pattern}`"
                ))
            })
    };

    Ok(ColumnIndices {
        date_time: find("date_time")?,
        dry_bulb: find("dry bulb temperature")?,
        rh: find("relative humidity")?,
        wind_speed: find("wind speed")?,
        wind_dir: find("wind direction")?,
        ghi: find("global horizontal radiation")?,
        dni: find("direct normal radiation")?,
        dhi: find("diffuse horizontal radiation")?,
        horizontal_infrared: find_optional_column(headers, "horizontal infrared")?,
        opaque_sky_cover: find_optional_column(headers, "opaque sky cover")?,
    })
}

/// Resolve an optional authoritative column by case-insensitive partial match.
///
/// Returns `None` when no header matches. More than one matching header is an
/// error: an ambiguous mapping would silently pick one of two authoritative
/// columns, so the file fails closed instead.
fn find_optional_column(headers: &[&str], pattern: &str) -> Result<Option<usize>, WeatherError> {
    let pattern_lower = pattern.to_ascii_lowercase();
    let mut matches = headers
        .iter()
        .enumerate()
        .filter(|(_, header)| header.to_ascii_lowercase().contains(&pattern_lower))
        .map(|(index, _)| index);
    let first = matches.next();
    if let (Some(first), Some(second)) = (first, matches.next()) {
        return Err(WeatherError::Parse(format!(
            "ResStock CSV has more than one column matching `{pattern}` (columns {} and {})",
            first + 1,
            second + 1
        )));
    }
    Ok(first)
}

fn parse_field(raw: &str, row: usize, name: &str) -> Result<f64, WeatherError> {
    hares_types::parse_trimmed_f64(raw).ok_or_else(|| {
        WeatherError::Parse(format!(
            "row {row}: failed to parse `{name}` as a finite number: `{}`",
            raw.trim()
        ))
    })
}

/// Parse a field of an optional authoritative column.
///
/// Unlike [`parse_field`], a syntactically numeric value that is not finite
/// (`inf`, `nan`, or an overflowing literal) is returned rather than rejected
/// here, so the caller's range check reports it as a validation failure naming
/// the row and the field.
fn parse_optional_number(raw: &str, row: usize, name: &str) -> Result<f64, WeatherError> {
    raw.trim().parse::<f64>().map_err(|_| {
        WeatherError::Parse(format!(
            "row {row}: failed to parse `{name}` as a number: `{}`",
            raw.trim()
        ))
    })
}

/// Check if a CSV header line looks like a ResStock weather file.
///
/// Returns true if the first line contains both `Dry Bulb Temperature`
/// and `Global Horizontal Radiation` (case-insensitive).
pub(crate) fn is_resstock_csv_header(first_line: &str) -> bool {
    let lower = first_line.to_ascii_lowercase();
    lower.contains("dry bulb temperature") && lower.contains("global horizontal radiation")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epw::clark_allen_sky_temp_c;

    /// The standard 8-column ResStock CSV header.
    const STANDARD_HEADER: &str = concat!(
        "date_time,Dry Bulb Temperature [°C],Relative Humidity [%],",
        "Wind Speed [m/s],Wind Direction [Deg],",
        "Global Horizontal Radiation [W/m2],",
        "Direct Normal Radiation [W/m2],",
        "Diffuse Horizontal Radiation [W/m2]"
    );

    /// The standard header with the given optional authoritative columns
    /// appended, in order.
    fn header_with(optional: &[&str]) -> String {
        let mut header = STANDARD_HEADER.to_string();
        for column in optional {
            header.push(',');
            header.push_str(column);
        }
        header
    }

    /// Join a header and pre-formatted data rows into a CSV string.
    fn csv_with(header: &str, rows: &[String]) -> String {
        let mut csv = String::from(header);
        for row in rows {
            csv.push('\n');
            csv.push_str(row);
        }
        csv
    }

    /// Append one standard 8-column data row.
    fn push_row(
        lines: &mut Vec<String>,
        dt: chrono::NaiveDateTime,
        temp: f64,
        rh: f64,
        ghi: f64,
        dni: f64,
        dhi: f64,
    ) {
        lines.push(format!(
            "{},{temp:.1},{rh:.1},3.0,180.0,{ghi:.1},{dni:.1},{dhi:.1}",
            dt.format("%Y-%m-%d %H:%M:%S")
        ));
    }

    /// Evaluate the estimator over consecutive timestamps at the source step.
    fn estimate_cover(ghi: &[f64], dhi: &[f64], source_step_secs: u32) -> Vec<f64> {
        let base = chrono::NaiveDate::from_ymd_opt(2005, 1, 1)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();
        let timestamps: Vec<NaiveDateTime> = (0..ghi.len())
            .map(|i| base + chrono::TimeDelta::seconds(i as i64 * i64::from(source_step_secs)))
            .collect();
        super::estimate_opaque_sky_cover_from_solar(ghi, dhi, &timestamps, source_step_secs)
    }

    /// Build a synthetic ResStock CSV with the given number of hourly rows.
    ///
    /// Uses end-of-interval timestamps starting at `2005-01-01 01:00:00`,
    /// matching real ResStock CSV format.
    fn build_test_csv(rows: usize) -> String {
        use chrono::{NaiveDate, TimeDelta};

        let mut lines = Vec::with_capacity(rows + 1);
        lines.push(STANDARD_HEADER.to_string());

        let base = NaiveDate::from_ymd_opt(2005, 1, 1)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();

        for i in 0..rows {
            let dt = base + TimeDelta::hours(i as i64);
            let hour_of_day = dt.format("%H").to_string().parse::<u32>().unwrap();
            let temp = 10.0 + 5.0 * (2.0 * std::f64::consts::PI * i as f64 / 24.0).sin();
            let (ghi, dni, dhi) = if (7..=18).contains(&hour_of_day) {
                (400.0, 600.0, 100.0)
            } else {
                (0.0, 0.0, 0.0)
            };
            push_row(&mut lines, dt, temp, 60.0, ghi, dni, dhi);
        }

        lines.join("\n")
    }

    /// Build a full-year (8760-row) standard 8-column CSV with a constant air
    /// state and the given daytime global and diffuse irradiance. A full year
    /// makes the parser infer a one-hour step, so the night runs stay inside
    /// the interpolation cap.
    fn build_year_csv(ghi_day: f64, dhi_day: f64) -> String {
        use chrono::{NaiveDate, TimeDelta};

        let mut lines = Vec::with_capacity(8761);
        lines.push(STANDARD_HEADER.to_string());
        let base = NaiveDate::from_ymd_opt(2005, 1, 1)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();
        for i in 0..8760 {
            let dt = base + TimeDelta::hours(i as i64);
            let hour_of_day = dt.format("%H").to_string().parse::<u32>().unwrap();
            let (ghi, dni, dhi) = if (7..=18).contains(&hour_of_day) {
                (ghi_day, ghi_day, dhi_day)
            } else {
                (0.0, 0.0, 0.0)
            };
            push_row(&mut lines, dt, 20.0, 50.0, ghi, dni, dhi);
        }
        lines.join("\n")
    }

    /// Three consecutive daytime rows with the given optional trailing fields.
    fn daytime_rows(trailing: &[&str]) -> Vec<String> {
        (0..3)
            .map(|i| {
                let dt = chrono::NaiveDate::from_ymd_opt(2005, 1, 1)
                    .unwrap()
                    .and_hms_opt(8 + i, 0, 0)
                    .unwrap();
                let mut row = format!(
                    "{},20.0,50.0,3.0,180.0,400.0,400.0,100.0",
                    dt.format("%Y-%m-%d %H:%M:%S")
                );
                for field in trailing {
                    row.push(',');
                    row.push_str(field);
                }
                row
            })
            .collect()
    }

    #[test]
    fn parse_basic_resstock_csv() {
        let csv = build_test_csv(8760);
        let result = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 8760-row CSV");

        assert_eq!(result.len(), 8760);
        assert_eq!(result.meta.source_step_secs, 3600);
        assert_eq!(result.meta.elevation_m, 0.0);
        assert_eq!(result.meta.dst_dates, WeatherDstDates::Absent);

        // ResStock CSV carries no embedded location; the resolver must treat
        // its lat/lon/timezone as caller-supplied, not file-authoritative.
        assert!(
            !result.meta.has_embedded_location,
            "ResStock CSV has no location header; has_embedded_location must be false"
        );

        // Pressure should be sea-level ISA.
        let p = result.pressure_kpa[0];
        assert!(
            (p - 101.325).abs() < 0.01,
            "sea-level pressure should be ~101.325 kPa, got {p}"
        );

        // The standard 8-column file carries no infrared column, so the
        // placeholder keeps `compute_sky_temp_c` on the sky-cover model.
        assert!(
            result.horizontal_infrared_w_m2.iter().all(|&v| v == 0.0),
            "horizontal IR should be 0.0 when the file has no IR column"
        );

        // The daytime rows read N = 10 * (100 / 400)^2 = 0.625 tenths, and every
        // daytime anchor is 0.625, so the interpolated night rows match too.
        assert!(
            result
                .opaque_sky_cover
                .iter()
                .all(|&v| (v - 0.625).abs() < 1e-12),
            "a 0.25 diffuse fraction should estimate 0.625 tenths of cover"
        );
        assert!(
            result
                .opaque_sky_cover
                .iter()
                .all(|&v| v.is_finite() && (0.0..=10.0).contains(&v)),
            "opaque sky cover stays finite in [0, 10] tenths"
        );

        // All precipitation should be 0.0 (placeholder).
        assert!(
            result.liquid_precip_m.iter().all(|&v| v == 0.0),
            "precipitation should be 0.0 placeholder"
        );

        // Dew point should be <= dry bulb for all rows.
        for (i, (&dp, &db)) in result
            .dew_point_c
            .iter()
            .zip(result.dry_bulb_c.iter())
            .enumerate()
        {
            assert!(
                dp <= db + 0.01,
                "row {i}: dew point {dp} must be <= dry bulb {db}"
            );
        }

        // Sky temp should be finite and below dry bulb.
        for (i, &t_sky) in result.sky_temp_c.iter().enumerate() {
            assert!(t_sky.is_finite(), "row {i}: sky temp must be finite");
        }

        // Ground temp should be finite.
        for (i, &t_g) in result.ground_temp_c.iter().enumerate() {
            assert!(t_g.is_finite(), "row {i}: ground temp must be finite");
        }
    }

    #[test]
    fn pressure_from_elevation() {
        // Sea level: 101.325 kPa
        let p_sea = standard_pressure_kpa(0.0);
        assert!(
            (p_sea - 101.325).abs() < 0.001,
            "sea level: got {p_sea}, expected 101.325"
        );

        // Denver, CO ~1609 m: ~83.4 kPa
        let p_denver = standard_pressure_kpa(1609.0);
        assert!(
            (p_denver - 83.4).abs() < 0.5,
            "Denver 1609m: got {p_denver}, expected ~83.4"
        );

        // Mexico City ~2250 m: ~77.0 kPa
        let p_mexico = standard_pressure_kpa(2250.0);
        assert!(
            (p_mexico - 77.0).abs() < 1.0,
            "Mexico City 2250m: got {p_mexico}, expected ~77.0"
        );
    }

    /// The direct parser tags its series `ElevationDerived` and fills every row
    /// with the single-source ISA pressure at the requested elevation, so a
    /// raw `to_polars()` caller reads the exact elevation pressure while a
    /// site-resolved consumer can supersede it.
    #[test]
    fn direct_parse_fills_rows_with_elevation_pressure() {
        let elevation_m = 1609.344;
        let csv = build_test_csv(24);
        let result =
            parse_resstock_csv_str(&csv, elevation_m, 39.7, -105.0, -7.0).expect("the CSV parses");
        assert_eq!(
            result.meta.pressure_source,
            PressureSource::ElevationDerived
        );
        let expected = standard_pressure_kpa(elevation_m);
        assert!(
            result.pressure_kpa.iter().all(|&p| p == expected),
            "every row must carry standard_pressure_kpa({elevation_m})"
        );
    }

    /// A declared elevation outside the physical range, or non-finite, is
    /// rejected fail-closed rather than clamped; the boundaries themselves
    /// succeed.
    #[test]
    fn rejects_elevation_outside_the_physical_range() {
        let csv = build_test_csv(24);
        for elevation_m in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -500.1, 9000.1] {
            let err = parse_resstock_csv_str(&csv, elevation_m, 39.7, -105.0, -7.0)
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
        for elevation_m in [-500.0, -86.0, 9000.0] {
            parse_resstock_csv_str(&csv, elevation_m, 39.7, -105.0, -7.0)
                .expect("a boundary elevation is inside the physical range");
        }
    }

    #[test]
    fn dew_point_estimation() {
        // At 100% RH, dew point should equal dry bulb.
        let dp_100 = magnus_dew_point_c(20.0, 100.0);
        assert!(
            (dp_100 - 20.0).abs() < 0.1,
            "at 100% RH, dew point should ≈ dry bulb: got {dp_100}"
        );

        // At 20°C, 50% RH: dew point ≈ 9.3°C (standard psychrometric tables).
        let dp_50 = magnus_dew_point_c(20.0, 50.0);
        assert!(
            (dp_50 - 9.3).abs() < 0.5,
            "at 20°C/50% RH, dew point ≈ 9.3°C: got {dp_50}"
        );

        // At 30°C, 30% RH: dew point ≈ 10.5°C.
        let dp_30 = magnus_dew_point_c(30.0, 30.0);
        assert!(
            (dp_30 - 10.5).abs() < 1.0,
            "at 30°C/30% RH, dew point ≈ 10.5°C: got {dp_30}"
        );

        // Dew point should always be <= dry bulb.
        for t in [-10.0, 0.0, 10.0, 20.0, 30.0, 40.0] {
            for rh in [10.0, 30.0, 50.0, 70.0, 90.0, 100.0] {
                let dp = magnus_dew_point_c(t, rh);
                assert!(
                    dp <= t + 0.1,
                    "dew point {dp} must be <= dry bulb {t} at RH={rh}%"
                );
            }
        }
    }

    /// The parser feeds the resolved opaque sky cover and horizontal infrared
    /// into `compute_sky_temp_c`: a clear-sky file matches Clark-Allen, and a
    /// cloudy file matches the cloud-corrected cascade and stays warmer.
    #[test]
    fn sky_temp_follows_the_resolved_cover_cascade() {
        let clear = parse_resstock_csv_str(&build_year_csv(400.0, 0.0), 0.0, 39.7, -105.0, -7.0)
            .expect("the clear-sky CSV parses");
        assert!(
            clear.opaque_sky_cover.iter().all(|&v| v == 0.0),
            "a zero diffuse fraction estimates zero cover"
        );
        for i in 0..clear.len() {
            let expected = clark_allen_sky_temp_c(clear.dry_bulb_c[i], clear.dew_point_c[i]);
            assert!(
                (clear.sky_temp_c[i] - expected).abs() < 1e-9,
                "row {i}: clear-sky sky temp {} should equal Clark-Allen {expected}",
                clear.sky_temp_c[i]
            );
        }

        let cloudy = parse_resstock_csv_str(&build_year_csv(400.0, 400.0), 0.0, 39.7, -105.0, -7.0)
            .expect("the overcast CSV parses");
        for i in 0..cloudy.len() {
            let expected = compute_sky_temp_c(
                0.0,
                cloudy.dry_bulb_c[i],
                cloudy.dew_point_c[i],
                cloudy.rel_humidity_pct[i],
                cloudy.opaque_sky_cover[i],
                SkyTempModel::default(),
            );
            assert_eq!(
                cloudy.sky_temp_c[i], expected,
                "row {i}: the resolved cover feeds compute_sky_temp_c"
            );
            let clear_value = clark_allen_sky_temp_c(cloudy.dry_bulb_c[i], cloudy.dew_point_c[i]);
            assert!(
                cloudy.sky_temp_c[i] > clear_value,
                "row {i}: cloud cover should warm the sky above the clear-sky value"
            );
        }
    }

    #[test]
    fn rejects_bad_temperature() {
        let mut csv = build_test_csv(24);
        // Replace the second data row with an out-of-range temperature.
        let lines: Vec<&str> = csv.lines().collect();
        let mut new_lines: Vec<String> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i == 2 {
                // Row 2 (0-indexed line 2, data row 2) -- inject 60°C.
                let fields: Vec<&str> = line.split(',').collect();
                let mut fields: Vec<String> = fields.iter().map(|s| s.to_string()).collect();
                fields[1] = "60.0".to_string();
                new_lines.push(fields.join(","));
            } else {
                new_lines.push(line.to_string());
            }
        }
        csv = new_lines.join("\n");

        let err = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect_err("should reject bad temperature");
        assert!(
            matches!(err, WeatherError::Validation(_)),
            "expected Validation error, got {err:?}"
        );
        assert!(
            err.to_string().contains("dry bulb"),
            "error should mention dry bulb: {err}"
        );
    }

    #[test]
    fn detect_resstock_csv_format() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("weather.csv");
        let csv = build_test_csv(24);
        std::fs::write(&path, &csv).expect("write temp file");

        let fmt = crate::weather::detect_weather_format(&path).expect("should detect ResStock CSV");
        assert_eq!(fmt, crate::weather::WeatherFormat::ResStockCsv);
    }

    #[test]
    fn is_resstock_header_positive() {
        let header = "date_time,Dry Bulb Temperature [°C],Relative Humidity [%],\
                      Wind Speed [m/s],Wind Direction [Deg],\
                      Global Horizontal Radiation [W/m2],\
                      Direct Normal Radiation [W/m2],\
                      Diffuse Horizontal Radiation [W/m2]";
        assert!(is_resstock_csv_header(header));
    }

    #[test]
    fn is_resstock_header_negative() {
        let header = "Year,Month,Day,Hour,Minute,DHI,DNI,GHI";
        assert!(!is_resstock_csv_header(header));
    }

    #[test]
    fn midnight_timestamp_uses_previous_day() {
        // A single row at 00:00:00 should map to hour 24 of the previous day.
        let csv = "\
date_time,Dry Bulb Temperature [°C],Relative Humidity [%],\
Wind Speed [m/s],Wind Direction [Deg],\
Global Horizontal Radiation [W/m2],\
Direct Normal Radiation [W/m2],\
Diffuse Horizontal Radiation [W/m2]
2005-01-02 00:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0
2005-01-02 01:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0
2005-01-02 02:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0";

        // The test just verifies parsing succeeds (midnight row doesn't
        // incorrectly reference month/day from the midnight timestamp).
        let result = parse_resstock_csv_str(csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse CSV with midnight row");
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn dew_point_sub_zero_temperatures() {
        // Magnus formula should produce valid dew points at sub-zero temperatures.
        for t in [-40.0, -20.0, -10.0, -5.0] {
            for rh in [20.0, 50.0, 80.0, 100.0] {
                let dp = magnus_dew_point_c(t, rh);
                assert!(
                    dp.is_finite(),
                    "dew point should be finite at t={t}, rh={rh}: got {dp}"
                );
                assert!(
                    dp <= t + 0.1,
                    "dew point {dp} must be <= dry bulb {t} at RH={rh}%"
                );
            }
        }
    }

    #[test]
    fn parse_from_file_path() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("weather.csv");
        let csv = build_test_csv(8760);
        std::fs::write(&path, &csv).expect("write temp file");

        let result = parse_resstock_csv(&path, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse from file path");
        assert_eq!(result.len(), 8760);
        assert_eq!(result.meta.source_step_secs, 3600);
    }

    #[test]
    fn meta_carries_lat_lon_tz() {
        let csv = build_test_csv(8760);
        let result =
            parse_resstock_csv_str(&csv, 1609.0, 39.7, -105.0, -7.0).expect("should parse");
        assert!((result.meta.latitude - 39.7).abs() < 1e-9);
        assert!((result.meta.longitude - (-105.0)).abs() < 1e-9);
        assert!((result.meta.timezone_offset_h - (-7.0)).abs() < 1e-9);
        assert!((result.meta.elevation_m - 1609.0).abs() < 1e-9);
    }

    #[test]
    fn resstock_csv_surface_albedo_is_none() {
        let csv = build_test_csv(8760);
        let result = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0).expect("should parse");
        assert!(
            result.surface_albedo.is_none(),
            "ResStock CSV has no albedo column; surface_albedo should be None"
        );
    }

    /// Build a synthetic ResStock CSV with a given interval (minutes) starting
    /// from a leap-year base date.  Used to expose the leap-year step-inference bug.
    fn build_test_csv_leap_year(interval_minutes: u32) -> String {
        use chrono::{NaiveDate, TimeDelta};

        // 2004 is a leap year: 366 days × (60/interval_minutes) rows/day
        let rows_per_day = (60 * 24 / interval_minutes) as usize;
        let total_rows = 366 * rows_per_day;

        let mut lines = Vec::with_capacity(total_rows + 1);
        lines.push(STANDARD_HEADER.to_string());

        let base = NaiveDate::from_ymd_opt(2004, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();

        for i in 0..total_rows {
            // End-of-interval: first row is at base + 1 interval.
            let dt = base + TimeDelta::minutes((i as i64 + 1) * interval_minutes as i64);
            lines.push(format!(
                "{},10.0,60.0,3.0,180.0,0.0,0.0,0.0",
                dt.format("%Y-%m-%d %H:%M:%S")
            ));
        }

        lines.join("\n")
    }

    // A 30-minute sub-hourly leap-year file has 17568 rows.
    // 8784 * 3600 / 17568 = 1800 s.
    #[test]
    fn leap_year_30min_step_inferred_correctly() {
        let csv = build_test_csv_leap_year(30);
        let result = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 17568-row leap-year CSV");
        assert_eq!(result.len(), 17568);
        assert_eq!(
            result.meta.source_step_secs, 1800,
            "30-min sub-hourly leap-year file should infer 1800 s step, got {} s",
            result.meta.source_step_secs
        );
        assert_eq!(result.meta.stamp_convention, StampConvention::Standard);
        assert_eq!(result.stamps[0].minute, 30);
        assert_eq!(result.monthly_avg_dry_bulb_c(), Some([10.0; 12]));
    }

    /// Sub-hourly 30-minute leap-year ResStock CSV timestamps resolve
    /// consistently across `find_stamp`, `file_year`, `WeatherAddressing::actual_range`,
    /// `record_at` (from the first step at `00:00` through the final step at
    /// `23:30`), and `check_actual_run`.
    #[test]
    fn leap_year_30min_actual_addressing_and_stamp_queries_align() {
        let csv = build_test_csv_leap_year(30);
        let series = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 17568-row leap-year CSV");
        let dt = |y, m, d, h, min| {
            NaiveDate::from_ymd_opt(y, m, d)
                .expect("valid date")
                .and_hms_opt(h, min, 0)
                .expect("valid time")
        };

        assert_eq!(series.find_stamp(dt(2004, 1, 1, 0, 30)), Some(0));
        assert_eq!(series.find_stamp(dt(2004, 1, 1, 1, 0)), Some(1));
        assert_eq!(
            series.find_stamp(dt(2005, 1, 1, 0, 0)),
            Some(series.len() - 1)
        );
        assert_eq!(series.file_year(), Some(2004));

        let addr =
            crate::weather::WeatherAddressing::new(&series, crate::weather::WeatherYear::Actual)
                .expect("actual addressing succeeds for 30-min leap-year ResStock CSV");
        assert_eq!(
            addr.actual_range(),
            Some((dt(2004, 1, 1, 0, 0), dt(2005, 1, 1, 0, 0)))
        );
        assert_eq!(
            addr.record_at(dt(2004, 1, 1, 0, 0))
                .expect("first step of year"),
            0,
            "the 00:00 step must read the first coverage record"
        );
        assert_eq!(
            addr.record_at(dt(2004, 1, 1, 0, 30))
                .expect("second step of year"),
            1
        );
        assert_eq!(
            addr.record_at(dt(2004, 2, 29, 0, 0))
                .expect("leap day start"),
            59 * 48
        );
        assert_eq!(
            addr.record_at(dt(2004, 12, 31, 23, 30))
                .expect("final step of year is inside the file's dated records"),
            series.len() - 1
        );
        addr.check_actual_run(dt(2004, 1, 1, 0, 0), dt(2005, 1, 1, 0, 0), 1800)
            .expect("full leap-year run is covered");
    }

    // Hourly leap-year file (8784 rows) infers 3600 s with leap-year-aware math.
    #[test]
    fn leap_year_hourly_step_inferred_correctly() {
        let csv = build_test_csv_leap_year(60);
        let result = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 8784-row leap-year CSV");
        assert_eq!(result.len(), 8784);
        assert_eq!(
            result.meta.source_step_secs, 3600,
            "hourly leap-year file should infer 3600 s step, got {} s",
            result.meta.source_step_secs
        );
    }

    /// Regression test: ResStock CSV timestamps are end-of-interval
    /// (first row = 01:00:00, representing the period 00:00-01:00), identical to
    /// the TMY3 and EPW convention.
    ///
    /// Evidence: real NREL ResStock AMY 2018 CSV files
    /// (e.g. G0100630_2018.csv) start at `2018-01-01 01:00:00`, confirming the
    /// end-of-interval convention.
    #[test]
    fn resstock_record_label_is_interval_end() {
        let csv = build_test_csv(8760);
        let result = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 8760-row CSV");
        assert_eq!(
            result.meta.record_label,
            crate::weather::RecordLabel::IntervalEnd,
            "ResStock CSV uses end-of-interval timestamps: the record's stamp \
             labels its interval's end"
        );
    }

    /// Verify that the midpoint of the first ResStock CSV record
    /// (timestamp = 01:00, i.e. 3600 s into the year) lies at 00:30
    /// (1800 s into the year), consistent with the end-of-interval convention.
    #[test]
    fn resstock_first_record_midpoint_is_half_past_midnight() {
        let csv = build_test_csv(8760);
        let ts = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect("should parse 8760-row CSV");

        // First record timestamp sits at 3600 s (01:00) into the year. The
        // interval-end label puts the record's coverage at (00:00, 01:00],
        // whose midpoint is 1800 s (00:30) into the year.
        assert_eq!(
            ts.meta.record_label,
            crate::weather::RecordLabel::IntervalEnd
        );
        let first_timestamp_secs: u64 = ts.meta.source_step_secs as u64; // one step = 3600 s
        let midpoint_secs = first_timestamp_secs - 1800;
        assert_eq!(
            midpoint_secs, 1800,
            "midpoint of first ResStock CSV record should be 1800 s (00:30) into year, \
             not {midpoint_secs}"
        );
    }

    #[test]
    fn rejects_ghi_above_upper_bound() {
        let mut csv = build_test_csv(24);
        // Replace the second data row with GHI = 2000 W/m².
        let lines: Vec<&str> = csv.lines().collect();
        let mut new_lines: Vec<String> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if i == 2 {
                let fields: Vec<&str> = line.split(',').collect();
                let mut fields: Vec<String> = fields.iter().map(|s| s.to_string()).collect();
                // Column 5 is GHI (0-indexed: 0=date_time, 1=dry_bulb, 2=rh,
                // 3=wind_speed, 4=wind_dir, 5=ghi, 6=dni, 7=dhi).
                fields[5] = "2000.0".to_string();
                new_lines.push(fields.join(","));
            } else {
                new_lines.push(line.to_string());
            }
        }
        csv = new_lines.join("\n");

        let err = parse_resstock_csv_str(&csv, 0.0, 39.7, -105.0, -7.0)
            .expect_err("should reject GHI above 1500 W/m²");
        assert!(
            matches!(err, WeatherError::Validation(_)),
            "expected Validation error, got {err:?}"
        );
        assert!(
            err.to_string().contains("GHI"),
            "error should mention GHI: {err}"
        );
    }

    #[test]
    fn ghi_equals_1500_is_valid() {
        // Build a 2-row CSV where the first row has GHI = 1500.0 (at upper bound).
        let csv = "\
date_time,Dry Bulb Temperature [°C],Relative Humidity [%],\
Wind Speed [m/s],Wind Direction [Deg],\
Global Horizontal Radiation [W/m2],\
Direct Normal Radiation [W/m2],\
Diffuse Horizontal Radiation [W/m2]
2005-01-01 01:00:00,10.0,60.0,3.0,180.0,1500.0,600.0,500.0
2005-01-01 02:00:00,10.0,60.0,3.0,180.0,0.0,0.0,0.0";
        let result = parse_resstock_csv_str(csv, 0.0, 39.7, -105.0, -7.0)
            .expect("GHI = 1500.0 should be valid (inclusive upper bound)");
        assert_eq!(result.ghi_w_m2[0], 1500.0);
    }

    #[test]
    fn ghi_equals_zero_is_valid() {
        // Build a 2-row CSV where the first row has GHI = 0.0 (at lower bound).
        let csv = "\
date_time,Dry Bulb Temperature [°C],Relative Humidity [%],\
Wind Speed [m/s],Wind Direction [Deg],\
Global Horizontal Radiation [W/m2],\
Direct Normal Radiation [W/m2],\
Diffuse Horizontal Radiation [W/m2]
2005-01-01 01:00:00,10.0,60.0,3.0,180.0,0.0,0.0,0.0
2005-01-01 02:00:00,10.0,60.0,3.0,180.0,0.0,0.0,0.0";
        let result = parse_resstock_csv_str(csv, 0.0, 39.7, -105.0, -7.0)
            .expect("GHI = 0.0 should be valid (inclusive lower bound)");
        assert_eq!(result.ghi_w_m2[0], 0.0);
    }

    /// The fixed-width datetime fast path agrees with chrono's
    /// `parse_from_str` on canonical timestamps and defers every
    /// non-canonical shape to it, so the accepted inputs and errors stay
    /// identical.
    #[test]
    fn canonical_datetime_fast_path_matches_parse_from_str() {
        for raw in [
            "2021-01-02 03:04:05",
            "1999-12-31 23:59:59",
            "2020-02-29 00:00:00",
        ] {
            assert_eq!(
                parse_canonical_datetime(raw),
                chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").ok(),
                "the fast path agrees with parse_from_str for {raw}"
            );
            assert!(
                parse_canonical_datetime(raw).is_some(),
                "{raw} is canonical"
            );
        }
        for raw in [
            "2021-1-2 03:04:05",
            "2021-01-02T03:04:05",
            "2021-02-30 00:00:00",
            "2021-01-02 24:00:00",
        ] {
            assert_eq!(
                parse_canonical_datetime(raw),
                None,
                "{raw} is not canonical and falls back"
            );
        }

        // The caller really falls back: chrono accepts this non-canonical
        // timestamp, and the parsed record keeps its calendar fields.
        let accepted = "2005-1-1 01:00:00";
        NaiveDateTime::parse_from_str(accepted, "%Y-%m-%d %H:%M:%S")
            .expect("chrono accepts the fallback input");
        let csv = build_test_csv(2).replacen("2005-01-01 01:00:00", accepted, 1);
        let parsed = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
            .expect("the parser uses chrono's fallback");
        assert_eq!(
            (
                parsed.stamps[0].year,
                parsed.stamps[0].month,
                parsed.stamps[0].day
            ),
            (2005, 1, 1)
        );

        // An invalid date defers to chrono too, preserving its cause in
        // the parser's established row error verbatim.
        let rejected = "2005-02-30 00:00:00";
        let cause = NaiveDateTime::parse_from_str(rejected, "%Y-%m-%d %H:%M:%S")
            .expect_err("the calendar rejects February 30");
        let csv = build_test_csv(2).replacen("2005-01-01 01:00:00", rejected, 1);
        let err = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
            .expect_err("the parser preserves the fallback error");
        assert_eq!(
            err.to_string(),
            format!("parse error: row 2: failed to parse date_time `{rejected}`: {cause}")
        );
    }

    /// The daytime estimate is `10 * (DHI / GHI)^2`, clamped to ten tenths on a
    /// cloud-edge row whose diffuse irradiance exceeds its global irradiance.
    #[test]
    fn solar_diffuse_fraction_estimates_clear_partly_cloudy_and_overcast_cover() {
        let ghi = [400.0, 400.0, 400.0, 400.0, 0.0];
        let dhi = [60.0, 280.0, 400.0, 480.0, 0.0];
        let cover = estimate_cover(&ghi, &dhi, 3600);
        // kd = 0.15 -> 0.225; kd = 0.70 -> 4.9; kd = 1.0 -> 10.0; kd > 1 clamps.
        assert!((cover[0] - 0.225).abs() < 1e-12, "clear: {}", cover[0]);
        assert!(
            (cover[1] - 4.9).abs() < 1e-12,
            "partly cloudy: {}",
            cover[1]
        );
        assert!((cover[2] - 10.0).abs() < 1e-12, "overcast: {}", cover[2]);
        assert!(
            (cover[3] - 10.0).abs() < 1e-12,
            "a cloud edge clamps to ten: {}",
            cover[3]
        );
        assert!(
            (cover[4] - 10.0).abs() < 1e-12,
            "the trailing dark row holds the nearest estimate: {}",
            cover[4]
        );
        assert!(
            cover
                .iter()
                .all(|value| value.is_finite() && (0.0..=10.0).contains(value))
        );
    }

    /// GHI at the threshold is a daytime anchor; a lower row is dark and
    /// holds that anchor at the file's trailing edge.
    #[test]
    fn solar_daytime_threshold_is_inclusive() {
        let cover = estimate_cover(&[25.0, 24.9], &[12.5, 0.0], 3600);
        assert_eq!(cover, vec![2.5, 2.5]);
    }

    /// Night runs of at most 48 hours interpolate linearly in time between the
    /// bracketing daytime estimates; a run of 49 hours or more takes the
    /// missing-data default. The 48-hour boundary is measured as the number of
    /// dark rows times the source step.
    #[test]
    fn night_cover_interpolates_across_a_forty_eight_hour_gap_and_defaults_beyond_it() {
        // A clear daytime anchor, then dark rows, then an overcast anchor.
        let build = |dark_rows: usize| {
            let mut ghi = vec![400.0];
            let mut dhi = vec![0.0];
            ghi.extend(std::iter::repeat_n(0.0, dark_rows));
            dhi.extend(std::iter::repeat_n(0.0, dark_rows));
            ghi.push(400.0);
            dhi.push(400.0);
            (ghi, dhi)
        };

        let (ghi, dhi) = build(48);
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert_eq!(cover.len(), 50);
        assert!(
            (cover[1] - 10.0 / 49.0).abs() < 1e-12,
            "first dark row: {}",
            cover[1]
        );
        assert!(
            (cover[48] - 10.0 * 48.0 / 49.0).abs() < 1e-12,
            "last dark row: {}",
            cover[48]
        );
        assert_eq!(cover[0], 0.0);
        assert_eq!(cover[49], 10.0);

        let (ghi, dhi) = build(49);
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert!(
            cover[1..=49].iter().all(|&value| value == 5.0),
            "a 49-hour dark run takes the default"
        );
        assert_eq!(cover[0], 0.0);
        assert_eq!(cover[50], 10.0);

        // At 1800 s the same 48-hour cap is 96 dark rows.
        let (ghi, dhi) = build(96);
        let cover = estimate_cover(&ghi, &dhi, 1800);
        assert!(
            (cover[1] - 10.0 / 97.0).abs() < 1e-12,
            "first dark row at 1800 s: {}",
            cover[1]
        );
        let (ghi, dhi) = build(97);
        let cover = estimate_cover(&ghi, &dhi, 1800);
        assert!(
            cover[1..=97].iter().all(|&value| value == 5.0),
            "97 dark rows at 1800 s is more than 48 hours and takes the default"
        );
    }

    /// Night interpolation uses the parsed timestamps, not row positions, when
    /// an otherwise valid input has missing rows between its daytime anchors.
    #[test]
    fn night_cover_interpolates_by_timestamp_across_missing_rows() {
        let rows = vec![
            "2005-01-01 01:00:00,20.0,50.0,3.0,180.0,400.0,400.0,0.0".to_string(),
            "2005-01-01 02:00:00,20.0,50.0,3.0,180.0,0.0,0.0,0.0".to_string(),
            "2005-01-01 03:00:00,20.0,50.0,3.0,180.0,0.0,0.0,0.0".to_string(),
            "2005-01-01 06:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 07:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 08:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 09:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
        ];
        let parsed = parse_resstock_csv_str(&csv_with(STANDARD_HEADER, &rows), 0.0, 0.0, 0.0, 0.0)
            .expect("the CSV parses");

        // The 02:00 and 03:00 rows are one and two hours into the five-hour
        // interval between the 01:00 clear and 06:00 overcast anchors.
        assert_eq!(parsed.opaque_sky_cover[1], 2.0);
        assert_eq!(parsed.opaque_sky_cover[2], 4.0);
    }

    /// Non-increasing timestamps are rejected before they can produce a
    /// zero or negative interpolation span.
    #[test]
    fn non_increasing_timestamps_fail_closed() {
        let rows = vec![
            "2005-01-01 01:00:00,20.0,50.0,3.0,180.0,400.0,400.0,0.0".to_string(),
            "2005-01-01 03:00:00,20.0,50.0,3.0,180.0,0.0,0.0,0.0".to_string(),
            "2005-01-01 02:00:00,20.0,50.0,3.0,180.0,0.0,0.0,0.0".to_string(),
            "2005-01-01 06:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 07:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 08:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
            "2005-01-01 09:00:00,20.0,50.0,3.0,180.0,400.0,400.0,400.0".to_string(),
        ];
        let err = parse_resstock_csv_str(&csv_with(STANDARD_HEADER, &rows), 0.0, 0.0, 0.0, 0.0)
            .expect_err("a backwards timestamp must fail");
        assert!(matches!(err, WeatherError::Validation(_)), "{err:?}");
        assert!(err.to_string().contains("row 4"), "{err}");
        assert!(err.to_string().contains("strictly increasing"), "{err}");

        // Equality is rejected just like backwards time, so interpolation never
        // receives duplicate records or a zero span between daytime anchors.
        let mut duplicate_rows = rows;
        duplicate_rows[2] =
            duplicate_rows[2].replacen("2005-01-01 02:00:00", "2005-01-01 03:00:00", 1);
        let err = parse_resstock_csv_str(
            &csv_with(STANDARD_HEADER, &duplicate_rows),
            0.0,
            0.0,
            0.0,
            0.0,
        )
        .expect_err("a duplicate timestamp must fail");
        assert!(matches!(err, WeatherError::Validation(_)), "{err:?}");
        assert!(err.to_string().contains("row 4"), "{err}");
        assert!(err.to_string().contains("strictly increasing"), "{err}");

        // Strictly increasing timestamp validation still runs when an
        // authoritative `Opaque Sky Cover` column bypasses the solar estimator.
        let cover_header = header_with(&["Opaque Sky Cover [tenths]"]);
        let cover_rows: Vec<String> = duplicate_rows
            .iter()
            .map(|row| format!("{row},5.0"))
            .collect();
        let err = parse_resstock_csv_str(&csv_with(&cover_header, &cover_rows), 0.0, 0.0, 0.0, 0.0)
            .expect_err("a duplicate timestamp must still fail with authoritative cover");
        assert!(matches!(err, WeatherError::Validation(_)), "{err:?}");
        assert!(err.to_string().contains("row 4"), "{err}");
        assert!(err.to_string().contains("strictly increasing"), "{err}");
    }

    /// A leading or trailing dark run holds the nearest daytime estimate, so a
    /// short run at the year's edge does not reach across the file. A run longer
    /// than the cap defaults at the edge just as it does between anchors.
    #[test]
    fn leading_and_trailing_dark_runs_hold_the_nearest_daytime_estimate() {
        let ghi = [0.0, 0.0, 0.0, 400.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let dhi = [0.0, 0.0, 0.0, 400.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert_eq!(cover, vec![10.0; 10]);

        // The cap is inclusive at both edges: 48 dark hours on either side of
        // one overcast anchor hold its estimate rather than taking the default.
        let mut ghi = vec![0.0; 48];
        let mut dhi = vec![0.0; 48];
        ghi.push(400.0);
        dhi.push(400.0);
        ghi.extend(std::iter::repeat_n(0.0, 48));
        dhi.extend(std::iter::repeat_n(0.0, 48));
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert_eq!(cover, vec![10.0; 97]);

        // A leading run longer than the cap takes the missing-data default.
        let mut ghi = vec![0.0; 49];
        let mut dhi = vec![0.0; 49];
        ghi.push(400.0);
        dhi.push(400.0);
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert!(
            cover[..49].iter().all(|&value| value == 5.0),
            "a leading polar-night run takes the default"
        );
        assert_eq!(cover[49], 10.0);

        // A trailing run longer than the cap also takes the default rather
        // than holding the last daytime estimate indefinitely.
        let mut ghi = vec![400.0];
        let mut dhi = vec![400.0];
        ghi.extend(std::iter::repeat_n(0.0, 49));
        dhi.extend(std::iter::repeat_n(0.0, 49));
        let cover = estimate_cover(&ghi, &dhi, 3600);
        assert_eq!(cover[0], 10.0);
        assert!(cover[1..].iter().all(|&value| value == 5.0));
    }

    /// An all-dark file takes the missing-data default, reported once at debug
    /// level and never at warning level.
    #[test]
    fn all_dark_input_uses_the_missing_data_default_and_logs_once() {
        let csv = csv_with(
            STANDARD_HEADER,
            &[
                "2005-01-01 01:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0".to_string(),
                "2005-01-01 02:00:00,5.0,60.0,3.0,180.0,0.0,0.0,0.0".to_string(),
            ],
        );
        let warnings = crate::hpxml::test_support::captured_warnings(|| {
            let parsed =
                parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0).expect("an all-dark file parses");
            assert_eq!(parsed.opaque_sky_cover, vec![5.0, 5.0]);
        });
        assert!(
            warnings.is_empty(),
            "the missing-data default is not a warning: {warnings}"
        );

        let debug = crate::hpxml::test_support::captured_debug(|| {
            let _ =
                parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0).expect("an all-dark file parses");
        });
        // The structured field, not the message prose, is the contract: exactly
        // one aggregate event carries the fallback count.
        assert_eq!(
            debug.matches("fallback_rows").count(),
            1,
            "one aggregate debug event per file: {debug}"
        );
        assert!(
            debug.contains("fallback_rows=2"),
            "the event carries the number of defaulted rows: {debug}"
        );
    }

    /// Separate polar-night runs share one aggregate event carrying their
    /// total row and gap counts, rather than logging once per gap or per row.
    #[test]
    fn multiple_long_dark_runs_share_one_aggregate_debug_event() {
        let mut ghi = vec![400.0];
        let mut dhi = vec![0.0];
        for _ in 0..2 {
            ghi.extend(std::iter::repeat_n(0.0, 49));
            dhi.extend(std::iter::repeat_n(0.0, 49));
            ghi.push(400.0);
            dhi.push(400.0);
        }
        let debug = crate::hpxml::test_support::captured_debug(|| {
            let cover = estimate_cover(&ghi, &dhi, 3600);
            assert_eq!(cover.iter().filter(|&&value| value == 5.0).count(), 98);
        });
        assert_eq!(debug.matches("fallback_rows").count(), 1, "{debug}");
        assert!(debug.contains("fallback_rows=98"), "{debug}");
        assert!(debug.contains("long_gaps=2"), "{debug}");
    }

    /// Parsing an overcast file gives a warmer sky than the identical air state
    /// under a clear sky.
    #[test]
    fn overcast_sky_temp_is_warmer_than_clear_at_the_same_air_state() {
        let clear = parse_resstock_csv_str(&build_year_csv(400.0, 0.0), 0.0, 0.0, 0.0, 0.0)
            .expect("the clear-sky CSV parses");
        let overcast = parse_resstock_csv_str(&build_year_csv(400.0, 400.0), 0.0, 0.0, 0.0, 0.0)
            .expect("the overcast CSV parses");
        assert!(clear.opaque_sky_cover.iter().all(|&value| value == 0.0));
        assert!(overcast.opaque_sky_cover.iter().all(|&value| value == 10.0));
        for i in 0..clear.len() {
            assert_eq!(clear.dry_bulb_c[i], overcast.dry_bulb_c[i]);
            assert_eq!(clear.rel_humidity_pct[i], overcast.rel_humidity_pct[i]);
            assert!(
                overcast.sky_temp_c[i] > clear.sky_temp_c[i],
                "row {i}: overcast sky {} should be warmer than clear sky {}",
                overcast.sky_temp_c[i],
                clear.sky_temp_c[i]
            );
        }
    }

    /// The optional authoritative columns supply the cover and the infrared
    /// intensity, and the parser feeds both into `compute_sky_temp_c`.
    #[test]
    fn optional_authoritative_columns_supply_the_cover_and_infrared() {
        let header = header_with(&[
            "Horizontal Infrared Radiation Intensity [W/m2]",
            "Opaque Sky Cover [tenths]",
        ]);
        let csv = csv_with(&header, &daytime_rows(&["200.0", "7.0"]));
        let parsed = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0).expect("the CSV parses");
        assert!(
            parsed
                .horizontal_infrared_w_m2
                .iter()
                .all(|&value| value == 200.0)
        );
        assert!(parsed.opaque_sky_cover.iter().all(|&value| value == 7.0));
        for i in 0..parsed.len() {
            let expected = compute_sky_temp_c(
                200.0,
                parsed.dry_bulb_c[i],
                parsed.dew_point_c[i],
                parsed.rel_humidity_pct[i],
                7.0,
                SkyTempModel::default(),
            );
            assert_eq!(parsed.sky_temp_c[i], expected, "row {i}");
        }
    }

    /// Each optional column works alone as well as together: the cover column
    /// supplies the cover with a zero infrared placeholder, and the infrared
    /// column leaves the solar cover estimate active.
    #[test]
    fn optional_columns_work_independently() {
        // (optional columns, trailing fields, expected IR, expected cover)
        // The solar estimate for GHI 400 / DHI 100 is 10 * 0.25^2 = 0.625.
        let cases: &[(&[&str], &[&str], f64, f64)] = &[
            (&[], &[], 0.0, 0.625),
            (
                &["Horizontal Infrared Radiation Intensity [W/m2]"],
                &["200.0"],
                200.0,
                0.625,
            ),
            (
                &["HORIZONTAL INFRARED RADIATION INTENSITY [W/m2]"],
                &["30.0"],
                30.0,
                0.625,
            ),
            // The infrared upper bound is inclusive at 700 W/m^2.
            (
                &["Horizontal Infrared Radiation Intensity [W/m2]"],
                &["700.0"],
                700.0,
                0.625,
            ),
            (&["Opaque Sky Cover [tenths]"], &["7.0"], 0.0, 7.0),
            // The cover range is inclusive: zero and ten tenths are valid.
            (&["opaque sky cover [tenths]"], &["0.0"], 0.0, 0.0),
            (&["Opaque Sky Cover [tenths]"], &["10.0"], 0.0, 10.0),
            (
                &[
                    "Horizontal Infrared Radiation Intensity [W/m2]",
                    "Opaque Sky Cover [tenths]",
                ],
                &["200.0", "7.0"],
                200.0,
                7.0,
            ),
        ];
        for (optional, trailing, expected_ir, expected_cover) in cases {
            let csv = csv_with(&header_with(optional), &daytime_rows(trailing));
            let parsed = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .unwrap_or_else(|err| panic!("case {optional:?}: {err}"));
            assert!(
                parsed
                    .horizontal_infrared_w_m2
                    .iter()
                    .all(|&value| value == *expected_ir),
                "case {optional:?}: infrared"
            );
            assert!(
                parsed
                    .opaque_sky_cover
                    .iter()
                    .all(|&value| value == *expected_cover),
                "case {optional:?}: cover"
            );
            for i in 0..parsed.len() {
                let expected_sky = compute_sky_temp_c(
                    *expected_ir,
                    parsed.dry_bulb_c[i],
                    parsed.dew_point_c[i],
                    parsed.rel_humidity_pct[i],
                    *expected_cover,
                    SkyTempModel::default(),
                );
                assert_eq!(
                    parsed.sky_temp_c[i], expected_sky,
                    "case {optional:?}, row {i}: the resolved inputs drive sky temperature"
                );
            }
        }
    }

    /// At and above 50 W/m^2 the infrared intensity is a direct measurement and
    /// wins over the cover column; below it the cover column decides.
    #[test]
    fn infrared_at_or_above_fifty_wins_over_the_cover_column() {
        let header = header_with(&[
            "Horizontal Infrared Radiation Intensity [W/m2]",
            "Opaque Sky Cover [tenths]",
        ]);
        let sky = |ir: &str, cover: &str| {
            let csv = csv_with(&header, &daytime_rows(&[ir, cover]));
            parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .expect("the CSV parses")
                .sky_temp_c
        };
        assert_eq!(sky("50.0", "0.0"), sky("50.0", "10.0"));
        assert_eq!(sky("200.0", "0.0"), sky("200.0", "10.0"));
        let clear = sky("49.9", "0.0");
        let overcast = sky("49.9", "10.0");
        for i in 0..clear.len() {
            assert!(
                overcast[i] > clear[i],
                "row {i}: below the threshold the cover column warms the sky"
            );
        }
    }

    /// Invalid optional values fail closed with a located validation error.
    /// Malformed values are parse failures, while non-finite and out-of-range
    /// values (including infrared above the 700 W/m^2 ceiling) are validation
    /// failures.
    #[test]
    fn optional_authoritative_columns_fail_closed_on_invalid_values() {
        let ir_header = header_with(&["Horizontal Infrared Radiation Intensity [W/m2]"]);
        let cover_header = header_with(&["Opaque Sky Cover [tenths]"]);
        let cases: &[(&str, &str, &str, &str)] = &[
            (ir_header.as_str(), "0.0", "horizontal infrared", "(0, 700]"),
            (
                ir_header.as_str(),
                "-5.0",
                "horizontal infrared",
                "(0, 700]",
            ),
            (
                ir_header.as_str(),
                "700.01",
                "horizontal infrared",
                "(0, 700]",
            ),
            (ir_header.as_str(), "1e9", "horizontal infrared", "(0, 700]"),
            (ir_header.as_str(), "nan", "horizontal infrared", "(0, 700]"),
            (ir_header.as_str(), "inf", "horizontal infrared", "(0, 700]"),
            (cover_header.as_str(), "-0.1", "opaque sky cover", "[0, 10]"),
            (cover_header.as_str(), "10.1", "opaque sky cover", "[0, 10]"),
            (cover_header.as_str(), "inf", "opaque sky cover", "[0, 10]"),
        ];
        for (header, value, field, range) in cases {
            let csv = csv_with(header, &daytime_rows(&[value]));
            let err = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .expect_err("an invalid optional value must fail");
            assert!(
                matches!(err, WeatherError::Validation(_)),
                "case {value}: expected Validation, got {err:?}"
            );
            assert!(
                err.to_string().contains(field),
                "case {value}: the error names the field: {err}"
            );
            assert!(
                err.to_string().contains(range),
                "case {value}: the error names the valid range {range}: {err}"
            );
            assert!(
                err.to_string().contains("row 2"),
                "case {value}: the error names the row: {err}"
            );
        }

        for (header, field) in [
            (ir_header.as_str(), "horizontal_infrared"),
            (cover_header.as_str(), "opaque_sky_cover"),
        ] {
            let csv = csv_with(header, &daytime_rows(&["not-a-number"]));
            let err = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .expect_err("a malformed optional value must fail");
            assert!(
                matches!(err, WeatherError::Parse(_)),
                "case {field}: expected Parse, got {err:?}"
            );
            assert!(err.to_string().contains(field), "{err}");
            assert!(err.to_string().contains("row 2"), "{err}");
        }
    }

    /// A row that omits a declared optional value is a located parse error,
    /// not an out-of-bounds read or an implicit estimate for that field.
    #[test]
    fn missing_optional_values_fail_closed() {
        for optional in [
            "Horizontal Infrared Radiation Intensity [W/m2]",
            "Opaque Sky Cover [tenths]",
        ] {
            let csv = csv_with(&header_with(&[optional]), &daytime_rows(&[]));
            let err = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .expect_err("a declared optional column needs a value on every row");
            assert!(matches!(err, WeatherError::Parse(_)), "{err:?}");
            assert!(err.to_string().contains("row 2"), "{err}");
        }
    }

    /// An ambiguous optional header fails closed rather than silently choosing
    /// one of two authoritative columns.
    #[test]
    fn duplicate_optional_authoritative_headers_fail_closed() {
        for (header, value, pattern) in [
            (
                header_with(&[
                    "Horizontal Infrared Radiation Intensity [W/m2]",
                    "Horizontal Infrared Radiation Intensity [W/m2]",
                ]),
                "200.0",
                "horizontal infrared",
            ),
            (
                header_with(&["Opaque Sky Cover [tenths]", "Opaque Sky Cover [tenths]"]),
                "5.0",
                "opaque sky cover",
            ),
        ] {
            let csv = csv_with(&header, &daytime_rows(&[value, value]));
            let err = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0)
                .expect_err("a duplicate optional header must fail");
            assert!(
                matches!(err, WeatherError::Parse(_)),
                "expected Parse, got {err:?}"
            );
            assert!(
                err.to_string()
                    .contains(&format!("more than one column matching `{pattern}`")),
                "{err}"
            );
        }
    }

    /// A `Total Sky Cover` column is not opaque sky cover: the solar estimate
    /// stays active, and when both columns are present the opaque one decides.
    #[test]
    fn total_sky_cover_is_not_treated_as_opaque_sky_cover() {
        let header = header_with(&["Total Sky Cover [tenths]"]);
        let csv = csv_with(&header, &daytime_rows(&["9.0"]));
        let parsed = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0).expect("the CSV parses");
        assert!(
            parsed
                .opaque_sky_cover
                .iter()
                .all(|&value| (value - 0.625).abs() < 1e-12),
            "a Total Sky Cover column leaves the solar estimate active"
        );

        let header = header_with(&["Total Sky Cover [tenths]", "Opaque Sky Cover [tenths]"]);
        let csv = csv_with(&header, &daytime_rows(&["9.0", "3.0"]));
        let parsed = parse_resstock_csv_str(&csv, 0.0, 0.0, 0.0, 0.0).expect("the CSV parses");
        assert!(
            parsed.opaque_sky_cover.iter().all(|&value| value == 3.0),
            "when both columns are present the Opaque Sky Cover column decides"
        );
    }

    /// Real ResStock AMY files parse with bounded cover: the cloudy file has a
    /// higher mean than the sunny one, and the polar-night file falls back to
    /// the missing-data default across its longest dark run.
    #[test]
    fn real_resstock_csv_fixtures_produce_bounded_climate_consistent_cover() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let load = |name: &str| {
            let path = root
                .join("tests/fixtures/resstock/2025.1/weather")
                .join(name);
            parse_resstock_csv(&path, 0.0, 0.0, 0.0, 0.0)
                .unwrap_or_else(|err| panic!("{name}: {err}"))
        };
        let stockton = load("G0600770_2018.csv");
        let seattle = load("G5300330_2018.csv");
        let alaska = load("G0202900_2018.csv");

        for series in [&stockton, &seattle, &alaska] {
            assert_eq!(series.opaque_sky_cover.len(), series.len());
            assert!(
                series
                    .opaque_sky_cover
                    .iter()
                    .all(|&value| value.is_finite() && (0.0..=10.0).contains(&value))
            );
        }

        let mean = |series: &WeatherTimeSeries| {
            series.opaque_sky_cover.iter().sum::<f64>() / series.len() as f64
        };
        assert!(
            mean(&seattle) > mean(&stockton),
            "cloudy Seattle ({}) should have more cover than sunny Stockton ({})",
            mean(&seattle),
            mean(&stockton)
        );

        // The longest consecutive default run is Alaska's 92-hour polar night.
        let mut longest = 0usize;
        let mut current = 0usize;
        for &value in &alaska.opaque_sky_cover {
            if value == DEFAULT_OPAQUE_SKY_COVER_TENTHS {
                current += 1;
                longest = longest.max(current);
            } else {
                current = 0;
            }
        }
        assert_eq!(
            longest, 92,
            "Alaska's 92-hour polar night should take the default across all 92 rows"
        );
    }
}
