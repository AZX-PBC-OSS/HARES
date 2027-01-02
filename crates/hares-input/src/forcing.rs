//! The surface-independent forcing shared across dwellings on one weather
//! file and time grid.
//!
//! The forcing is the set of per-step quantities that depend only on the
//! weather and the time grid: the humidity ratio, wet bulb and enthalpy
//! derived from the resampled weather row, the day of year, the solar
//! position, and the water mains temperature. Nothing in a row
//! depends on a dwelling's geometry, equipment or state, so one table
//! serves every dwelling built over the same weather on the same grid: a
//! fleet's homes on one weather file read one table instead of each
//! recomputing the forcing on every step.
//!
//! A [`ForcingKey`] identifies a grid: it holds plain values (never a
//! `DateTime<FixedOffset>`, whose `Eq` and `Hash` compare the UTC instant
//! alone), so two grids that share a start instant but resolve different
//! site UTC offsets hash differently. The weather content is not in the
//! key and needs no digest beside it: a table belongs to the weather it
//! was built from, and that identity is the parsed-weather handle the
//! table is cached on
//! ([`ParsedWeather::forcing_table`](crate::inputs::ParsedWeather::forcing_table)),
//! so a handle's drop releases its tables and a re-parse
//! of a changed file keys nothing stale.

use std::sync::Arc;

use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use hares_physics::psychrometrics::{
    humidity_ratio_from_tdp, moist_air_enthalpy, wet_bulb_from_humidity_ratio,
};
use hares_physics::solar::{SolarSiteGeometry, solar_position_precomputed};
use hares_physics::water_mains::{Hemisphere, water_mains_temperature_c_with_calibration};
use hares_types::HaresError;

use crate::cache::{BoundedSingleFlightCache, CacheConfig};
use crate::weather::{
    RecordLayout, ResampledWeather, WeatherAddressing, WeatherField, WeatherMeta,
};

/// Identifies one forcing table's time grid. Plain values only: the naive
/// local start (the wall clock the forcing reads), the resolved site UTC
/// offset in seconds, the horizon in steps, and the resolved site
/// coordinates as bit patterns. The daylight-saving rule is deliberately
/// absent: the forcing reads local standard time only, so two grids that
/// differ only in a DST rule share one table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ForcingKey {
    /// Step resolution in seconds.
    pub time_res_secs: u32,
    /// The start's local wall clock. The forcing reads the wall clock
    /// (the annual offset, the standard-time day of year) and the instant
    /// (the solar position converts to UTC), so the key carries both this
    /// and the offset.
    pub local_start: chrono::NaiveDateTime,
    /// The first-hour interpolation rule. It changes which records the
    /// run's first hour's steps read (hour 24 or hour 1 of the first
    /// day), so two grids differing only in the rule never share a table.
    pub first_hour_interpolation: crate::weather::FirstHour,
    /// The weather-year rule (typical or actual). It changes which
    /// records a step reads (the calendar-date addressing), so two grids
    /// differing only in the rule never share a table.
    pub weather_year: crate::weather::WeatherYear,
    /// The resolved site's UTC offset in seconds.
    pub utc_offset_secs: i32,
    /// The horizon in steps: the number of rows the table holds. The
    /// horizon rule sizes the table to every step index a run can read
    /// (warm-up replays the first day, so a warm-up run's horizon is its
    /// duration's steps and at least one day's).
    pub horizon_steps: u64,
    /// The resolved site latitude, as bit patterns so a NaN or a signed
    /// zero difference keys differently.
    pub latitude_bits: u64,
    pub longitude_bits: u64,
    pub elevation_bits: u64,
}

/// One step's surface-independent forcing: the values a step reads before
/// its per-surface irradiance loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ForcingRow {
    pub humidity_ratio: f64,
    pub wet_bulb_c: f64,
    pub enthalpy_j_kg: f64,
    /// The local standard-time day of year. Daylight saving never moves
    /// it: solar geometry, the Perez sky and the water-mains model read
    /// the sun's and the ground's own calendar.
    pub day_of_year: u32,
    /// The resampled weather row this step reads: the record the step's
    /// start resolves to under the file's calendar-date addressing and
    /// record layout. Stored once here so a step with a forcing hit reads
    /// its weather in O(1) instead of re-running the addressing, which is
    /// a hash lookup for an actual-year file and calendar arithmetic for a
    /// typical one. `u32` fills the padding hole beside `day_of_year`, so
    /// the row's size is unchanged.
    pub weather_row_idx: u32,
    pub solar_altitude_deg: f64,
    pub solar_azimuth_deg: f64,
    pub mains_temp_c: f64,
    /// The fixed-offset day of year, captured beside the civil one so a
    /// DST transition's discrepancy stays diagnosable.
    #[cfg(feature = "observe")]
    pub raw_day_of_year: u32,
    /// The UTC day of year, captured for the same diagnostics.
    #[cfg(feature = "observe")]
    pub utc_day_of_year: u32,
}

