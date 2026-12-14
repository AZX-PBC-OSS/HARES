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
/// One increment per successful forcing-table build (a retained table serves
/// every dwelling on its grid), or per step on the per-step path
/// `FORCE_PER_STEP_FORCING` selects. The duplicate-computation counter the
/// forcing tests read: dwellings over one parsed-weather handle and time grid
/// must move it by one construction in total while the table remains live,
/// not one step each.
pub static FORCING_COMPUTATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