/// How many times this process computed the surface-independent forcing
/// (the humidity ratio, wet bulb, enthalpy, day of year, solar position and
/// mains temperature that depend only on the weather and the time grid).
/// One increment per successful eager forcing-table build or completed lazy
/// forcing block, or per step on the per-step path `FORCE_PER_STEP_FORCING`
/// selects. Constructing a lazy grid computes no rows and does not count.
/// The duplicate-computation counter the forcing tests read: dwellings over
/// one parsed-weather handle and time grid share each table or block rather
/// than recomputing it per dwelling.
pub static FORCING_COMPUTATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Unit tests that sample or advance the process-global forcing counters hold
/// this lock so plain threaded runners provide the isolation nextest gets
/// from running each test in its own process.
#[cfg(test)]
pub(crate) static FORCING_TEST_EXCLUSIVITY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The surface-independent forcing, one row per step index, built eagerly
/// in one pass and immutable afterwards. Shared as an `Arc`: every
/// dwelling on the grid reads the same table concurrently during stepping,
/// so the type is plain data (`Send + Sync`) and is never written after
/// construction.
#[derive(Debug, PartialEq)]
pub struct ForcingTable {
    rows: Vec<ForcingRow>,
}

impl Clone for ForcingTable {
    fn clone(&self) -> Self {
        Self::from_rows(self.rows.clone())
    }
}

impl Drop for ForcingTable {
    fn drop(&mut self) {
        FORCING_TABLES_LIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The process's live forcing tables: one increment per table built
/// ([`ForcingTable::from_rows`]), one decrement when its last owner drops
/// it. The leak probe the tests read: constructions that outgrow their
/// owners' lifetimes show up as a count that never falls.
pub static FORCING_TABLES_LIVE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl ForcingTable {
    /// Wraps the pass-built rows: one row per step index of the horizon,
    /// in step order. The builder is the forcing step's own computation
    /// run once, so the rows are immutable here and afterwards.
    #[must_use]
    pub fn from_rows(rows: Vec<ForcingRow>) -> Self {
        FORCING_TABLES_LIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { rows }
    }

    /// The table's own size in bytes: the row payload. The measurement log
    /// records this per resolution and horizon.
    #[must_use]
    pub fn size_bytes(&self) -> usize {
        self.rows.len() * std::mem::size_of::<ForcingRow>()
    }

    /// A conservative estimate of every byte this table retains: its struct
    /// and the rows' allocated capacity. Arithmetic saturates at
    /// `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, mul};
        add(
            std::mem::size_of::<Self>(),
            mul(self.rows.capacity(), std::mem::size_of::<ForcingRow>()),
        )
    }

    /// The number of rows (one per step index of the horizon).
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The row for one step index.
    ///
    /// # Panics
    ///
    /// Panics when `step_index` is at or past the table's horizon: a run's
    /// step indices never reach past the horizon the table was sized to.
    #[must_use]
    pub fn row(&self, step_index: usize) -> &ForcingRow {
        &self.rows[step_index]
    }

    /// The row for one step index, when the index is inside the horizon.
    #[must_use]
    pub fn get_row(&self, step_index: usize) -> Option<&ForcingRow> {
        self.rows.get(step_index)
    }
}

/// The bounded lazy forcing block size in rows: four blocks of at most this
/// many rows are retained on one lazy grid.
pub const FORCING_BLOCK_ROWS: usize = 900;

/// How many lazy forcing blocks stay strongly retained on one grid.
pub const FORCING_BLOCK_CAPACITY: usize = 4;

/// The eager forcing table's size limit: 32 MiB. A grid whose full horizon
/// would exceed it uses lazy blocks instead.
pub const FORCING_EAGER_LIMIT_BYTES: usize = 32 * 1024 * 1024;

/// The checked estimate of a full-horizon forcing table.
#[must_use]
pub fn estimated_forcing_table_bytes(horizon_steps: u64) -> Option<usize> {
    usize::try_from(horizon_steps)
        .ok()?
        .checked_mul(std::mem::size_of::<ForcingRow>())
}

/// One forcing grid's construction inputs shared by the eager table builder
/// and the lazy block builder.
#[derive(Clone)]
pub struct ForcingGridSpec {
    pub weather: Arc<ResampledWeather>,
    pub weather_meta: WeatherMeta,
    pub addressing: WeatherAddressing,
    pub layout: RecordLayout,
    pub step_secs: u32,
    pub start_time: DateTime<FixedOffset>,
    pub skip_feb29: bool,
    pub feb29_midnights: Vec<DateTime<FixedOffset>>,
    pub horizon_steps: u64,
    pub mains_t_annual_avg_c: f64,
    pub mains_dt_annual_range_c: f64,
    pub site_pressure_override_kpa: Option<f64>,
}

impl ForcingGridSpec {
    /// The mapped local-standard time of one step index, with skipped Feb 29
    /// days inserted.
    fn time_at(&self, step_index: u64) -> DateTime<FixedOffset> {
        let linear = self.start_time
            + chrono::Duration::seconds(
                i64::from(self.step_secs)
                    .saturating_mul(i64::try_from(step_index).unwrap_or(i64::MAX)),
            );
        if !self.skip_feb29 {
            return linear;
        }
        let skipped = self
            .feb29_midnights
            .partition_point(|midnight| *midnight <= linear);
        linear + chrono::Duration::days(skipped as i64)
    }

    /// The weather row index a step at `now` reads.
    fn weather_index(
        &self,
        now: DateTime<FixedOffset>,
        cached: &mut Option<((chrono::NaiveDate, u32), usize)>,
    ) -> Result<usize, HaresError> {
        let record_key = (
            now.date_naive(),
            now.num_seconds_from_midnight() / self.weather_meta.source_step_secs.max(1),
        );
        let record = match cached {
            Some((cached_key, record)) if *cached_key == record_key => *record,
            _ => {
                let record = self
                    .addressing
                    .record_at(now.naive_local())
                    .map_err(|err| HaresError::Io(format!("weather read failed: {err}")))?;
                *cached = Some((record_key, record));
                record
            }
        };
        let secs_in_hour = (now.minute() * 60 + now.second()) as usize;
        Ok(self
            .layout
            .row_for_record(record, secs_in_hour, self.step_secs))
    }
}

/// The one canonical forcing-row computation shared by the eager table
/// builder and the lazy block builder.
#[allow(clippy::too_many_arguments)]
fn build_forcing_row(
    spec: &ForcingGridSpec,
    solar_geometry: &SolarSiteGeometry,
    mains_hemisphere: Hemisphere,
    now: DateTime<FixedOffset>,
    weather_idx: usize,
    cached_mains: &mut Option<(u32, f64)>,
) -> Result<ForcingRow, HaresError> {
    let weather_row_idx = u32::try_from(weather_idx).map_err(|_| {
        HaresError::InvalidState(format!(
            "the weather row index {weather_idx} exceeds the u32 range the forcing row stores"
        ))
    })?;
    let outdoor_temp_c = spec.weather.get(WeatherField::DryBulbC, weather_idx);
    let dew_point_c = spec.weather.get(WeatherField::DewPointC, weather_idx);
    let pressure_kpa = spec
        .site_pressure_override_kpa
        .unwrap_or_else(|| spec.weather.get(WeatherField::PressureKpa, weather_idx));
    let pressure_pa = pressure_kpa * 1000.0;
    let outdoor_humidity_ratio = humidity_ratio_from_tdp(dew_point_c, pressure_pa);
    let outdoor_wet_bulb_c =
        wet_bulb_from_humidity_ratio(outdoor_temp_c, outdoor_humidity_ratio, pressure_pa);
    let outdoor_enthalpy_j_kg = moist_air_enthalpy(outdoor_temp_c, outdoor_humidity_ratio);
    let day_of_year = now.ordinal();
    let pos = solar_position_precomputed(solar_geometry, now, day_of_year);
    let mains_temp_c = match cached_mains {
        Some((cached_day, cached_temp)) if *cached_day == day_of_year => *cached_temp,
        _ => {
            let (temp_c, in_calibration_range) = water_mains_temperature_c_with_calibration(
                spec.mains_t_annual_avg_c,
                spec.mains_dt_annual_range_c,
                u16::try_from(day_of_year).unwrap_or(366),
                mains_hemisphere,
            )?;
            if in_calibration_range {
                *cached_mains = Some((day_of_year, temp_c));
            }
            temp_c
        }
    };
    Ok(ForcingRow {
        humidity_ratio: outdoor_humidity_ratio,
        wet_bulb_c: outdoor_wet_bulb_c,
        enthalpy_j_kg: outdoor_enthalpy_j_kg,
        day_of_year,
        weather_row_idx,
        solar_altitude_deg: pos.altitude_deg,
        solar_azimuth_deg: pos.azimuth_deg,
        mains_temp_c,
        #[cfg(feature = "observe")]
        raw_day_of_year: now.ordinal(),
        #[cfg(feature = "observe")]
        utc_day_of_year: now.to_utc().ordinal(),
    })
}

fn mains_hemisphere(weather_meta: &WeatherMeta) -> Hemisphere {
    if weather_meta.latitude < 0.0 {
        Hemisphere::Southern
    } else {
        Hemisphere::Northern
    }
}

/// Builds the eager surface-independent forcing for one grid in one pass.
///
/// # Errors
///
/// [`HaresError`] when a step's record is missing or the mains temperature
/// cannot be evaluated.
pub fn build_forcing_table(spec: &ForcingGridSpec) -> Result<ForcingTable, HaresError> {
    let solar_geometry =
        SolarSiteGeometry::new(spec.weather_meta.latitude, spec.weather_meta.longitude);
    let hemisphere = mains_hemisphere(&spec.weather_meta);
    let capacity = usize::try_from(spec.horizon_steps).map_err(|_| {
        HaresError::InvalidState(format!(
            "the forcing horizon {} exceeds the addressable range on this target",
            spec.horizon_steps
        ))
    })?;
    let mut cached_record: Option<((chrono::NaiveDate, u32), usize)> = None;
    let mut cached_mains: Option<(u32, f64)> = None;
    let mut rows: Vec<ForcingRow> = Vec::with_capacity(capacity);
    for step_index in 0..spec.horizon_steps {
        let now = spec.time_at(step_index);
        let weather_idx = spec.weather_index(now, &mut cached_record)?;
        rows.push(build_forcing_row(
            spec,
            &solar_geometry,
            hemisphere,
            now,
            weather_idx,
            &mut cached_mains,
        )?);
    }
    Ok(ForcingTable::from_rows(rows))
}

/// The bounded lazy forcing grid: blocks of at most [`FORCING_BLOCK_ROWS`]
/// rows are built on demand and shared, with at most
/// [`FORCING_BLOCK_CAPACITY`] blocks retained strongly.
pub struct LazyForcingBlocks {
    spec: ForcingGridSpec,
    solar_geometry: SolarSiteGeometry,
    hemisphere: Hemisphere,
    blocks: BoundedSingleFlightCache<usize, Vec<ForcingRow>>,
    /// Identity a caller's last-block memo checks before reusing a row block.
    cache_identity: Arc<()>,
}

impl std::fmt::Debug for LazyForcingBlocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyForcingBlocks")
            .field("horizon_steps", &self.spec.horizon_steps)
            .field("block_rows", &FORCING_BLOCK_ROWS)
            .field("block_capacity", &FORCING_BLOCK_CAPACITY)
            .finish()
    }
}

impl LazyForcingBlocks {
    /// Creates a lazy forcing grid over `spec`.
    #[must_use]
    pub fn new(spec: ForcingGridSpec) -> Self {
        let solar_geometry =
            SolarSiteGeometry::new(spec.weather_meta.latitude, spec.weather_meta.longitude);
        let hemisphere = mains_hemisphere(&spec.weather_meta);
        let blocks = BoundedSingleFlightCache::new(
            CacheConfig {
                max_entries: FORCING_BLOCK_CAPACITY,
                max_bytes: None,
                prune_interval: 64,
            },
            |rows: &Vec<ForcingRow>| rows.len() * std::mem::size_of::<ForcingRow>(),
        );
        Self {
            spec,
            solar_geometry,
            hemisphere,
            blocks,
            cache_identity: Arc::new(()),
        }
    }

    /// The horizon in steps this grid serves.
    #[must_use]
    pub fn horizon_steps(&self) -> u64 {
        self.spec.horizon_steps
    }

    /// The retained block capacity in rows, for memory reporting.
    #[must_use]
    pub fn max_retained_rows(&self) -> usize {
        FORCING_BLOCK_CAPACITY * FORCING_BLOCK_ROWS
    }

    /// A conservative estimate of every byte this lazy grid retains: its
    /// struct, the shared resampled weather it pins, its metadata, and its
    /// maximum retained block rows. Arithmetic saturates at `usize::MAX`.
    #[must_use]
    pub fn estimated_memory_bytes(&self) -> usize {
        use crate::memory::{add, mul, vec_bytes};
        let mut bytes = std::mem::size_of::<Self>();
        bytes = add(bytes, self.spec.weather.estimated_memory_bytes());
        bytes = add(bytes, self.spec.weather_meta.estimated_heap_bytes());
        bytes = add(bytes, vec_bytes(&self.spec.feb29_midnights));
        bytes = add(bytes, self.spec.addressing.estimated_heap_bytes());
        bytes = add(
            bytes,
            mul(self.max_retained_rows(), std::mem::size_of::<ForcingRow>()),
        );
        bytes
    }

    /// The resampled weather this grid pins, for pointer-deduplicated fleet
    /// accounting.
    #[doc(hidden)]
    #[must_use]
    pub fn weather(&self) -> &Arc<ResampledWeather> {
        &self.spec.weather
    }

    /// The lazy forcing grid's own retained bytes without its pinned
    /// resampled weather, which fleet accounting charges by `Arc` identity.
    #[doc(hidden)]
    #[must_use]
    pub fn estimated_memory_bytes_excluding_weather(&self) -> usize {
        let full = self.estimated_memory_bytes();
        if full == usize::MAX {
            return usize::MAX;
        }
        full.saturating_sub(self.spec.weather.estimated_memory_bytes())
    }

    fn block(&self, block_index: usize) -> Result<Arc<Vec<ForcingRow>>, HaresError> {
        let start = block_index * FORCING_BLOCK_ROWS;
        let end = start
            .saturating_add(FORCING_BLOCK_ROWS)
            .min(usize::try_from(self.spec.horizon_steps).unwrap_or(usize::MAX));
        self.blocks.get_or_build(&block_index, || {
            let mut rows = Vec::with_capacity(end.saturating_sub(start));
            let mut cached_record: Option<((chrono::NaiveDate, u32), usize)> = None;
            let mut cached_mains: Option<(u32, f64)> = None;
            for step_index in start..end {
                let now = self.spec.time_at(step_index as u64);
                let weather_idx = self.spec.weather_index(now, &mut cached_record)?;
                rows.push(build_forcing_row(
                    &self.spec,
                    &self.solar_geometry,
                    self.hemisphere,
                    now,
                    weather_idx,
                    &mut cached_mains,
                )?);
            }
            FORCING_COMPUTATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(rows)
        })
    }

    /// The block index and offset of `step_index`, validating the horizon
    /// and target addressability.
    fn locate(&self, step_index: u64) -> Result<(usize, usize), HaresError> {
        if step_index >= self.spec.horizon_steps {
            return Err(HaresError::InvalidState(format!(
                "the forcing step index {step_index} is past the grid's {}-step horizon",
                self.spec.horizon_steps
            )));
        }
        let row = usize::try_from(step_index).map_err(|_| {
            HaresError::InvalidState(format!(
                "the forcing step index {step_index} exceeds this target"
            ))
        })?;
        Ok((row / FORCING_BLOCK_ROWS, row % FORCING_BLOCK_ROWS))
    }

    fn row_from_block(
        block: &[ForcingRow],
        offset: usize,
        step_index: u64,
    ) -> Result<ForcingRow, HaresError> {
        block.get(offset).copied().ok_or_else(|| {
            HaresError::InvalidState(format!(
                "the forcing block for step {step_index} is shorter than the requested row"
            ))
        })
    }

    /// The forcing row for one step index.
    ///
    /// # Errors
    ///
    /// [`HaresError`] when `step_index` is outside the grid's horizon or
    /// cannot be addressed on this target, or when the block build fails (a
    /// missing actual-year record, or an uncomputable mains temperature).
    pub fn row_at(&self, step_index: u64) -> Result<ForcingRow, HaresError> {
        let (block_index, offset) = self.locate(step_index)?;
        let block = self.block(block_index)?;
        Self::row_from_block(&block, offset, step_index)
    }

    /// The forcing row for one step index, with the caller's last-block
    /// memo: the shared block cache is consulted only when the block or grid
    /// changes, so intra-block steps on one grid skip its lookup, mutex, and
    /// LRU promotion entirely.
    ///
    /// # Errors
    ///
    /// The same causes [`Self::row_at`] carries.
    pub fn row_at_cached(
        &self,
        step_index: u64,
        cache: &mut ForcingBlockCache,
    ) -> Result<ForcingRow, HaresError> {
        let (block_index, offset) = self.locate(step_index)?;
        if let Some((cached_index, block, identity)) = &cache.last
            && *cached_index == block_index
            && Arc::ptr_eq(identity, &self.cache_identity)
        {
            return Self::row_from_block(block, offset, step_index);
        }
        let block = self.block(block_index)?;
        let row = Self::row_from_block(&block, offset, step_index)?;
        cache.last = Some((block_index, block, Arc::clone(&self.cache_identity)));
        Ok(row)
    }
}

/// The per-evaluator last-block memo for [`LazyForcingBlocks::row_at_cached`].
/// The grid's identity is checked beside the block index, so reuse with
/// another grid rebuilds instead of returning the previous grid's rows.
#[derive(Debug, Default, Clone)]
pub struct ForcingBlockCache {
    last: Option<(usize, Arc<Vec<ForcingRow>>, Arc<()>)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::weather::{
        DataPeriod, FirstHour, PressureSource, StampConvention, WeatherDstDates, WeatherTimeSeries,
        WeatherYear,
    };
    use chrono::Datelike;

    fn hourly_weather_series(rows: usize, dated: bool) -> WeatherTimeSeries {
        let stamps = if dated {
            (0..rows)
                .map(|index| {
                    let date = chrono::NaiveDate::from_ymd_opt(2023, 1, 1)
                        .expect("valid year start")
                        + chrono::Duration::days((index / 24) as i64);
                    crate::weather::RecordStamp {
                        year: date.year(),
                        month: date.month() as u8,
                        day: date.day() as u8,
                        hour: (index % 24 + 1) as u8,
                        minute: 0,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        WeatherTimeSeries {
            meta: WeatherMeta {
                location: "test".to_string(),
                latitude: 40.0,
                longitude: -105.0,
                timezone_offset_h: 0.0,
                elevation_m: 1600.0,
                wf_allows_leap_years: true,
                source_step_secs: 3600,
                record_label: crate::weather::RecordLabel::IntervalEnd,
                stamp_convention: StampConvention::Standard,
                data_period: DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: PressureSource::Explicit,
                timezone_source: crate::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps,
            dry_bulb_c: vec![20.0; rows],
            dew_point_c: vec![10.0; rows],
            rel_humidity_pct: vec![50.0; rows],
            pressure_kpa: vec![101.325; rows],
            ghi_w_m2: vec![0.0; rows],
            dni_w_m2: vec![0.0; rows],
            dhi_w_m2: vec![0.0; rows],
            wind_speed_m_s: vec![2.0; rows],
            wind_dir_deg: vec![180.0; rows],
            opaque_sky_cover: vec![0.0; rows],
            horizontal_infrared_w_m2: vec![300.0; rows],
            sky_temp_c: vec![0.0; rows],
            ground_temp_c: vec![10.0; rows],
            liquid_precip_m: vec![0.0; rows],
            surface_albedo: None,
        }
    }

    /// The row's size is part of the memory contract: `weather_row_idx`
    /// fills the padding hole beside `day_of_year`, so the row is 56 bytes
    /// in a default build and 64 bytes with the `observe` diagnostics.
    #[test]
    fn forcing_row_size_is_unchanged_by_the_weather_row_index() {
        #[cfg(not(feature = "observe"))]
        assert_eq!(std::mem::size_of::<ForcingRow>(), 56);
        #[cfg(feature = "observe")]
        assert_eq!(std::mem::size_of::<ForcingRow>(), 64);
    }

    /// A cached forcing read matches the stateless read bitwise across a
    /// block transition, and intra-block steps build the shared block once
    /// while a transition to another block builds only that block.
    #[test]
    fn cached_forcing_row_matches_uncached_and_reuses_blocks() {
        let _counter_guard = FORCING_TEST_EXCLUSIVITY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00")
            .expect("a valid RFC 3339 start");
        let series = hourly_weather_series(365 * 24, false);
        let weather_meta = series.meta.clone();
        let source = Arc::new(series);
        let addressing = WeatherAddressing::new(&source, WeatherYear::Typical)
            .expect("the complete-year metadata addresses");
        let weather = Arc::new(
            ResampledWeather::resample(
                Arc::clone(&source),
                3600,
                FirstHour::Hour24,
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the same-step grid resolves"),
        );
        let spec = ForcingGridSpec {
            weather,
            weather_meta,
            addressing,
            layout: RecordLayout::new(3600, 3600).expect("a direct layout"),
            step_secs: 3600,
            start_time: start,
            skip_feb29: false,
            feb29_midnights: Vec::new(),
            horizon_steps: 1000,
            mains_t_annual_avg_c: 10.0,
            mains_dt_annual_range_c: 10.0,
            site_pressure_override_kpa: None,
        };
        let base_lazy_estimate = LazyForcingBlocks::new(spec.clone()).estimated_memory_bytes();
        let mut larger_spec = spec.clone();
        larger_spec.feb29_midnights.push(start);
        let larger_lazy_estimate = LazyForcingBlocks::new(larger_spec).estimated_memory_bytes();
        assert!(base_lazy_estimate > 0);
        assert!(larger_lazy_estimate > base_lazy_estimate);
        let lazy = LazyForcingBlocks::new(spec);
        let before = FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed);
        let mut cache = ForcingBlockCache::default();
        for step in 0..5u64 {
            let cached = lazy.row_at_cached(step, &mut cache).expect("cached row");
            let uncached = lazy.row_at(step).expect("stateless row");
            assert_eq!(cached.day_of_year, uncached.day_of_year);
            assert_eq!(cached.weather_row_idx, uncached.weather_row_idx);
            for (name, actual, expected) in [
                (
                    "humidity_ratio",
                    cached.humidity_ratio,
                    uncached.humidity_ratio,
                ),
                ("wet_bulb_c", cached.wet_bulb_c, uncached.wet_bulb_c),
                (
                    "enthalpy_j_kg",
                    cached.enthalpy_j_kg,
                    uncached.enthalpy_j_kg,
                ),
                (
                    "solar_altitude_deg",
                    cached.solar_altitude_deg,
                    uncached.solar_altitude_deg,
                ),
                (
                    "solar_azimuth_deg",
                    cached.solar_azimuth_deg,
                    uncached.solar_azimuth_deg,
                ),
                ("mains_temp_c", cached.mains_temp_c, uncached.mains_temp_c),
            ] {
                assert_eq!(actual.to_bits(), expected.to_bits(), "step {step}: {name}");
            }
        }
        assert_eq!(
            FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed) - before,
            1,
            "intra-block cached steps build the first block once"
        );
        let step = 900u64;
        let cached = lazy
            .row_at_cached(step, &mut cache)
            .expect("next block row");
        let uncached = lazy.row_at(step).expect("stateless next block row");
        assert_eq!(
            cached.humidity_ratio.to_bits(),
            uncached.humidity_ratio.to_bits()
        );
        assert_eq!(
            FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed) - before,
            2,
            "crossing into the next block builds only that block"
        );
        // Returning to the first block hits the shared cache without
        // recomputing.
        cache = ForcingBlockCache::default();
        let _ = lazy
            .row_at_cached(10, &mut cache)
            .expect("cached first block");
        assert_eq!(
            FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed) - before,
            2,
            "an evicted memo entry reuses the shared block without recomputation"
        );

        // The same memo may be reused with another forcing grid without
        // carrying the first grid's rows across the call.
        let other = LazyForcingBlocks::new(ForcingGridSpec {
            mains_t_annual_avg_c: 30.0,
            ..lazy.spec.clone()
        });
        let cached = other.row_at_cached(10, &mut cache).expect("other grid row");
        let expected = other.row_at(10).expect("stateless other grid row");
        assert_eq!(
            cached.mains_temp_c.to_bits(),
            expected.mains_temp_c.to_bits(),
            "a memo from another forcing grid must not supply this grid's rows"
        );
        assert_ne!(
            cached.mains_temp_c.to_bits(),
            lazy.row_at(10)
                .expect("first grid row")
                .mains_temp_c
                .to_bits(),
            "the two grids' climates must make this check discriminating"
        );
    }

    /// A step past the grid's horizon is rejected before any block is built,
    /// cached, or counted as a forcing computation.
    #[test]
    fn lazy_forcing_rejects_steps_past_the_horizon() {
        let _counter_guard = FORCING_TEST_EXCLUSIVITY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00")
            .expect("a valid RFC 3339 start");
        let series = hourly_weather_series(24, false);
        let weather_meta = series.meta.clone();
        let source = Arc::new(series);
        let addressing = WeatherAddressing::new(&source, WeatherYear::Typical)
            .expect("the complete-year metadata addresses");
        let weather = Arc::new(
            ResampledWeather::resample(
                Arc::clone(&source),
                3600,
                FirstHour::Hour24,
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the same-step grid resolves"),
        );
        let lazy = LazyForcingBlocks::new(ForcingGridSpec {
            weather,
            weather_meta,
            addressing,
            layout: RecordLayout::new(3600, 3600).expect("a direct layout"),
            step_secs: 3600,
            start_time: start,
            skip_feb29: false,
            feb29_midnights: Vec::new(),
            horizon_steps: 24,
            mains_t_annual_avg_c: 10.0,
            mains_dt_annual_range_c: 10.0,
            site_pressure_override_kpa: None,
        });
        let before = FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed);
        for step in [24u64, u64::MAX] {
            let error = lazy
                .row_at(step)
                .expect_err("a step past the horizon is rejected");
            assert!(
                error.to_string().contains("horizon"),
                "the error names the horizon: {error}"
            );
        }
        assert_eq!(
            FORCING_COMPUTATIONS.load(std::sync::atomic::Ordering::Relaxed),
            before,
            "a rejected step builds no block and counts no computation"
        );
    }

    #[test]
    fn lazy_forcing_estimator_counts_actual_year_addressing() {
        let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00+00:00")
            .expect("a valid RFC 3339 start");
        let rows = 365 * 24;
        let series = hourly_weather_series(rows, true);
        let weather_meta = series.meta.clone();
        let source = Arc::new(series);
        let addressing = WeatherAddressing::new(&source, WeatherYear::Typical)
            .expect("the complete-year metadata addresses");
        let weather = Arc::new(
            ResampledWeather::resample(
                Arc::clone(&source),
                3600,
                FirstHour::Hour24,
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the same-step grid resolves"),
        );
        let spec = ForcingGridSpec {
            weather,
            weather_meta,
            addressing,
            layout: RecordLayout::new(3600, 3600).expect("a direct layout"),
            step_secs: 3600,
            start_time: start,
            skip_feb29: false,
            feb29_midnights: Vec::new(),
            horizon_steps: rows as u64,
            mains_t_annual_avg_c: 10.0,
            mains_dt_annual_range_c: 10.0,
            site_pressure_override_kpa: None,
        };
        let typical = LazyForcingBlocks::new(spec.clone()).estimated_memory_bytes();
        let mut actual_spec = spec;
        actual_spec.addressing = WeatherAddressing::new(&source, WeatherYear::Actual)
            .expect("dated records support actual-year addressing");
        let actual = LazyForcingBlocks::new(actual_spec).estimated_memory_bytes();
        let minimum_index_payload =
            rows * (std::mem::size_of::<(chrono::NaiveDate, u32)>() + std::mem::size_of::<usize>());

        assert!(
            actual >= typical + minimum_index_payload,
            "actual-year addressing must count its retained record index"
        );
    }

    fn forcing_row() -> ForcingRow {
        ForcingRow {
            humidity_ratio: 0.008,
            wet_bulb_c: 8.0,
            enthalpy_j_kg: 25_000.0,
            day_of_year: 1,
            weather_row_idx: 0,
            solar_altitude_deg: 0.0,
            solar_azimuth_deg: 0.0,
            mains_temp_c: 10.0,
            #[cfg(feature = "observe")]
            raw_day_of_year: 1,
            #[cfg(feature = "observe")]
            utc_day_of_year: 1,
        }
    }

    #[test]
    fn forcing_table_estimator_is_positive_and_monotonic() {
        let empty = ForcingTable::from_rows(Vec::new());
        let one = ForcingTable::from_rows(vec![forcing_row()]);
        let two = ForcingTable::from_rows(vec![forcing_row(), forcing_row()]);
        assert!(empty.estimated_memory_bytes() > 0);
        assert!(one.estimated_memory_bytes() > empty.estimated_memory_bytes());
        assert!(two.estimated_memory_bytes() > one.estimated_memory_bytes());
    }
}
