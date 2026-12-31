//! Outdoor environment state (weather, grid signals).

use std::sync::Arc;
use std::time::Duration as StdDuration;

#[cfg(test)]
use chrono::Duration;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDateTime, Timelike};
use hares_input::forcing::{
    FORCING_EAGER_LIMIT_BYTES, ForcingGridSpec, ForcingKey, ForcingRow, ForcingTable,
    LazyForcingBlocks, build_forcing_table, estimated_forcing_table_bytes,
};
use hares_input::hpxml::building::{Boundary, BoundaryType};
use hares_input::schedule::ScheduleError;
use hares_input::weather::WeatherError;
use hares_input::{
    Building, GridServiceConfig, ParsedWeather, PressureSource, RecordLayout, ResampledWeather,
    ResolvedWeatherTick, ScheduleTimeSeries, ScheduleTimestampOrigin, SiteLocation, SkyTempModel,
    WeatherAddressing, WeatherField, WeatherInput, WeatherMeta, WeatherTick, WeatherTimeSeries,
};
use hares_output::DEFAULT_SETPOINT_DEADBAND_C;
use hares_physics::{
    constants::{COOLING_DISABLED_SETPOINT_C, HEATING_DISABLED_SETPOINT_C},
    psychrometrics::{humidity_ratio_from_tdp, moist_air_enthalpy, wet_bulb_from_humidity_ratio},
    solar::{
        OMNI_AZIMUTH_SAMPLES, OverhangGeometry, PerezStepSky, PrecomputedOrientation, RawPoa,
        SkyIrradiance, SolarPosition, extraterrestrial_irradiance, solar_position,
    },
    water_mains::{Hemisphere, water_mains_temperature_c},
};

#[cfg(feature = "observe")]
use hares_physics::water_mains::water_mains_raw_fahrenheit;
use hares_types::{
    AmbientLocation, AmbientOtherSpaceTemps, EnvironmentState, GridState, HaresError,
    SurfaceIrradiance, UnavailablePeriodState, WeatherState, ZoneId, ZoneState,
};
use rand::RngExt;
use rand_chacha::ChaCha8Rng;
use thiserror::Error;

use crate::SimClock;
use crate::ambient_air::{MoistAir, scheduled_space_air};
use crate::clock::DstRule;

#[cfg(test)]
#[path = "../../../tests/support/tracing_capture.rs"]
pub(crate) mod tracing_capture;

/// How many times this process computed the surface-independent forcing
/// (the humidity ratio, wet bulb, enthalpy, day of year, solar position and
/// mains temperature that depend only on the weather and the time grid):
/// [`hares_input::forcing::FORCING_COMPUTATIONS`], re-exported where the
/// forcing tests read it. One increment per successful eager forcing-table
/// build or completed lazy forcing block, or per step on the per-step path
/// [`FORCE_PER_STEP_FORCING`] selects. Lazy grid construction computes no
/// rows and does not count. Dwellings over one handle and time grid share
/// each table or block rather than recomputing it per dwelling.
pub use hares_input::forcing::FORCING_COMPUTATIONS;

/// The surface-independent forcing's accumulated computation time,
/// compiled in only with the `profiling` feature (an `Instant::now()` pair
/// per step would otherwise cost the hot path). The share measurements
/// read it: the forcing's nanos against the run's wall.
pub static FORCING_NANOS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// When true, every `EnvironmentManager` constructed afterwards computes
/// the forcing per step instead of reading a shared table. The forcing
/// differential tests and the paired perf measurements set it: the per-step
/// path is the pre-table computation, so one binary can run both sides of
/// the comparison. Tests run in separate processes under nextest, so the
/// flag's process scope races nothing.
pub static FORCE_PER_STEP_FORCING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// One step's weather: the channels `update_in_place` writes into the
/// state's weather and the forcing derivations the step's readers use.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepWeather {
    pub outdoor_temp_c: f64,
    pub outdoor_humidity_ratio: f64,
    pub outdoor_wet_bulb_c: f64,
    pub outdoor_enthalpy_j_kg: f64,
    pub wind_speed_m_s: f64,
    pub wind_dir_deg: f64,
    pub ground_temp_c: f64,
    pub sky_temp_c: f64,
    pub pressure_kpa: f64,
    pub ghi_w_m2: f64,
    pub dni_w_m2: f64,
    pub dhi_w_m2: f64,
    pub rainfall_m: f64,
    pub ground_albedo: f64,
    pub mains_temp_c: f64,
    pub ground_t_mean_c: f64,
    pub ground_t_amplitude_c: f64,
    pub ground_phase_day: f64,
    pub day_of_year: u32,
    pub solar_position: SolarPosition,
    /// The observe capture: the raw (fixed-offset) day of year, the UTC
    /// day of year and the raw (pre-clamp) mains temperature in °F, the
    /// forcing row's diagnostics the observer reads.
    #[cfg(feature = "observe")]
    pub raw_day_of_year: u32,
    #[cfg(feature = "observe")]
    pub utc_day_of_year: u32,
    #[cfg(feature = "observe")]
    pub raw_mains_temp_f: f64,
}

/// The weather evaluation for one time grid: the resampled file series and
/// its forcing storage, or the file-free external site's climate constants.
#[derive(Clone)]
pub(crate) struct StepWeatherEvaluator {
    weather_meta: WeatherMeta,
    step_secs: u32,
    start_time: DateTime<FixedOffset>,
    skip_feb29: bool,
    start_row: usize,
    mains_t_annual_avg_c: f64,
    mains_dt_annual_range_c: f64,
    mains_hemisphere: Hemisphere,
    ground_t_mean_c: f64,
    ground_t_amplitude_c: f64,
    ground_phase_day: f64,
    /// The site-resolved barometric pressure a weather series whose pressure
    /// was synthesized from elevation must be evaluated at. `None` for an
    /// explicit pressure series; external ticks resolve their own pressure.
    site_pressure_override_kpa: Option<f64>,
    /// The sky temperature model omitted tick sky temperatures derive with.
    sky_model: SkyTempModel,
    forcing_key: ForcingKey,
    source: WeatherEvaluatorSource,
}

#[derive(Clone)]
enum WeatherEvaluatorSource {
    File(FileWeatherEvaluator),
    External(ExternalWeatherEvaluator),
}

#[derive(Clone)]
struct FileWeatherEvaluator {
    weather: Arc<ResampledWeather>,
    /// The calendar-date addressing: which file record a step at a local
    /// standard time reads, by the weather-year rule.
    addressing: WeatherAddressing,
    /// How a file record maps to a resampled row: directly (the file at
    /// the run's step), through the interpolation's steps per hour, or
    /// through the downsample's ratio.
    layout: RecordLayout,
    forcing: ForcingMode,
    /// Last-block memo for lazy weather grid reads.
    weather_cache: hares_input::WeatherBlockCache,
    /// Last-block memo for lazy forcing grid reads.
    forcing_cache: hares_input::ForcingBlockCache,
}

#[derive(Clone)]
struct ExternalWeatherEvaluator {
    /// The assembly-only initial weather resolved at the run's start epoch
    /// (the supplied `initial_weather` or the documented baseline).
    initial_weather: ResolvedWeatherTick,
}

/// The surface-independent forcing evaluation selected for a grid.
#[derive(Clone)]
enum ForcingMode {
    /// Per-step computation (`FORCE_PER_STEP_FORCING`).
    PerStep,
    /// A full-horizon eager table within the 32 MiB estimate limit.
    Eager(Arc<ForcingTable>),
    /// A bounded lazy block grid for horizons above the eager limit.
    Lazy(Arc<LazyForcingBlocks>),
}

/// The non-tick weather channels a tick-driven step keeps: the file row's
/// own values on a file-backed override, or the documented external baseline
/// defaults.
#[derive(Clone, Copy)]
struct NonTickWeather {
    wind_dir_deg: f64,
    ground_temp_c: f64,
    rainfall_m: f64,
    ground_albedo: f64,
}

/// The clock-derived forcing fields of one step.
struct ClockForcing {
    day_of_year: u32,
    solar_position: SolarPosition,
    mains_temp_c: f64,
}

/// The evaluator's construction inputs and the failure a construction or
/// a step reports.
#[derive(Debug, Error)]
pub enum StepWeatherError {
    #[error("the weather series is empty")]
    EmptyWeather,
    #[error(transparent)]
    Manager(#[from] EnvironmentManagerError),
    #[error(transparent)]
    Hares(#[from] HaresError),
}

impl std::fmt::Debug for StepWeatherEvaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("StepWeatherEvaluator");
        debug
            .field("weather_year", &self.forcing_key.weather_year)
            .field("mains_t_annual_avg_c", &self.mains_t_annual_avg_c)
            .field("mains_dt_annual_range_c", &self.mains_dt_annual_range_c)
            .field("ground_phase_day", &self.ground_phase_day);
        match &self.source {
            WeatherEvaluatorSource::External(_) => {
                debug.field("source", &"external");
            }
            WeatherEvaluatorSource::File(file) => {
                debug.field("weather_len", &file.weather.len());
                match &file.forcing {
                    ForcingMode::PerStep => {
                        debug.field("forcing_mode", &"per-step");
                    }
                    ForcingMode::Eager(table) => {
                        debug
                            .field("forcing_mode", &"eager")
                            .field("forcing_rows", &table.len());
                    }
                    ForcingMode::Lazy(blocks) => {
                        debug
                            .field("forcing_mode", &"lazy")
                            .field("forcing_horizon", &blocks.horizon_steps());
                    }
                }
            }
        }
        debug.finish()
    }
}

impl StepWeatherEvaluator {
    /// The evaluator for one weather file and time grid: the same derivation
    /// the manager's construction runs after the resample.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        weather: Arc<ResampledWeather>,
        file: Arc<WeatherTimeSeries>,
        weather_year: hares_input::WeatherYear,
        resolved_site: Option<&SiteLocation>,
        step_secs: u32,
        start_time: DateTime<FixedOffset>,
        first_hour: hares_input::FirstHour,
        horizon_steps: Option<u64>,
        weather_handle: Option<&ParsedWeather>,
    ) -> Result<Self, StepWeatherError> {
        if weather.is_empty() {
            return Err(StepWeatherError::EmptyWeather);
        }

        // The calendar-date addressing: the typical and actual year
        // rules, the complete-year requirement (a partial file is a
        // construction error naming its data period and the inputs that
        // need a complete year), and, for an actual-year run, the range
        // and leap checks against the file's own dated stamps.
        let addressing = WeatherAddressing::new(&file, weather_year)
            .map_err(|err| EnvironmentManagerError::WeatherAddressing(err.to_string()))?;
        let layout = RecordLayout::new(file.meta.source_step_secs, step_secs).map_err(|err| {
            StepWeatherError::Manager(EnvironmentManagerError::WeatherResample(err))
        })?;
        // The weather-year rule's Feb 29 skip: the typical rule over a
        // file without Feb 29 records. The run's clock and the forcing
        // table's step-to-time mapping share the flag.
        let skip_feb29 = weather_year.skips_feb29(&file);
        if weather_year == hares_input::WeatherYear::Actual {
            let horizon = horizon_steps.unwrap_or(u64::try_from(weather.len()).unwrap_or(u64::MAX));
            let end = start_time.naive_local()
                + chrono::Duration::seconds(
                    i64::from(step_secs).saturating_mul(i64::try_from(horizon).unwrap_or(i64::MAX)),
                );
            addressing
                .check_actual_run(start_time.naive_local(), end, step_secs)
                .map_err(|err| EnvironmentManagerError::WeatherAddressing(err.to_string()))?;
        }
        let start_record = addressing
            .record_at(start_time.naive_local())
            .map_err(|err| EnvironmentManagerError::WeatherAddressing(err.to_string()))?;
        let start_secs_in_hour = (start_time.minute() * 60 + start_time.second()) as usize;
        let start_row = layout.row_for_record(start_record, start_secs_in_hour, step_secs);

        let mut weather_meta = file.meta.clone();
        if let Some(site_location) = resolved_site {
            weather_meta.latitude = site_location.latitude_deg;
            weather_meta.longitude = site_location.longitude_deg;
            weather_meta.elevation_m = site_location.elevation_m;
            weather_meta.timezone_offset_h = site_location.utc_offset_h;
            weather_meta.timezone_source = hares_input::WeatherTimezoneSource::Explicit;
            weather_meta.has_embedded_location = true;
        }
        validate_resolved_weather_site(&weather_meta)?;

        let site_pressure_override_kpa = match weather_meta.pressure_source {
            PressureSource::Explicit => None,
            PressureSource::ElevationDerived => {
                let pressure_kpa =
                    hares_physics::air_properties::standard_pressure_kpa(weather_meta.elevation_m);
                tracing::debug!(
                    elevation_m = weather_meta.elevation_m,
                    pressure_kpa,
                    "resolved ISA barometric pressure from site elevation"
                );
                Some(pressure_kpa)
            }
        };

        warn_start_offset_mismatch(start_time, &weather_meta);

        let (mains_t_annual_avg_c, mains_dt_annual_range_c) = weather.mains_climate();
        let is_southern = weather_meta.latitude < 0.0;
        let mains_hemisphere = if is_southern {
            Hemisphere::Southern
        } else {
            Hemisphere::Northern
        };
        let ground_phase_day = if is_southern {
            hares_physics::ground::DEFAULT_PHASE_DAY_SOUTHERN
        } else {
            hares_physics::ground::DEFAULT_PHASE_DAY_NORTHERN
        };
        let ground_t_mean_c = mains_t_annual_avg_c;
        let ground_t_amplitude_c = mains_dt_annual_range_c / 2.0;

        let forcing_key = make_forcing_key(
            &weather_meta,
            step_secs,
            start_time,
            first_hour,
            weather_year,
            horizon_steps.unwrap_or_else(|| weather.len() as u64),
        );
        let last_step = forcing_key.horizon_steps.saturating_sub(1);
        let max_linear = start_time
            + chrono::Duration::seconds(
                i64::from(step_secs).saturating_mul(i64::try_from(last_step).unwrap_or(i64::MAX)),
            );
        let feb29_midnights = if skip_feb29 {
            crate::clock::feb29_midnights(start_time, max_linear)
        } else {
            Vec::new()
        };
        let grid_spec = || ForcingGridSpec {
            weather: Arc::clone(&weather),
            weather_meta: weather_meta.clone(),
            addressing: addressing.clone(),
            layout,
            step_secs,
            start_time,
            skip_feb29,
            feb29_midnights: feb29_midnights.clone(),
            horizon_steps: forcing_key.horizon_steps,
            mains_t_annual_avg_c,
            mains_dt_annual_range_c,
            site_pressure_override_kpa,
        };
        let forcing = if FORCE_PER_STEP_FORCING.load(std::sync::atomic::Ordering::Relaxed) {
            ForcingMode::PerStep
        } else {
            let eager_estimate = estimated_forcing_table_bytes(forcing_key.horizon_steps);
            if eager_estimate.is_some_and(|bytes| bytes <= FORCING_EAGER_LIMIT_BYTES) {
                let build = || build_forcing_table(&grid_spec());
                let table = match weather_handle {
                    Some(handle) => handle.forcing_table(&forcing_key, build)?,
                    None => {
                        let built = Arc::new(build()?);
                        FORCING_COMPUTATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        built
                    }
                };
                ForcingMode::Eager(table)
            } else {
                let build = || Ok::<_, HaresError>(LazyForcingBlocks::new(grid_spec()));
                let blocks = match weather_handle {
                    Some(handle) => handle.forcing_blocks(&forcing_key, build)?,
                    None => Arc::new(build()?),
                };
                ForcingMode::Lazy(blocks)
            }
        };

        Ok(Self {
            weather_meta,
            step_secs,
            start_time,
            skip_feb29,
            start_row,
            mains_t_annual_avg_c,
            mains_dt_annual_range_c,
            mains_hemisphere,
            ground_t_mean_c,
            ground_t_amplitude_c,
            ground_phase_day,
            site_pressure_override_kpa,
            sky_model: SkyTempModel::default(),
            forcing_key,
            source: WeatherEvaluatorSource::File(FileWeatherEvaluator {
                weather,
                addressing,
                layout,
                forcing,
                weather_cache: hares_input::WeatherBlockCache::default(),
                forcing_cache: hares_input::ForcingBlockCache::default(),
            }),
        })
    }

    /// The evaluator for the file-free external weather source: the site's
    /// climate summary supplies the ground, mains and infiltration constants
    /// and the assembly initial weather; every step's weather arrives as a
    /// validated tick. Feb 29 is never skipped (there is no weather file's
    /// leap-day record set to consult).
    pub(crate) fn new_external(
        weather_handle: &ParsedWeather,
        site_location: &SiteLocation,
        step_secs: u32,
        start_time: DateTime<FixedOffset>,
        first_hour: hares_input::FirstHour,
        horizon_steps: Option<u64>,
        weather_year: hares_input::WeatherYear,
    ) -> Result<Self, StepWeatherError> {
        let config = weather_handle.external_config().ok_or_else(|| {
            StepWeatherError::Manager(EnvironmentManagerError::WeatherAddressing(
                "external evaluator requires an external weather handle".to_string(),
            ))
        })?;
        config
            .validate()
            .map_err(|err| HaresError::Dwelling(format!("external weather is invalid: {err}")))?;
        let mut weather_meta = config.weather_meta();
        weather_meta.latitude = site_location.latitude_deg;
        weather_meta.longitude = site_location.longitude_deg;
        weather_meta.elevation_m = site_location.elevation_m;
        weather_meta.timezone_offset_h = site_location.utc_offset_h;
        weather_meta.timezone_source = hares_input::WeatherTimezoneSource::Explicit;
        weather_meta.has_embedded_location = true;
        validate_resolved_weather_site(&weather_meta)?;

        let initial_weather = config
            .resolve_initial_weather(start_time.timestamp())
            .map_err(|err| {
                HaresError::Dwelling(format!("external initial weather is invalid: {err}"))
            })?;
        let is_southern = weather_meta.latitude < 0.0;
        let mains_hemisphere = if is_southern {
            Hemisphere::Southern
        } else {
            Hemisphere::Northern
        };
        let ground_phase_day = config.climate.ground_phase_day_for(weather_meta.latitude);
        let mains_t_annual_avg_c = config.climate.annual_mean_temp_c;
        let mains_dt_annual_range_c = 2.0 * config.climate.annual_temp_amplitude_c;
        let ground_t_mean_c = mains_t_annual_avg_c;
        let ground_t_amplitude_c = config.climate.annual_temp_amplitude_c;
        let forcing_key = make_forcing_key(
            &weather_meta,
            step_secs,
            start_time,
            first_hour,
            weather_year,
            horizon_steps.unwrap_or(0),
        );
        Ok(Self {
            weather_meta,
            step_secs,
            start_time,
            skip_feb29: false,
            start_row: 0,
            mains_t_annual_avg_c,
            mains_dt_annual_range_c,
            mains_hemisphere,
            ground_t_mean_c,
            ground_t_amplitude_c,
            ground_phase_day,
            site_pressure_override_kpa: None,
            sky_model: config.climate.sky_temp_model(),
            forcing_key,
            source: WeatherEvaluatorSource::External(ExternalWeatherEvaluator { initial_weather }),
        })
    }

    fn file(&self) -> Result<&FileWeatherEvaluator, HaresError> {
        match &self.source {
            WeatherEvaluatorSource::File(file) => Ok(file),
            WeatherEvaluatorSource::External(_) => Err(HaresError::InvalidState(
                "the weather file evaluation was requested on an external-weather evaluator"
                    .to_string(),
            )),
        }
    }

    fn file_mut(&mut self) -> Result<&mut FileWeatherEvaluator, HaresError> {
        match &mut self.source {
            WeatherEvaluatorSource::File(file) => Ok(file),
            WeatherEvaluatorSource::External(_) => Err(HaresError::InvalidState(
                "the weather file evaluation was requested on an external-weather evaluator"
                    .to_string(),
            )),
        }
    }

    /// Resolve a supplied tick with this evaluator's site elevation and sky
    /// model; the fail-closed physical derivation the step preflight runs
    /// before any state mutation.
    pub(crate) fn resolve_tick(
        &self,
        tick: &WeatherTick,
    ) -> Result<ResolvedWeatherTick, HaresError> {
        tick.resolve(self.weather_meta.elevation_m, self.sky_model)
            .map_err(|err| HaresError::Io(format!("weather tick validation failed: {err}")))
    }

    /// The forcing key this evaluator's table is keyed by.
    pub(crate) fn forcing_key(&self) -> &ForcingKey {
        &self.forcing_key
    }

    /// The eager forcing table, for a file source within the eager limit.
    pub(crate) fn forcing_table(&self) -> Option<&Arc<ForcingTable>> {
        match &self.source {
            WeatherEvaluatorSource::File(file) => match &file.forcing {
                ForcingMode::Eager(table) => Some(table),
                ForcingMode::PerStep | ForcingMode::Lazy(_) => None,
            },
            WeatherEvaluatorSource::External(_) => None,
        }
    }

    /// The lazy forcing block grid, for a file source above the eager limit.
    pub(crate) fn forcing_blocks(&self) -> Option<&Arc<LazyForcingBlocks>> {
        match &self.source {
            WeatherEvaluatorSource::File(file) => match &file.forcing {
                ForcingMode::Lazy(blocks) => Some(blocks),
                ForcingMode::PerStep | ForcingMode::Eager(_) => None,
            },
            WeatherEvaluatorSource::External(_) => None,
        }
    }

    /// Whether this evaluator is the file-free external source.
    pub(crate) fn is_external(&self) -> bool {
        matches!(self.source, WeatherEvaluatorSource::External(_))
    }

    /// The forcing row for one step, when the step's time is the row the
    /// table holds (the manager's `forcing_row`, shared with the
    /// evaluator's own construction key).
    fn forcing_row(
        &mut self,
        now: DateTime<FixedOffset>,
        step: usize,
    ) -> Result<Option<ForcingRow>, HaresError> {
        let Ok(file) = self.file() else {
            return Ok(None);
        };
        if matches!(file.forcing, ForcingMode::PerStep) {
            return Ok(None);
        }
        let Some(step_u64) = u64::try_from(step).ok() else {
            return Ok(None);
        };
        if now.naive_local() != self.time_at(step_u64).naive_local()
            || now.offset().local_minus_utc() != self.forcing_key.utc_offset_secs
        {
            return Ok(None);
        }
        let horizon_steps = self.forcing_key.horizon_steps;
        let Ok(file) = self.file_mut() else {
            return Ok(None);
        };
        match &file.forcing {
            ForcingMode::PerStep => Ok(None),
            ForcingMode::Eager(table) => Ok(table.get_row(step).copied()),
            ForcingMode::Lazy(blocks) => {
                if step_u64 >= horizon_steps {
                    return Ok(None);
                }
                blocks
                    .row_at_cached(step_u64, &mut file.forcing_cache)
                    .map(Some)
            }
        }
    }

    /// The step's start time by the run's calendar: the linear time with
    /// every skipped Feb 29 at or before it inserted (the skip flag the
    /// weather-year rule computed at construction).
    #[must_use]
    pub(crate) fn time_at(&self, step: u64) -> DateTime<FixedOffset> {
        let linear = self.start_time
            + chrono::Duration::seconds(
                i64::from(self.step_secs).saturating_mul(i64::try_from(step).unwrap_or(i64::MAX)),
            );
        if !self.skip_feb29 {
            return linear;
        }
        let skipped_days = crate::clock::skipped_feb29_days_from_start(self.start_time, linear);
        linear + chrono::Duration::days(i64::from(skipped_days))
    }

    /// The file record (0-based row) the run step starting at `now`
    /// reads, addressed by calendar date.
    fn record_at(&self, now: NaiveDateTime) -> Result<usize, HaresError> {
        let file = self.file()?;
        file.addressing
            .record_at(now)
            .map_err(|err| HaresError::Io(format!("weather read failed: {err}")))
    }

    /// The resampled series' row (the read the step's start reaches) for
    /// the run step starting at `now`: the record the calendar-date
    /// addressing names, laid out by the file-to-row relation.
    fn row_at(&self, now: NaiveDateTime) -> Result<usize, HaresError> {
        let file = self.file()?;
        let record = self.record_at(now)?;
        let secs_in_hour = (now.minute() * 60 + now.second()) as usize;
        Ok(file
            .layout
            .row_for_record(record, secs_in_hour, self.step_secs))
    }

    /// The barometric pressure (kPa) a step at `weather_idx` evaluates at.
    #[must_use]
    #[inline]
    pub(crate) fn pressure_kpa_at_checked(&self, weather_idx: usize) -> Option<f64> {
        match self.site_pressure_override_kpa {
            Some(pressure_kpa) => Some(pressure_kpa),
            None => self
                .file()
                .ok()?
                .weather
                .get_checked(WeatherField::PressureKpa, weather_idx),
        }
    }

    fn clock_forcing(&self, now: DateTime<FixedOffset>) -> Result<ClockForcing, HaresError> {
        let day_of_year = now.ordinal();
        let solar_position = solar_position(
            self.weather_meta.latitude,
            self.weather_meta.longitude,
            now,
            day_of_year,
        );
        let mains_temp_c = water_mains_temperature_c(
            self.mains_t_annual_avg_c,
            self.mains_dt_annual_range_c,
            u16::try_from(day_of_year).unwrap_or(366),
            self.mains_hemisphere,
        )?;
        Ok(ClockForcing {
            day_of_year,
            solar_position,
            mains_temp_c,
        })
    }

    fn external_ground_temp_c(&self, day_of_year: u32) -> f64 {
        hares_physics::ground::kusuda_achenbach_temp(
            0.0,
            f64::from(day_of_year),
            self.ground_t_mean_c,
            self.ground_t_amplitude_c,
            self.ground_phase_day,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        )
    }

    fn build_tick_step_weather(
        &self,
        resolved: ResolvedWeatherTick,
        non_tick: NonTickWeather,
        forcing: ClockForcing,
        raw_day_of_year: u32,
        utc_day_of_year: u32,
    ) -> Result<StepWeather, HaresError> {
        let pressure_pa = resolved.pressure_kpa * 1000.0;
        let outdoor_wet_bulb_c =
            wet_bulb_from_humidity_ratio(resolved.dry_bulb_c, resolved.humidity_ratio, pressure_pa);
        let outdoor_enthalpy_j_kg =
            moist_air_enthalpy(resolved.dry_bulb_c, resolved.humidity_ratio);
        #[cfg(not(feature = "observe"))]
        let _ = (raw_day_of_year, utc_day_of_year);
        Ok(StepWeather {
            outdoor_temp_c: resolved.dry_bulb_c,
            outdoor_humidity_ratio: resolved.humidity_ratio,
            outdoor_wet_bulb_c,
            outdoor_enthalpy_j_kg,
            wind_speed_m_s: resolved.wind_speed_m_s,
            wind_dir_deg: non_tick.wind_dir_deg,
            ground_temp_c: non_tick.ground_temp_c,
            sky_temp_c: resolved.sky_temp_c,
            pressure_kpa: resolved.pressure_kpa,
            ghi_w_m2: resolved.ghi_w_m2,
            dni_w_m2: resolved.dni_w_m2,
            dhi_w_m2: resolved.dhi_w_m2,
            rainfall_m: non_tick.rainfall_m,
            ground_albedo: non_tick.ground_albedo,
            mains_temp_c: forcing.mains_temp_c,
            ground_t_mean_c: self.ground_t_mean_c,
            ground_t_amplitude_c: self.ground_t_amplitude_c,
            ground_phase_day: self.ground_phase_day,
            day_of_year: forcing.day_of_year,
            solar_position: forcing.solar_position,
            #[cfg(feature = "observe")]
            raw_day_of_year,
            #[cfg(feature = "observe")]
            utc_day_of_year,
            #[cfg(feature = "observe")]
            raw_mains_temp_f: water_mains_raw_fahrenheit(
                self.mains_t_annual_avg_c,
                self.mains_dt_annual_range_c,
                u16::try_from(forcing.day_of_year).unwrap_or(366),
                self.mains_hemisphere,
            ),
        })
    }

    fn evaluate_tick_external(
        &self,
        now: DateTime<FixedOffset>,
        resolved: ResolvedWeatherTick,
    ) -> Result<StepWeather, HaresError> {
        let forcing = self.clock_forcing(now)?;
        let non_tick = NonTickWeather {
            wind_dir_deg: 0.0,
            ground_temp_c: self.external_ground_temp_c(forcing.day_of_year),
            rainfall_m: 0.0,
            ground_albedo: hares_types::DEFAULT_GROUND_ALBEDO,
        };
        self.build_tick_step_weather(
            resolved,
            non_tick,
            forcing,
            now.ordinal(),
            now.to_utc().ordinal(),
        )
    }

    /// The assembly-time initial environment weather for external weather:
    /// the validated `initial_weather` (or documented baseline) evaluated at
    /// the run's start. It seeds the initial environment state and is never
    /// consumed as step 0's runtime tick.
    pub(crate) fn evaluate_initial(
        &self,
        now: DateTime<FixedOffset>,
    ) -> Result<StepWeather, HaresError> {
        match &self.source {
            WeatherEvaluatorSource::External(external) => {
                self.evaluate_tick_external(now, external.initial_weather)
            }
            WeatherEvaluatorSource::File(_) => Err(HaresError::InvalidState(
                "initial external weather requested on a file-backed evaluator".to_string(),
            )),
        }
    }

    fn evaluate_file_override(
        &mut self,
        now: DateTime<FixedOffset>,
        step: u64,
        resolved: ResolvedWeatherTick,
    ) -> Result<StepWeather, HaresError> {
        let step_usize = usize::try_from(step)
            .map_err(|_| HaresError::InvalidState("the step counter exceeds usize".to_string()))?;
        let row = self.forcing_row(now, step_usize)?;
        let weather_idx = match row {
            Some(row) => row.weather_row_idx as usize,
            None if self.file()?.weather.is_empty() => 0,
            None => self.row_at(now.naive_local())?,
        };
        let weather_row = {
            let file = self.file_mut()?;
            file.weather
                .row_at_cached(weather_idx, &mut file.weather_cache)
        };
        let non_tick = NonTickWeather {
            wind_dir_deg: weather_row.wind_dir_deg,
            ground_temp_c: weather_row.ground_temp_c,
            rainfall_m: weather_row.liquid_precip_m,
            ground_albedo: weather_row.ground_albedo,
        };
        let forcing = match &row {
            Some(row) => ClockForcing {
                day_of_year: row.day_of_year,
                solar_position: SolarPosition {
                    altitude_deg: row.solar_altitude_deg,
                    azimuth_deg: row.solar_azimuth_deg,
                },
                mains_temp_c: row.mains_temp_c,
            },
            None => self.clock_forcing(now)?,
        };
        #[cfg(feature = "observe")]
        let (raw_day, utc_day) = match &row {
            Some(row) => (row.raw_day_of_year, row.utc_day_of_year),
            None => (now.ordinal(), now.to_utc().ordinal()),
        };
        #[cfg(not(feature = "observe"))]
        let (raw_day, utc_day) = (now.ordinal(), now.to_utc().ordinal());
        self.build_tick_step_weather(resolved, non_tick, forcing, raw_day, utc_day)
    }

    /// One step's weather: the channels the state's weather carries, the
    /// values the environment update's Step 1 computes and the exposed
    /// `resample_weather` rows carry.
    pub(crate) fn evaluate(
        &mut self,
        now: DateTime<FixedOffset>,
        step: u64,
    ) -> Result<StepWeather, HaresError> {
        let weather_len = self.file()?.weather.len();
        let step = usize::try_from(step)
            .map_err(|_| HaresError::InvalidState("the step counter exceeds usize".to_string()))?;
        let row = self.forcing_row(now, step)?;
        let weather_idx = match row {
            Some(row) => row.weather_row_idx as usize,
            None if weather_len == 0 => 0,
            None => self.row_at(now.naive_local())?,
        };
        if tracing::enabled!(tracing::Level::DEBUG) {
            let t = now.naive_local();
            if t.hour() == 0 && t.minute() == 0 && t.second() == 0 {
                let date = t.date();
                let prev = date.pred_opt().expect("a date");
                if date.ordinal0() == 0 {
                    tracing::debug!(
                        date = date.to_string(),
                        day_type = date.weekday().to_string(),
                        weather_idx,
                        "weather wrap: the run passed Dec 31 and continues at Jan 1 of the file"
                    );
                }
                let leap =
                    date.year() % 4 == 0 && (date.year() % 100 != 0 || date.year() % 400 == 0);
                if leap && prev.month() == 2 && prev.day() == 29 && self.skip_feb29 {
                    tracing::debug!(
                        date = date.to_string(),
                        day_type = date.weekday().to_string(),
                        weather_idx,
                        "weather leap-day skip: Feb 29 is not simulated over this typical \
                         file; the day type stays the calendar's own weekday"
                    );
                }
            }
        }

        let weather_row = {
            let file = self.file_mut()?;
            file.weather
                .row_at_cached(weather_idx, &mut file.weather_cache)
        };
        let outdoor_temp_c = weather_row.dry_bulb_c;
        let dew_point_c = weather_row.dew_point_c;
        let pressure_kpa = match self.site_pressure_override_kpa {
            Some(pressure_kpa) => pressure_kpa,
            None => weather_row.pressure_kpa,
        };
        let pressure_pa = pressure_kpa * 1000.0;
        let ghi = weather_row.ghi_w_m2;
        let dni = weather_row.dni_w_m2;
        let dhi = weather_row.dhi_w_m2;
        let (
            outdoor_humidity_ratio,
            outdoor_wet_bulb_c,
            outdoor_enthalpy_j_kg,
            day_of_year,
            pos,
            mains_temp_c,
        ) = match row {
            Some(row) => (
                row.humidity_ratio,
                row.wet_bulb_c,
                row.enthalpy_j_kg,
                row.day_of_year,
                SolarPosition {
                    altitude_deg: row.solar_altitude_deg,
                    azimuth_deg: row.solar_azimuth_deg,
                },
                row.mains_temp_c,
            ),
            None => {
                let outdoor_humidity_ratio = humidity_ratio_from_tdp(dew_point_c, pressure_pa);
                let outdoor_wet_bulb_c = wet_bulb_from_humidity_ratio(
                    outdoor_temp_c,
                    outdoor_humidity_ratio,
                    pressure_pa,
                );
                let outdoor_enthalpy_j_kg =
                    moist_air_enthalpy(outdoor_temp_c, outdoor_humidity_ratio);
                FORCING_COMPUTATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let forcing = self.clock_forcing(now)?;
                (
                    outdoor_humidity_ratio,
                    outdoor_wet_bulb_c,
                    outdoor_enthalpy_j_kg,
                    forcing.day_of_year,
                    forcing.solar_position,
                    forcing.mains_temp_c,
                )
            }
        };

        Ok(StepWeather {
            outdoor_temp_c,
            outdoor_humidity_ratio,
            outdoor_wet_bulb_c,
            outdoor_enthalpy_j_kg,
            wind_speed_m_s: weather_row.wind_speed_m_s,
            wind_dir_deg: weather_row.wind_dir_deg,
            ground_temp_c: weather_row.ground_temp_c,
            sky_temp_c: weather_row.sky_temp_c,
            pressure_kpa,
            ghi_w_m2: ghi,
            dni_w_m2: dni,
            dhi_w_m2: dhi,
            rainfall_m: weather_row.liquid_precip_m,
            ground_albedo: weather_row.ground_albedo,
            mains_temp_c,
            ground_t_mean_c: self.ground_t_mean_c,
            ground_t_amplitude_c: self.ground_t_amplitude_c,
            ground_phase_day: self.ground_phase_day,
            day_of_year,
            solar_position: pos,
            #[cfg(feature = "observe")]
            raw_day_of_year: row.map_or_else(|| now.ordinal(), |row| row.raw_day_of_year),
            #[cfg(feature = "observe")]
            utc_day_of_year: row.map_or_else(|| now.to_utc().ordinal(), |row| row.utc_day_of_year),
            #[cfg(feature = "observe")]
            raw_mains_temp_f: water_mains_raw_fahrenheit(
                self.mains_t_annual_avg_c,
                self.mains_dt_annual_range_c,
                u16::try_from(day_of_year).unwrap_or(366),
                self.mains_hemisphere,
            ),
        })
    }

    /// One step's weather with an optional one-shot tick override: on a
    /// file-backed evaluator `Some` replaces this step's tick fields and
    /// keeps the file row's non-tick channels; on an external evaluator
    /// `Some` is required and `None` fails closed.
    pub(crate) fn evaluate_with_weather(
        &mut self,
        now: DateTime<FixedOffset>,
        step: u64,
        tick: Option<ResolvedWeatherTick>,
    ) -> Result<StepWeather, HaresError> {
        match &self.source {
            WeatherEvaluatorSource::File(_) => match tick {
                Some(resolved) => self.evaluate_file_override(now, step, resolved),
                None => self.evaluate(now, step),
            },
            WeatherEvaluatorSource::External(_) => match tick {
                Some(resolved) => self.evaluate_tick_external(now, resolved),
                None => Err(HaresError::Simulation(
                    "external-weather dwelling requires a WeatherTick on every step".to_string(),
                )),
            },
        }
    }

    #[cfg(test)]
    fn set_forcing_mode_per_step(&mut self) {
        if let WeatherEvaluatorSource::File(file) = &mut self.source {
            file.forcing = ForcingMode::PerStep;
        }
    }

    #[cfg(test)]
    fn file_weather(&self) -> &Arc<ResampledWeather> {
        &self.file().expect("file-backed evaluator").weather
    }

    #[cfg(test)]
    fn file_forcing(&self) -> &ForcingMode {
        &self.file().expect("file-backed evaluator").forcing
    }

    #[cfg(test)]
    fn file_addressing(&self) -> &WeatherAddressing {
        &self.file().expect("file-backed evaluator").addressing
    }

    #[cfg(test)]
    fn file_layout(&self) -> RecordLayout {
        self.file().expect("file-backed evaluator").layout
    }
}

fn validate_resolved_weather_site(weather_meta: &WeatherMeta) -> Result<(), StepWeatherError> {
    if !hares_input::is_valid_latitude_deg(weather_meta.latitude) {
        return Err(StepWeatherError::Manager(
            EnvironmentManagerError::InvalidLatitude {
                latitude_deg: weather_meta.latitude,
            },
        ));
    }
    if !hares_input::is_valid_longitude_deg(weather_meta.longitude) {
        return Err(StepWeatherError::Manager(
            EnvironmentManagerError::InvalidLongitude {
                longitude_deg: weather_meta.longitude,
            },
        ));
    }
    if !hares_input::is_valid_utc_offset_h(weather_meta.timezone_offset_h) {
        return Err(StepWeatherError::Manager(
            EnvironmentManagerError::InvalidUtcOffset {
                utc_offset_h: weather_meta.timezone_offset_h,
            },
        ));
    }
    if !hares_input::is_valid_elevation_m(weather_meta.elevation_m) {
        return Err(StepWeatherError::Manager(
            EnvironmentManagerError::InvalidElevation {
                elevation_m: weather_meta.elevation_m,
            },
        ));
    }
    Ok(())
}

fn warn_start_offset_mismatch(start_time: DateTime<FixedOffset>, weather_meta: &WeatherMeta) {
    let entry_offset_secs = start_time.offset().local_minus_utc();
    let weather_offset_secs = (weather_meta.timezone_offset_h * 3600.0).round() as i32;
    if (entry_offset_secs - weather_offset_secs).abs() > 1800 {
        tracing::warn!(
            entry_offset_h = entry_offset_secs as f64 / 3600.0,
            weather_offset_h = weather_meta.timezone_offset_h,
            "start_time timezone offset ({:.1}h) differs from weather file timezone offset \
             ({:.1}h) by more than 0.5 hours; solar position will be incorrect",
            entry_offset_secs as f64 / 3600.0,
            weather_meta.timezone_offset_h,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn make_forcing_key(
    weather_meta: &WeatherMeta,
    step_secs: u32,
    start_time: DateTime<FixedOffset>,
    first_hour: hares_input::FirstHour,
    weather_year: hares_input::WeatherYear,
    horizon_steps: u64,
) -> ForcingKey {
    ForcingKey {
        time_res_secs: step_secs,
        local_start: start_time.naive_local(),
        first_hour_interpolation: first_hour,
        weather_year,
        utc_offset_secs: start_time.offset().local_minus_utc(),
        horizon_steps: horizon_steps.max(1),
        latitude_bits: weather_meta.latitude.to_bits(),
        longitude_bits: weather_meta.longitude.to_bits(),
        elevation_bits: weather_meta.elevation_m.to_bits(),
    }
}

/// Geometry required for solar irradiance projection.
///
/// When `omni_directional` is true, the surface has no known azimuth and
/// solar irradiance is computed as the azimuth-averaged Perez result rather
/// than a single-azimuth projection. `azimuth_deg` is retained at 180° for
/// non-solar consumers (LWR view factors, exterior film coefficients, etc.)
/// as documented in the Known Limitations.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceGeometry {
    pub surface_id: u32,
    pub azimuth_deg: f64,
    pub tilt_deg: f64,
    pub area_m2: f64,
    /// True when azimuth is unknown for walls/roofs (HPXML permits omission).
    /// Solar irradiance is computed via azimuth-sampled Perez averaging
    /// rather than a single-azimuth projection.
    pub omni_directional: bool,
    /// The geometric overhang shading this surface, or `None` when it carries
    /// none. Building-derived geometry carries one only for a vertical window;
    /// opaque surfaces, PV orientations, skylights and non-vertical windows
    /// receive `None` from the builder.
    pub overhang: Option<OverhangGeometry>,
}

/// The tilt tolerance, in degrees, within which a window counts as vertical,
/// shared by live overhang shading and post-LUT retrofit targeting. HPXML
/// windows are vertical by construction; a programmatically built window
/// outside this band is treated as non-vertical and carries no geometric
/// overhang anywhere.
pub(crate) const VERTICAL_WINDOW_TILT_TOLERANCE_DEG: f64 = 1e-3;

/// The geometric overhang shading `boundary`, or `None` when it carries none.
///
/// Only an exterior vertical [`BoundaryType::Window`] is shaded. A skylight, a
/// non-vertical window, or a non-exterior window resolves to `None` everywhere
/// (solar projection, the thermal solver, autosizing, exterior LWR and the
/// resolved model), so a declared overhang on any of them never silently
/// shades as if it were an exterior vertical window.
#[must_use]
pub(crate) fn effective_overhang(
    building: &Building,
    boundary: &Boundary,
) -> Option<OverhangGeometry> {
    if boundary.boundary_type != BoundaryType::Window {
        return None;
    }
    if boundary.exterior != hares_types::ZoneRef::Outdoor {
        return None;
    }
    let tilt_deg = boundary.tilt_deg.unwrap_or(90.0);
    if (tilt_deg - 90.0).abs() > VERTICAL_WINDOW_TILT_TOLERANCE_DEG {
        return None;
    }
    building
        .fenestration(&boundary.boundary_type, &boundary.id)
        .and_then(|window| window.overhang)
}

/// The exact overhang-dimension bits (depth, top offset, height) that
/// distinguish one shaded orientation from another. `sky_dome_factor` is a
/// deterministic function of these three, so it adds nothing to the key.
type OverhangKey = (u64, u64, u64);

/// The exact bit key deduplicating projection orientations: tilt, azimuth, the
/// omnidirectional flag, the sample count, and the overhang dimensions (or
/// `None` for an omnidirectional or unshaded surface).
type OrientationKey = (u64, u64, bool, usize, Option<OverhangKey>);

/// The compact per-manager solar projection plan.
///
/// A plan is derived from the manager's surfaces and PV roof coverage, so it
/// holds no state that outlives them. It is the compact replacement for the
/// former annual per-surface irradiance memoization: instead of materializing
/// every surface's irradiance for the whole horizon, it evaluates the step's
/// sky once and projects it onto each unique orientation, deduplicating
/// orientations by exact bit key so a shared tilt and azimuth evaluates once
/// per step.
#[derive(Debug, Clone)]
struct SolarProjectionPlan {
    /// The unique orientations in first-seen surface order; each is evaluated
    /// once per step into `orient_scratch`.
    unique_orientations: Vec<PrecomputedOrientation>,
    /// One `(surface_id, orientation_idx)` per surface, in the manager's
    /// `surfaces` order: the identity to scatter and the orientation to read.
    surface_to_orient: Vec<(u32, usize)>,
    /// One plane-of-array result per unique orientation, reused every step so a
    /// step allocates nothing.
    orient_scratch: Vec<RawPoa>,
    /// The PV roof coverage of each surface, aligned with `surface_to_orient`:
    /// `0.0` when the surface carries none. The computed path reads this dense
    /// column so a step never scans the coverage map.
    pv_roof_coverage_slots: Vec<f64>,
}

impl SolarProjectionPlan {
    /// Builds the plan over `surfaces`, deduplicating orientations by exact bit
    /// key and resolving each surface's roof coverage from `pv_roof_coverage`.
    ///
    /// The key excludes `surface_id` and `area_m2`, which do not affect the
    /// plane-of-array result, so two surfaces that differ only in identity or
    /// area share one evaluation. Every surface still binds, in order, so the
    /// scattered irradiance keeps the manager's own surface order.
    fn build(
        surfaces: &[SurfaceGeometry],
        pv_roof_coverage: &std::collections::HashMap<u32, f64>,
    ) -> Self {
        let mut unique_orientations: Vec<PrecomputedOrientation> = Vec::new();
        let mut orientation_index: std::collections::HashMap<OrientationKey, usize> =
            std::collections::HashMap::new();
        let mut surface_to_orient = Vec::with_capacity(surfaces.len());
        for surface in surfaces {
            let sample_count = OMNI_AZIMUTH_SAMPLES;
            let azimuth_bits = if surface.omni_directional {
                0
            } else {
                surface.azimuth_deg.to_bits()
            };
            // The overhang dimensions join the key on non-omnidirectional
            // surfaces so a shaded window and an unshaded wall sharing a tilt
            // and azimuth never alias, while two windows with identical
            // `(tilt, azimuth, overhang)` share one zero-allocation
            // evaluation. `sky_dome_factor` is a deterministic function of the
            // three bits, so it adds nothing to the key.
            let overhang_key: Option<OverhangKey> = if surface.omni_directional {
                None
            } else {
                surface.overhang.map(|overhang| {
                    (
                        overhang.depth_m().to_bits(),
                        overhang.top_offset_m().to_bits(),
                        overhang.height_m().to_bits(),
                    )
                })
            };
            let key = (
                surface.tilt_deg.to_bits(),
                azimuth_bits,
                surface.omni_directional,
                sample_count,
                overhang_key,
            );
            let orientation_idx = *orientation_index.entry(key).or_insert_with(|| {
                let orientation = if surface.omni_directional {
                    PrecomputedOrientation::omnidirectional(surface.tilt_deg, sample_count)
                } else {
                    PrecomputedOrientation::single_azimuth_with_overhang(
                        surface.tilt_deg,
                        surface.azimuth_deg,
                        surface.overhang,
                    )
                };
                unique_orientations.push(orientation);
                unique_orientations.len() - 1
            });
            surface_to_orient.push((surface.surface_id, orientation_idx));
        }
        let pv_roof_coverage_slots = surfaces
            .iter()
            .map(|surface| {
                pv_roof_coverage
                    .get(&surface.surface_id)
                    .copied()
                    .unwrap_or(0.0)
            })
            .collect();
        let orient_scratch = vec![
            RawPoa {
                direct_w_m2: 0.0,
                diffuse_w_m2: 0.0,
                reflected_w_m2: 0.0,
                angle_of_incidence_rad: 0.0,
            };
            unique_orientations.len()
        ];
        Self {
            unique_orientations,
            surface_to_orient,
            orient_scratch,
            pv_roof_coverage_slots,
        }
    }
}

/// Errors returned by [`EnvironmentManager`].
#[derive(Debug, Error)]
pub enum EnvironmentManagerError {
    #[error("weather resample error: {0}")]
    WeatherResample(#[from] WeatherError),
    #[error("{0}")]
    WeatherAddressing(String),
    #[error("schedule resample error: {0}")]
    ScheduleResample(#[from] ScheduleError),
    #[error("time_res must be non-zero")]
    ZeroTimeResolution,
    #[error("weather time series is empty")]
    EmptyWeather,
    #[error("schedule time series is empty")]
    EmptySchedule,
    #[error("invalid IANA timezone: {0}")]
    InvalidTimezone(String),
    #[error(
        "resolved site latitude {latitude_deg} degrees is not finite or is outside the physical \
         range [{}, {}] degrees: the site's solar geometry and hemisphere cannot be evaluated",
        hares_input::LATITUDE_MIN_DEG,
        hares_input::LATITUDE_MAX_DEG
    )]
    InvalidLatitude { latitude_deg: f64 },
    #[error(
        "resolved site longitude {longitude_deg} degrees is not finite or is outside the physical \
         range [{}, {}] degrees: the site's solar geometry cannot be evaluated",
        hares_input::LONGITUDE_MIN_DEG,
        hares_input::LONGITUDE_MAX_DEG
    )]
    InvalidLongitude { longitude_deg: f64 },
    #[error(
        "resolved site UTC offset {utc_offset_h} hours is not finite or is outside the physical \
         range [{}, {}] hours: the site's solar time cannot be evaluated",
        hares_input::UTC_OFFSET_MIN_H,
        hares_input::UTC_OFFSET_MAX_H
    )]
    InvalidUtcOffset { utc_offset_h: f64 },
    #[error(
        "resolved site elevation {elevation_m} m is not finite or is outside the physical \
         range [{}, {}] m: the site's barometric pressure and solar air mass cannot be \
         evaluated",
        hares_input::ELEVATION_MIN_M,
        hares_input::ELEVATION_MAX_M
    )]
    InvalidElevation { elevation_m: f64 },
    #[error(
        "base UTC offset {base_offset_secs} s plus daylight-saving shift produces \
         {shifted_offset_secs} s, outside the representable +-24 h range"
    )]
    InvalidCivilOffset {
        base_offset_secs: i32,
        shifted_offset_secs: i64,
    },
    #[error(
        "surface {surface_type} at boundary index {boundary_idx} is missing azimuth; orientation is required for solar-receiving surfaces"
    )]
    MissingAzimuth {
        boundary_idx: usize,
        surface_type: String,
    },
    #[error(transparent)]
    MultipleConditionedZones(#[from] hares_input::hpxml::MultipleConditionedZones),
    #[error("the building has no zones to simulate")]
    NoZones,
    #[error(
        "zone {zone_idx} ({zone_type}) has no usable volume ({volume_m3:?} m3): the input gives \
         none and neither the OCHRE geometry nor OS-HPXML's volume rule derives one"
    )]
    ZoneVolume {
        zone_idx: usize,
        zone_type: String,
        volume_m3: Option<f64>,
    },
    #[error(transparent)]
    Forcing(#[from] HaresError),
}

fn map_step_weather_error(err: StepWeatherError) -> EnvironmentManagerError {
    match err {
        StepWeatherError::Manager(manager_error) => manager_error,
        StepWeatherError::EmptyWeather => EnvironmentManagerError::EmptyWeather,
        StepWeatherError::Hares(hares_error) => EnvironmentManagerError::Forcing(hares_error),
    }
}

/// The sim grid's per-step row for an explicitly timestamped table: the
/// elapsed seconds from its first timestamp, reduced into the table's cyclic
/// span and divided to the grid's step. `rem_euclid` keeps a step before the
/// first timestamp (a negative elapsed) on the cycle's tail rather than a
/// wrapped row.
fn elapsed_secs_to_row(elapsed_secs: i64, span_secs: i64, step_secs: u64) -> usize {
    (elapsed_secs.rem_euclid(span_secs) as u64 / step_secs) as usize
}

/// The seconds from the 365-day calendar's Jan 1 to `t`: the shared day
/// ordinal (Feb 29 sharing Mar 1) times the day length plus the time of day.
fn calendar_seconds<T: Datelike + Timelike>(t: &T) -> u64 {
    let day_ordinal_0 = u64::from(hares_types::schedule_day_ordinal(t)) - 1;
    day_ordinal_0 * 86_400
        + u64::from(t.hour()) * 3600
        + u64::from(t.minute()) * 60
        + u64::from(t.second())
}

fn check_override_carries(
    data: &[Vec<SurfaceIrradiance>],
    surface_id: u32,
) -> Result<(), HaresError> {
    match data
        .iter()
        .position(|row| row.iter().all(|s| s.surface_id != surface_id))
    {
        Some(timestep) => Err(HaresError::SolarOverrideMissingSurface {
            timestep,
            surface_id,
        }),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Default)]
pub struct EnvironmentInitOptions {
    /// The daylight-saving rule the run's schedule addressing and per-step
    /// civil offset derive from. [`DstRule::None`] keeps every schedule on
    /// local standard time.
    pub dst_rule: DstRule,
    pub initial_rng: Option<ChaCha8Rng>,
    pub setpoint_deadband_c: Option<f64>,
    /// The run's horizon in steps: the number of rows the shared forcing
    /// table is sized to. `None` sizes the table to the weather series'
    /// own length, which covers every step a run over one weather year
    /// reads; the dwelling path passes the horizon rule's value (the
    /// duration's steps, and at least one day's steps when warm-up runs).
    pub horizon_steps: Option<u64>,
    /// The first-hour interpolation rule: which hour's record the run's
    /// first hour's steps interpolate from, when the weather file is
    /// hourly and the step is shorter than an hour. The default is
    /// EnergyPlus's own: hour 24 of the run's first day.
    pub first_hour_interpolation: hares_input::FirstHour,
    /// The weather-year rule: whether the file is a typical (TMY-style)
    /// year or an actual one. The default is `Typical` (EnergyPlus's
    /// "Treat Weather as Actual" = No). It changes which records a step
    /// reads, so it joins the forcing key and the Feb 29 skip rule.
    pub weather_year: hares_input::WeatherYear,
    /// The declared grid service: the nominal frequency and baseline
    /// voltage the manager's `base_grid` derives from. Default: the 60 Hz
    /// / 1.0 pu service.
    pub grid: GridServiceConfig,
}

/// Produces a complete [`EnvironmentState`] at each timestep.
#[derive(Debug, Clone)]
pub struct EnvironmentManager {
    /// The schedule at the step resolution, owned per build: the
    /// assembly's unavailable-period zeroing and the schedule injection
    /// add columns to the build's own copy, cloned from the blueprint's
    /// shared series. The clone shares every column and the timestamps by
    /// pointer; only a column the zeroing writes is detached. An upsampled
    /// series holds its source-resolution rows; `schedule_upsample_factor`
    /// is the rows' expansion.
    schedule: ScheduleTimeSeries,
    /// The schedule rows' expansion: each held row stands for this many
    /// consecutive steps of the sim grid. 1 when the rows are per-step (a
    /// no-op resample, a downsample, or a stamp unaligned to its own step,
    /// which materialises the expansion); the source-to-sim step ratio for
    /// an upsampled series holding its source rows.
    schedule_upsample_factor: u32,
    zone_types: Vec<hares_input::hpxml::ZoneType>,
    /// The building's one conditioned zone, if it has one.
    conditioned_zone: Option<ZoneId>,
    /// Scheduled-space placements some equipment occupies: their air is
    /// computed each step, and only theirs.
    ambient_locations: Vec<AmbientLocation>,
    surfaces: Vec<SurfaceGeometry>,
    /// The number of envelope surfaces `surfaces` holds first, fixed at
    /// construction. PV orientation surfaces registered later append after
    /// this prefix, so the reconciliation that drops a removed panel's
    /// surface only ever touches the suffix and never an envelope surface.
    envelope_surface_count: usize,
    /// The envelope surface IDs that are roofs. PV attachments name this
    /// subset, not arbitrary walls, floors, windows, or other boundaries.
    roof_surface_ids: std::collections::HashSet<u32>,
    /// The declared grid service state: the baseline voltage and both the
    /// instantaneous and nominal frequency the environment publishes when
    /// no runtime override is active. A runtime override replaces the
    /// voltage and instantaneous frequency only; the nominal frequency is
    /// always stamped from here.
    base_grid: GridState,
    grid_override: Option<GridState>,
    zones: Vec<ZoneState>,
    /// Raw (pre-clamp) water mains temperature in °F for the current step.
    /// Computed by `update_in_place` and consumed by observer capture.
    #[cfg(feature = "observe")]
    pub(crate) raw_mains_temp_f: f64,
    /// Day-of-year from the local standard-time (`FixedOffset`) clock.
    /// Captured alongside the civil ordinal to surface daylight-saving
    /// transition discrepancies in the per-step diagnostics CSV.
    #[cfg(feature = "observe")]
    pub(crate) obs_raw_day_of_year: u32,
    /// Day-of-year from the civil clock the run's daylight-saving rule
    /// derives. Equal to `obs_raw_day_of_year` when the rule is not active.
    #[cfg(feature = "observe")]
    pub(crate) obs_civil_day_of_year: u32,
    /// Day-of-year in UTC. Used to diagnose discrepancies between UTC and
    /// civil day-of-year across DST transition boundaries.
    #[cfg(feature = "observe")]
    pub(crate) obs_utc_day_of_year: u32,
    /// The daylight-saving rule: synthetic annual schedule indexing and the
    /// per-step `dst_offset_secs` derive from it. Explicit schedules and the
    /// physical/solar/weather domains are unaffected.
    dst_rule: DstRule,
    /// Optional pre-computed per-surface irradiance for each timestep.
    /// When set, bypasses the built-in Perez tilted irradiance computation
    /// in `update()`. Indexed as `solar_override[step % len][surface_idx]`.
    /// Use for parity testing with OCHRE (pvlib) or injecting PySAM/PVWatts data.
    solar_override: Option<Vec<Vec<SurfaceIrradiance>>>,
    /// The PV arrays' orientation surfaces, which every solar override
    /// timestep must carry.
    pv_surface_ids: Vec<u32>,
    /// Per-roof PV coverage fractions. When PV panels are attached to a roof
    /// surface, the covered fraction reduces incident solar irradiance on that
    /// envelope surface (shading effect).
    pv_roof_coverage: std::collections::HashMap<u32, f64>,
    /// The unavailable periods' per-held-schedule-row flags, from the
    /// parsed building's periods over the run's calendar schedule rows:
    /// row `i` is the state every step reading held row `i` sees beside
    /// `bus_energized`. Empty when the building declares no periods, so
    /// every step publishes [`UnavailablePeriodState::default`] with no
    /// allocation.
    unavailable_flags: Vec<UnavailablePeriodState>,
    // Pre-allocated buffers reused each step to avoid per-step allocations.
    solar_irradiance_buf: Vec<SurfaceIrradiance>,
    /// The per-step weather evaluation: the resampled series, the resolved
    /// metadata (the site's values), the start offset, the mains constants
    /// and the forcing table. The environment update and
    /// [`crate::resample_weather`] evaluate steps through it, so the run's
    /// internal series and the exposed one are one computation.
    weather_evaluator: StepWeatherEvaluator,
    /// The on-the-fly solar projection plan: every surface's orientation and
    /// roof coverage, derived from `surfaces` and `pv_roof_coverage` and
    /// rebuilt whenever either changes. It replaces the annual per-surface
    /// irradiance table: each step computes the sky once and projects it.
    solar_projection_plan: SolarProjectionPlan,
    /// The manager-local extraterrestrial-irradiance cache: one slot keyed on
    /// day of year. The value is a pure function of the day, so a run over one
    /// day evaluates it once rather than per step, with no global state.
    cached_i0: Option<(u32, f64)>,
    /// The slot writes' allocation accumulator; this crate's test build
    /// only. The dwelling's snapshot-allocation test reads it.
    #[cfg(test)]
    pub(crate) slot_write_allocations: u64,
}

/// The weather a manager is constructed from: the blueprint's
/// parsed-weather handle (the resampled series is the handle's cached one,
impl EnvironmentManager {
    /// Build an environment manager from weather/schedule series and parsed HPXML building.
    ///
    /// `civil_timezone` optionally specifies an IANA timezone string (e.g.
    /// `"America/New_York"`) for DST-aware synthetic annual schedule indexing
    /// and the per-step civil offset. Explicit schedules always use their own
    /// timestamp-origin rule. An unresolvable name returns
    /// [`EnvironmentManagerError::InvalidTimezone`].
    pub fn new(
        weather: WeatherTimeSeries,
        schedule: ScheduleTimeSeries,
        building: &Building,
        time_res: StdDuration,
        start_time: DateTime<FixedOffset>,
        civil_timezone: Option<&str>,
    ) -> Result<Self, EnvironmentManagerError> {
        let dst_rule = match civil_timezone {
            Some(name) => DstRule::Iana(
                name.parse::<chrono_tz::Tz>()
                    .map_err(|_| EnvironmentManagerError::InvalidTimezone(name.to_owned()))?,
            ),
            None => DstRule::None,
        };
        Self::new_with_options(
            weather,
            schedule,
            building,
            time_res,
            start_time,
            EnvironmentInitOptions {
                dst_rule,
                ..EnvironmentInitOptions::default()
            },
        )
    }

    /// Like [`Self::new`] but with the full init options (initial RNG,
    /// deadband).
    pub fn new_with_options(
        weather: WeatherTimeSeries,
        schedule: ScheduleTimeSeries,
        building: &Building,
        time_res: StdDuration,
        start_time: DateTime<FixedOffset>,
        options: EnvironmentInitOptions,
    ) -> Result<Self, EnvironmentManagerError> {
        let step_secs = u32::try_from(time_res.as_secs()).unwrap_or(u32::MAX);
        if step_secs == 0 {
            return Err(EnvironmentManagerError::ZeroTimeResolution);
        }

        // The file the records are addressed in is the series itself; a
        // resample at a different step derives a grid from it.
        let file = Arc::new(weather);
        let weather = Arc::new(ResampledWeather::resample(
            Arc::clone(&file),
            step_secs,
            options.first_hour_interpolation,
            start_time.naive_local(),
            options.weather_year,
        )?);
        if weather.is_empty() {
            return Err(EnvironmentManagerError::EmptyWeather);
        }

        let schedule = schedule.resample(step_secs)?;
        if schedule.is_empty() {
            return Err(EnvironmentManagerError::EmptySchedule);
        }

        Self::from_resampled(
            file, weather, schedule, building, step_secs, start_time, None, None, options,
        )
    }

    /// The blueprint build's constructor: the weather and schedule already
    /// resampled to the blueprint's step (shared parses and the handle's
    /// bounded resample cache), the resolved site location the manager's own
    /// metadata copy carries (the shared series are never mutated). The
    /// schedule is the build's own copy, cloned from the blueprint's
    /// shared series: the copy shares every column and the timestamps by
    /// pointer, and the assembly's unavailable-period zeroing detaches only
    /// a column it writes while the schedule injection appends. The forcing
    /// storage resolves on the weather handle the blueprint was built from,
    /// so every dwelling the blueprint builds on one grid reads one eager
    /// table or one lazy block grid, and its lifetime is the handle's.
    pub(crate) fn new_shared(
        weather_handle: &ParsedWeather,
        schedule: ScheduleTimeSeries,
        building: &Building,
        time_res: StdDuration,
        start_time: DateTime<FixedOffset>,
        site_location: &SiteLocation,
        options: EnvironmentInitOptions,
    ) -> Result<Self, EnvironmentManagerError> {
        let step_secs = u32::try_from(time_res.as_secs()).unwrap_or(u32::MAX);
        if step_secs == 0 {
            return Err(EnvironmentManagerError::ZeroTimeResolution);
        }
        if weather_handle.is_external() {
            if schedule.is_empty() {
                return Err(EnvironmentManagerError::EmptySchedule);
            }
            if let Err(shifted_offset_secs) =
                options.dst_rule.validate_base_offset(*start_time.offset())
            {
                return Err(EnvironmentManagerError::InvalidCivilOffset {
                    base_offset_secs: start_time.offset().local_minus_utc(),
                    shifted_offset_secs,
                });
            }
            let weather_evaluator = StepWeatherEvaluator::new_external(
                weather_handle,
                site_location,
                step_secs,
                start_time,
                options.first_hour_interpolation,
                options.horizon_steps,
                options.weather_year,
            )
            .map_err(map_step_weather_error)?;
            let initial = weather_evaluator.evaluate_initial(start_time)?;
            let initial_outdoor_temp_c = initial.outdoor_temp_c;
            let initial_ground_temp_c = initial.ground_temp_c;
            let initial_outdoor_humidity_ratio = initial.outdoor_humidity_ratio;
            return Self::assemble(
                weather_evaluator,
                schedule,
                building,
                step_secs,
                start_time,
                initial_outdoor_temp_c,
                initial_ground_temp_c,
                initial_outdoor_humidity_ratio,
                options,
            );
        }
        // The resampled series comes from the handle's bounded cache, and
        // the forcing table resolves on the handle's cache, shared with every
        // construction from the handle.
        let file = weather_handle
            .series()
            .ok_or(EnvironmentManagerError::EmptyWeather)?;
        let weather = weather_handle.resampled_grid(
            step_secs,
            options.first_hour_interpolation,
            start_time.naive_local(),
            options.weather_year,
        )?;
        Self::from_resampled(
            file,
            weather,
            schedule,
            building,
            step_secs,
            start_time,
            Some(site_location),
            Some(weather_handle),
            options,
        )
    }

    /// The shared constructor tail: everything after the resample.
    #[allow(clippy::too_many_arguments)]
    fn from_resampled(
        file: Arc<WeatherTimeSeries>,
        weather: Arc<ResampledWeather>,
        schedule: ScheduleTimeSeries,
        building: &Building,
        step_secs: u32,
        start_time: DateTime<FixedOffset>,
        site_location: Option<&SiteLocation>,
        weather_handle: Option<&ParsedWeather>,
        options: EnvironmentInitOptions,
    ) -> Result<Self, EnvironmentManagerError> {
        if weather.is_empty() {
            return Err(EnvironmentManagerError::EmptyWeather);
        }
        if schedule.is_empty() {
            return Err(EnvironmentManagerError::EmptySchedule);
        }
        if let Err(shifted_offset_secs) =
            options.dst_rule.validate_base_offset(*start_time.offset())
        {
            return Err(EnvironmentManagerError::InvalidCivilOffset {
                base_offset_secs: start_time.offset().local_minus_utc(),
                shifted_offset_secs,
            });
        }

        let weather_evaluator = StepWeatherEvaluator::new(
            Arc::clone(&weather),
            file,
            options.weather_year,
            site_location,
            step_secs,
            start_time,
            options.first_hour_interpolation,
            options.horizon_steps,
            weather_handle,
        )
        .map_err(map_step_weather_error)?;

        // The initial conditions read the weather at the run's start: the
        // record of the hour the start lies in, the same calendar-date
        // addressing every step's read uses.
        let init_offset = weather_evaluator
            .row_at(start_time.naive_local())
            .map_err(EnvironmentManagerError::Forcing)?;
        let initial_outdoor_temp_c = weather
            .get_checked(WeatherField::DryBulbC, init_offset)
            .unwrap_or(DEFAULT_SETPOINT_C);
        let initial_ground_temp_c = weather
            .get_checked(WeatherField::GroundTempC, init_offset)
            .unwrap_or(initial_outdoor_temp_c);
        let initial_pressure_kpa = weather_evaluator
            .pressure_kpa_at_checked(init_offset)
            .unwrap_or(101.325);
        let initial_outdoor_humidity_ratio = weather
            .get_checked(WeatherField::DewPointC, init_offset)
            .map(|dew_point_c| {
                hares_physics::psychrometrics::humidity_ratio_from_tdp(
                    dew_point_c,
                    initial_pressure_kpa * 1000.0,
                )
            })
            .unwrap_or(DEFAULT_OUTDOOR_HUMIDITY_RATIO);
        Self::assemble(
            weather_evaluator,
            schedule,
            building,
            step_secs,
            start_time,
            initial_outdoor_temp_c,
            initial_ground_temp_c,
            initial_outdoor_humidity_ratio,
            options,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        weather_evaluator: StepWeatherEvaluator,
        schedule: ScheduleTimeSeries,
        building: &Building,
        step_secs: u32,
        start_time: DateTime<FixedOffset>,
        initial_outdoor_temp_c: f64,
        initial_ground_temp_c: f64,
        initial_outdoor_humidity_ratio: f64,
        options: EnvironmentInitOptions,
    ) -> Result<Self, EnvironmentManagerError> {
        let zone_types = building
            .zones
            .iter()
            .map(hares_input::hpxml::Zone::derived_zone_type)
            .collect();
        let schedule_upsample_factor = (schedule.source_step_secs / step_secs).max(1);
        let unavailable_flags = unavailable_period_flags(building, &schedule);
        let conditioned_zone = building
            .zones
            .iter()
            .enumerate()
            .find(|(_, zone)| zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned())
            .map(|(idx, _)| ZoneId(u16::try_from(idx + 1).unwrap_or(u16::MAX)));
        let surfaces = build_surface_geometry(building)?;
        let envelope_surface_count = surfaces.len();
        let roof_surface_ids = building
            .boundaries
            .iter()
            .enumerate()
            .filter(|(_, boundary)| boundary.boundary_type == BoundaryType::Roof)
            .map(|(index, _)| index as u32)
            .collect();
        let pv_roof_coverage = std::collections::HashMap::new();
        let solar_projection_plan = SolarProjectionPlan::build(&surfaces, &pv_roof_coverage);
        let zones = initial_zones(
            building,
            initial_outdoor_temp_c,
            initial_ground_temp_c,
            initial_outdoor_humidity_ratio,
            options.dst_rule.civil_time(start_time),
            options.initial_rng,
            options.setpoint_deadband_c,
        )?;

        let num_surfaces = surfaces.len();
        let base_grid = GridState {
            voltage_pu: options.grid.voltage_pu,
            frequency_hz: options.grid.frequency_hz,
            nominal_frequency_hz: options.grid.frequency_hz,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        };

        Ok(Self {
            schedule,
            schedule_upsample_factor,
            zone_types,
            conditioned_zone,
            ambient_locations: Vec::new(),
            surfaces,
            envelope_surface_count,
            roof_surface_ids,
            unavailable_flags,
            base_grid,
            grid_override: None,
            zones,
            #[cfg(feature = "observe")]
            raw_mains_temp_f: 0.0,
            #[cfg(feature = "observe")]
            obs_raw_day_of_year: 0,
            #[cfg(feature = "observe")]
            obs_civil_day_of_year: 0,
            #[cfg(feature = "observe")]
            obs_utc_day_of_year: 0,
            dst_rule: options.dst_rule,
            solar_override: None,
            pv_surface_ids: Vec::new(),
            pv_roof_coverage,
            solar_irradiance_buf: Vec::with_capacity(num_surfaces),
            weather_evaluator,
            solar_projection_plan,
            cached_i0: None,
            #[cfg(test)]
            slot_write_allocations: 0,
        })
    }

    /// Set pre-computed per-surface irradiance for all timesteps.
    ///
    /// When set, `update()` reads from this table instead of computing Perez
    /// tilted irradiance from GHI/DNI/DHI. Use for parity testing with OCHRE
    /// (pvlib) or injecting PySAM/PVWatts data from Python.
    ///
    /// `data[step][surface_idx]` must match the surface geometry order from
    /// `build_surface_geometry()` (same as `building.boundaries` order).
    ///
    /// Every timestep must carry each PV array's orientation surface: a PV
    /// cannot step without its irradiance, so an override that lacks one is
    /// rejected here rather than failing every PV step.
    pub fn set_solar_override(
        &mut self,
        data: Vec<Vec<SurfaceIrradiance>>,
    ) -> Result<(), HaresError> {
        if data.is_empty() {
            return Err(HaresError::Dwelling(
                "a solar override needs at least one timestep".to_string(),
            ));
        }
        for &surface_id in &self.pv_surface_ids {
            check_override_carries(&data, surface_id)?;
        }
        self.solar_override = Some(data);
        Ok(())
    }

    /// Clear the solar override, reverting to built-in Perez computation.
    pub fn clear_solar_override(&mut self) {
        self.solar_override = None;
    }

    /// Returns whether a solar override is currently active.
    pub fn has_solar_override(&self) -> bool {
        self.solar_override.is_some()
    }

    /// Number of surfaces in the surface geometry array.
    pub fn surface_count(&self) -> usize {
        self.surfaces.len()
    }

    /// Surface geometry for building Python/external override data.
    pub fn surface_geometry(&self) -> &[SurfaceGeometry] {
        &self.surfaces
    }

    /// Rebuild the solar projection plan from the current surfaces and PV roof
    /// coverage. Called by every mutator of either, so the plan always derives
    /// from the live state and never holds a stale surface or coverage slot.
    fn rebuild_solar_projection_plan(&mut self) {
        self.solar_projection_plan =
            SolarProjectionPlan::build(&self.surfaces, &self.pv_roof_coverage);
    }

    /// Register a PV array orientation, which need not match an envelope
    /// boundary, as a surface to compute irradiance for. Deduplicates by
    /// `surface_id`. Rejected when an active solar override lacks it.
    pub fn register_pv_surface(&mut self, geom: SurfaceGeometry) -> Result<(), HaresError> {
        self.check_pv_surface(geom.surface_id)?;
        if !self.pv_surface_ids.contains(&geom.surface_id) {
            self.pv_surface_ids.push(geom.surface_id);
        }
        if !self
            .surfaces
            .iter()
            .any(|s| s.surface_id == geom.surface_id)
        {
            self.surfaces.push(geom);
            self.solar_irradiance_buf.reserve(1);
            self.rebuild_solar_projection_plan();
        }
        Ok(())
    }

    /// Register a PV array's orientation as the surface its irradiance is
    /// computed for: the one mapping from an equipment orientation to the
    /// geometry Perez reads. An orientation carries no area and Perez needs
    /// only the tilt and azimuth, so the surface's area is a 1 m²
    /// placeholder (a panel's collector area enters the roof shading it
    /// implies, never its own irradiance) and it is never omnidirectional:
    /// an array always states its azimuth.
    pub fn register_pv_orientation(
        &mut self,
        orientation: hares_equipment::PvOrientation,
    ) -> Result<(), HaresError> {
        self.register_pv_surface(SurfaceGeometry {
            surface_id: orientation.surface_id,
            azimuth_deg: orientation.azimuth_deg,
            tilt_deg: orientation.tilt_deg,
            area_m2: 1.0, // area irrelevant for Perez -- only orientation matters
            omni_directional: false,
            overhang: None,
        })
    }

    /// Whether a PV surface can be registered: an active solar override must
    /// carry it. Checked before a panel joins, so a refused panel leaves the
    /// dwelling as it was.
    pub fn check_pv_surface(&self, surface_id: u32) -> Result<(), HaresError> {
        match &self.solar_override {
            Some(data) => check_override_carries(data, surface_id),
            None => Ok(()),
        }
    }

    /// Drop the PV orientation surfaces no live panel reads. The envelope
    /// surfaces, the prefix fixed at construction, are never removed; only
    /// the PV surfaces appended by [`Self::register_pv_surface`] are
    /// candidates, so a removed or reoriented panel leaves no stale surface
    /// behind while an orientation another live panel still reads stays.
    /// Called after a roster change commits, so a rejected change leaves the
    /// registered surfaces as they were.
    pub fn retain_pv_surfaces(&mut self, required: &[u32]) {
        let envelope_count = self.envelope_surface_count;
        let stale: Vec<u32> = self.surfaces[envelope_count..]
            .iter()
            .map(|surface| surface.surface_id)
            .filter(|id| !required.contains(id))
            .collect();
        if !stale.is_empty() {
            self.surfaces
                .retain(|surface| !stale.contains(&surface.surface_id));
            self.rebuild_solar_projection_plan();
        }
        self.pv_surface_ids.retain(|id| required.contains(id));
    }

    /// Derive the roof shading coverage the PV attachments imply: each
    /// `(roof surface ID, capacity watts)` pair contributes its collector
    /// area over the roof's area, summed per roof.
    ///
    /// The surface ID is the roof boundary's registered envelope surface
    /// (the ID assembly registers, equal to its boundary index); an ID
    /// beyond the envelope prefix is not a roof and is ignored. This is the
    /// single derivation both assembly (`register_pv_roof_shading`) and
    /// runtime reconciliation (`reconcile_pv_roof_coverage`) read, so the
    /// initial shading and every post-roster-change shading agree.
    pub(crate) fn derive_pv_roof_coverage(
        &self,
        attachments: &[(u32, f64)],
    ) -> std::collections::HashMap<u32, f64> {
        let mut coverage = std::collections::HashMap::new();
        for &(surface_id, capacity_w) in attachments {
            let idx = surface_id as usize;
            if idx >= self.envelope_surface_count {
                continue;
            }
            let Some(roof_area) = self.surfaces.get(idx).map(|geom| geom.area_m2) else {
                continue;
            };
            if !(roof_area.is_finite() && roof_area > 0.0) {
                continue;
            }
            *coverage.entry(surface_id).or_default() +=
                capacity_w * crate::COLLECTOR_AREA_PER_W / roof_area;
        }
        coverage
    }

    /// Reject a prospective roster whose panels attach to an unknown or
    /// unmeasurable roof, or put more collector area on it than the roof has.
    /// Runs during roster planning, before commit, so the error leaves both
    /// the equipment and its current shading intact.
    pub(crate) fn validate_pv_roof_coverage(
        &self,
        attachments: &[(u32, f64)],
    ) -> Result<(), HaresError> {
        for &(surface_id, _) in attachments {
            let idx = surface_id as usize;
            if idx < self.envelope_surface_count && !self.roof_surface_ids.contains(&surface_id) {
                return Err(HaresError::Dwelling(format!(
                    "PV attaches to boundary {surface_id}, which is not a roof; \
                     roof shading requires a roof boundary"
                )));
            }
            let roof_area = if idx < self.envelope_surface_count {
                self.surfaces.get(idx).map(|geometry| geometry.area_m2)
            } else {
                None
            };
            match roof_area {
                Some(area) if area.is_finite() && area > 0.0 => {}
                Some(area) => {
                    return Err(HaresError::Dwelling(format!(
                        "PV roof surface {surface_id} has non-positive or non-finite area \
                         {area}; the roof's area is required to register its shading coverage"
                    )));
                }
                None => {
                    return Err(HaresError::Dwelling(format!(
                        "PV attaches to boundary {surface_id} which does not exist; \
                         the roof's area is required to register its shading coverage"
                    )));
                }
            }
        }
        for (surface_id, coverage) in self.derive_pv_roof_coverage(attachments) {
            if coverage > 1.0 {
                return Err(HaresError::Dwelling(format!(
                    "PV roof surface {surface_id} carries collector area above its area: \
                     the summed coverage is {coverage}; the arrays cannot shade more \
                     surface than the roof has"
                )));
            }
        }
        Ok(())
    }

    /// Replace the roof shading coverage with the one the live PV
    /// attachments imply. A roof whose last attached panel leaves drops out,
    /// and a resized panel's old coverage leaves with it, so the environment
    /// never shades a roof for equipment the roster no longer carries.
    /// Called after roster planning accepts the coverage and the change
    /// commits, so a rejected change leaves the coverage as it was.
    pub fn reconcile_pv_roof_coverage(&mut self, attachments: &[(u32, f64)]) {
        self.pv_roof_coverage = self.derive_pv_roof_coverage(attachments);
        self.rebuild_solar_projection_plan();
    }

    /// Record the fraction of a roof surface covered by PV panels.
    ///
    /// When nonzero, `update()` reduces incident solar irradiance on the
    /// corresponding envelope surface by `(1 - coverage)` to model shading.
    /// The caller guarantees the fraction: assembly derives it from the
    /// environment's shared roof-coverage derivation and a sum above 1 is
    /// its error, and runtime reconciliation derives the same map, so no
    /// clamp stands between an over-subscribed roof and the report of it.
    pub fn set_pv_roof_coverage(&mut self, surface_id: u32, fraction: f64) {
        self.pv_roof_coverage.insert(surface_id, fraction);
        self.rebuild_solar_projection_plan();
    }

    /// The registered coverage fraction of a roof surface, `None` when the
    /// surface carries none.
    #[must_use]
    pub fn pv_roof_coverage(&self, surface_id: u32) -> Option<f64> {
        self.pv_roof_coverage.get(&surface_id).copied()
    }

    /// Override the declared grid service for subsequent updates. A runtime
    /// override replaces the voltage and instantaneous frequency only:
    /// the nominal frequency is always stamped from the declared service
    /// (`base_grid`), so a disturbance cannot overwrite it.
    pub fn set_grid_override(&mut self, grid: GridState) {
        self.grid_override = Some(grid);
    }

    /// Clear any active grid override and restore the declared grid service.
    pub fn clear_grid_override(&mut self) {
        self.grid_override = None;
    }

    /// Kusuda-Achenbach ground temperature at a given depth and day of year.
    ///
    /// Uses annual climate statistics derived from weather data. More accurate
    /// than the surface ground temperature for foundation and slab boundaries.
    #[must_use]
    pub fn ground_temp_at_depth_c(&self, depth_m: f64, day_of_year: f64) -> f64 {
        hares_physics::ground::kusuda_achenbach_temp(
            depth_m,
            day_of_year,
            self.weather_evaluator.ground_t_mean_c,
            self.weather_evaluator.ground_t_amplitude_c,
            self.weather_evaluator.ground_phase_day,
            hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        )
    }

    /// Compute the schedule array index for the current timestep.
    ///
    /// The row is addressed by the table's provenance
    /// ([`ScheduleTimestampOrigin`]):
    ///
    /// - `SyntheticAnnual` (index-only or generated 365-day annual data) is
    ///   addressed by calendar date: the shared day ordinal (Feb 29 sharing
    ///   Mar 1) times the day length plus the time of day. The civil clock the
    ///   run's daylight-saving rule derives is read, so occupancy and rate
    ///   schedules follow local DST transitions; weather indexing is
    ///   unaffected, because solar position and meteorological data are
    ///   physical quantities tied to UTC, not civil time. Leap-year alignment
    ///   holds whatever the rule.
    /// - `ExplicitOffsetAware` is addressed by the exact UTC instant elapsed
    ///   from the table's first timestamp, so an RFC 3339 CSV never has DST
    ///   applied twice.
    /// - `ExplicitLocalNaive` is addressed by the local standard-time seconds
    ///   elapsed from the table's first timestamp, immune to a ResStock
    ///   `WeatherMeta` `0.0` placeholder offset.
    ///
    /// Every path addresses the table cyclically: an address past the table's
    /// span wraps to the cycle's start (the schedule-table convention; see
    /// docs/alignment/DIVERGENCES.md, "Schedule addressing is cyclic past the
    /// table's span"). An explicitly timestamped table that cannot cover the
    /// run is reported once by [`ScheduleTimeSeries::coverage_warning`]
    /// during assembly.
    ///
    /// The returned index is the sim grid's per-step row: the published
    /// `schedule_row`, which the occupant's presence and the event replay
    /// also address. An upsampled table holds its source-resolution rows,
    /// each standing for `schedule_upsample_factor` steps, so the column
    /// reads divide it once more to reach the held row (the step 3 read in
    /// `update_in_place`); the span arithmetic uses the rows' own step so
    /// the cycle covers the same seconds either representation holds.
    fn compute_schedule_idx(&self, clock: &SimClock) -> usize {
        let schedule_len = self.schedule.len();
        let row_secs = self.schedule.source_step_secs;
        let step_secs = clock.time_res.num_seconds().unsigned_abs();
        // A zero-length table, a zero row step, or a zero sim step has no
        // addressable row: the first row is the caller's only safe answer.
        if schedule_len == 0 || row_secs == 0 || step_secs == 0 {
            return 0;
        }
        // The table's total span in seconds, checked so a pathological length
        // cannot overflow the arithmetic (a non-positive span returns row 0).
        let Some(span_secs) = (schedule_len as i64)
            .checked_mul(i64::from(row_secs))
            .filter(|&span| span > 0)
        else {
            return 0;
        };

        match self.schedule.timestamp_origin {
            ScheduleTimestampOrigin::ExplicitOffsetAware => {
                let elapsed_secs = clock
                    .current_time()
                    .signed_duration_since(self.schedule.timestamps[0])
                    .num_seconds();
                elapsed_secs_to_row(elapsed_secs, span_secs, step_secs)
            }
            ScheduleTimestampOrigin::ExplicitLocalNaive => {
                let elapsed_secs = (clock.current_time().naive_local()
                    - self.schedule.timestamps[0].naive_local())
                .num_seconds();
                elapsed_secs_to_row(elapsed_secs, span_secs, step_secs)
            }
            ScheduleTimestampOrigin::SyntheticAnnual => {
                // The synthetic annual table reads the civil wall clock; a
                // fixed-date window's or an IANA zone's offset lands the read
                // on the row the civil hour names.
                let civil_secs = calendar_seconds(&self.dst_rule.civil_time(clock.current_time()));
                (civil_secs % span_secs as u64 / step_secs) as usize
            }
        }
    }
    #[must_use]
    pub fn schedule(&self) -> &ScheduleTimeSeries {
        &self.schedule
    }

    /// Mutably borrow the parsed schedule time series.
    pub fn schedule_mut(&mut self) -> &mut ScheduleTimeSeries {
        &mut self.schedule
    }

    /// The schedule rows' expansion: each held row stands for this many
    /// consecutive steps of the sim grid. The per-step schedule row divides
    /// by it to reach the held row; 1 when the rows are per-step. The
    /// build's series consumers (the unavailable-period application, the
    /// schedule injection, the premise ZIP mean) take their per-step sums
    /// and series lengths through it.
    #[must_use]
    pub fn schedule_upsample_factor(&self) -> u32 {
        self.schedule_upsample_factor
    }

    /// Zone types aligned with [`EnvironmentState::zones`].
    #[must_use]
    pub fn zone_types(&self) -> &[hares_input::hpxml::ZoneType] {
        &self.zone_types
    }

    /// Returns the schedule column index for the occupancy column, if present.
    ///
    /// The returned index can be used to look up the occupancy value from the
    /// schedule payload in [`EnvironmentState::domains`]'s schedule slot.
    /// Resolution lives in
    /// `hares_input::resolve_occupancy_column`, shared with the
    /// unknown-schedule-column check, so the check treats the column the
    /// environment reads as read.
    #[must_use]
    pub fn occupancy_column_idx(&self) -> Option<usize> {
        hares_input::resolve_occupancy_column(&self.schedule.column_index).map(|(_, idx)| idx)
    }

    /// Whether this building can supply `location`'s air: every placement
    /// defined relative to the conditioned zone needs the building's
    /// conditioned zone.
    pub fn check_ambient_location(&self, location: AmbientLocation) -> Result<(), HaresError> {
        if location.needs_conditioned_zone() && self.conditioned_zone.is_none() {
            return Err(HaresError::Dwelling(format!(
                "{location:?} air is defined relative to the conditioned zone, but the \
                 building has none"
            )));
        }
        Ok(())
    }

    /// Compute the air of exactly these scheduled-space placements each step
    /// from now on.
    pub fn set_ambient_locations(
        &mut self,
        locations: impl IntoIterator<Item = AmbientLocation>,
    ) -> Result<(), HaresError> {
        let planned = self.plan_ambient_locations(locations)?;
        self.install_ambient_locations(planned);
        Ok(())
    }

    /// The placements [`Self::set_ambient_locations`] would compute,
    /// checked against this building without changing it, for a roster
    /// change that must fail before it touches anything.
    pub fn plan_ambient_locations(
        &self,
        locations: impl IntoIterator<Item = AmbientLocation>,
    ) -> Result<Vec<AmbientLocation>, HaresError> {
        let mut wanted: Vec<AmbientLocation> = Vec::new();
        for location in locations {
            self.check_ambient_location(location)?;
            if location != AmbientLocation::OtherExterior && !wanted.contains(&location) {
                wanted.push(location);
            }
        }
        Ok(wanted)
    }

    /// Installs placements from [`Self::plan_ambient_locations`].
    pub fn install_ambient_locations(&mut self, planned: Vec<AmbientLocation>) {
        self.ambient_locations = planned;
    }

    /// The conditioned zone's air this step, for the placements that read
    /// it. A missing or non-finite zone state is a broken invariant, not a
    /// value to substitute.
    fn conditioned_air(
        &self,
        zones: &[ZoneState],
        clock: &SimClock,
    ) -> Result<MoistAir, HaresError> {
        let zone_id = self.conditioned_zone.ok_or_else(|| {
            HaresError::InvalidState(
                "scheduled-space air needs the conditioned zone, but the building has none"
                    .to_string(),
            )
        })?;
        let zone = zones.iter().find(|z| z.id == zone_id).ok_or_else(|| {
            HaresError::InvalidState(format!(
                "conditioned zone {} is missing from the environment's zone state",
                zone_id.0
            ))
        })?;
        for (value_name, value) in [
            ("conditioned zone temperature", zone.temperature_c),
            ("conditioned zone humidity ratio", zone.humidity_ratio),
        ] {
            if !value.is_finite() {
                return Err(HaresError::NanDetected {
                    step_index: clock.current_step(),
                    zone_id: Some(zone_id),
                    value_name: value_name.to_string(),
                });
            }
        }
        Ok(MoistAir {
            temperature_c: zone.temperature_c,
            humidity_ratio: zone.humidity_ratio,
        })
    }

    fn ambient_other_space_air(
        &self,
        zones: &[ZoneState],
        clock: &SimClock,
        outdoor_temp_c: f64,
        outdoor_humidity_ratio: f64,
        pressure_pa: f64,
    ) -> Result<AmbientOtherSpaceTemps, HaresError> {
        let mut air = AmbientOtherSpaceTemps::default();
        if self.ambient_locations.is_empty() {
            return Ok(air);
        }
        let outdoor = MoistAir {
            temperature_c: outdoor_temp_c,
            humidity_ratio: outdoor_humidity_ratio,
        };
        let conditioned = if self
            .ambient_locations
            .iter()
            .any(|location| location.needs_conditioned_zone())
        {
            Some(self.conditioned_air(zones, clock)?)
        } else {
            None
        };
        for &location in &self.ambient_locations {
            if let Some(slot) = air.slot_mut(location) {
                *slot = scheduled_space_air(location, conditioned, outdoor, pressure_pa);
            }
        }
        Ok(air)
    }

    /// Feed zone-state feedback into the internal zone buffer.
    ///
    /// Call this before [`Self::update_in_place`] when the caller holds a borrow on
    /// the zone slice that would conflict with a simultaneous `&mut self`. This
    /// separates zone ingestion from the environment computation so the borrow
    /// checker can see two distinct phases.
    pub fn feed_zones(&mut self, zones: &[ZoneState]) {
        if !zones.is_empty() {
            self.zones.clear();
            self.zones.extend_from_slice(zones);
        }
    }

    /// The extraterrestrial normal irradiance for `day_of_year`, memoized in
    /// the manager's one slot. The value is a pure function of the day, so a
    /// run over one day evaluates it once rather than per step, with no global
    /// state shared across managers.
    fn cached_extraterrestrial_irradiance(&mut self, day_of_year: u32) -> f64 {
        if let Some((cached_day, i0)) = self.cached_i0
            && cached_day == day_of_year
        {
            return i0;
        }
        let i0 = extraterrestrial_irradiance(day_of_year);
        self.cached_i0 = Some((day_of_year, i0));
        i0
    }

    /// Apply PV roof shading to the buffer rows by surface id. The solar
    /// override path uses this: its rows follow the override's own order, so
    /// the plan's dense coverage column (aligned with `self.surfaces`) does
    /// not apply.
    fn apply_pv_roof_coverage_by_surface_id(&mut self) {
        if self.pv_roof_coverage.is_empty() {
            return;
        }
        for irr in &mut self.solar_irradiance_buf {
            if let Some(&coverage) = self.pv_roof_coverage.get(&irr.surface_id) {
                let exposed = 1.0 - coverage;
                irr.direct_w_m2 *= exposed;
                irr.diffuse_w_m2 *= exposed;
                irr.reflected_w_m2 *= exposed;
            }
        }
    }

    /// Update `state` in-place for the current clock step, overwriting
    /// `state.zones` with the manager's own zone buffer.
    ///
    /// Reads zone temperatures from the internal buffer (populated by a prior
    /// [`Self::feed_zones`] call or the previous [`Self::update`] call). All heap-allocated
    /// fields inside `state` are cleared and refilled, reusing existing
    /// capacity and eliminating per-step allocations on the hot path. The
    /// dwelling step pipeline uses [`Self::update_in_place_preserving_zones`]
    /// instead, keeping the live zone state in `state` itself.
    pub fn update_in_place(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
    ) -> Result<(), HaresError> {
        self.update_in_place_with_weather(state, clock, None)
    }

    /// [`Self::update_in_place`] with an optional one-shot step weather tick.
    pub(crate) fn update_in_place_with_weather(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
        weather: Option<ResolvedWeatherTick>,
    ) -> Result<(), HaresError> {
        state.zones.clear();
        state.zones.extend_from_slice(&self.zones);
        self.update_in_place_inner(state, clock, weather, false)
    }

    /// Update `state` in-place for the current clock step, keeping the zone
    /// state the caller already holds in `state.zones`.
    ///
    /// Use this when the caller owns the live zone state in `state` itself
    /// (the dwelling step pipeline): the step neither copies zones out and
    /// back nor reads a stale internal buffer, and the scheduled-space air is
    /// computed from the caller's own zones. `state.zones` is seeded from the
    /// manager's internal buffer only when it is empty, so a caller that
    /// builds the state from scratch still gets zones.
    pub fn update_in_place_preserving_zones(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
    ) -> Result<(), HaresError> {
        self.update_in_place_preserving_zones_with_weather(state, clock, None)
    }

    /// [`Self::update_in_place_preserving_zones`] with an optional one-shot
    /// step weather tick: `Some` overrides one file-backed step or supplies
    /// an external-weather step; `None` reads the file or fails closed for
    /// external weather.
    pub(crate) fn update_in_place_preserving_zones_with_weather(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
        weather: Option<ResolvedWeatherTick>,
    ) -> Result<(), HaresError> {
        self.update_in_place_preserving_zones_inner(state, clock, weather, false)
    }

    /// [`Self::update_in_place_preserving_zones`] at the assembly baseline:
    /// external weather evaluates its assembly-only initial tick (or the
    /// documented baseline) and a file-backed source reads step 0.
    pub(crate) fn update_initial_in_place_preserving_zones(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
    ) -> Result<(), HaresError> {
        self.update_in_place_preserving_zones_inner(state, clock, None, true)
    }

    fn update_in_place_preserving_zones_inner(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
        weather: Option<ResolvedWeatherTick>,
        initial: bool,
    ) -> Result<(), HaresError> {
        if state.zones.is_empty() {
            state.zones.extend_from_slice(&self.zones);
        }
        self.update_in_place_inner(state, clock, weather, initial)
    }

    /// Resolve a [`WeatherTick`] with this manager's site elevation and sky
    /// model, so the caller's fail-closed preflight runs before mutation.
    pub(crate) fn resolve_weather_tick(
        &self,
        tick: &WeatherTick,
    ) -> Result<ResolvedWeatherTick, HaresError> {
        self.weather_evaluator.resolve_tick(tick)
    }

    /// Whether this manager evaluates file-free external weather.
    #[must_use]
    pub fn is_external_weather(&self) -> bool {
        self.weather_evaluator.is_external()
    }

    /// The shared step body of [`Self::update_in_place`] and
    /// [`Self::update_in_place_preserving_zones`]: everything after the zone
    /// buffer is settled. The scheduled-space air reads `state.zones`, the
    /// caller's live zones on either path.
    fn update_in_place_inner(
        &mut self,
        state: &mut EnvironmentState,
        clock: &SimClock,
        weather_tick: Option<ResolvedWeatherTick>,
        initial: bool,
    ) -> Result<(), HaresError> {
        let step = usize::try_from(clock.current_step())
            .expect("step counter exceeds usize on this target");
        let now = clock.current_time();
        let schedule_idx = self.compute_schedule_idx(clock);

        // Step 1: weather lookup and psychrometric derivations. The
        // surface-independent forcing (humidity ratio, wet bulb, enthalpy,
        // day of year, solar position, mains temperature) reads the shared
        // table when one was built for this weather and time grid, and is
        // computed per step when [`FORCE_PER_STEP_FORCING`] selects the
        // pre-table path. The evaluation is one function, the environment
        // update's and `resample_weather`'s own.
        #[cfg(feature = "profiling")]
        let forcing_started = std::time::Instant::now();
        let weather = if initial && self.weather_evaluator.is_external() {
            self.weather_evaluator.evaluate_initial(now)?
        } else {
            self.weather_evaluator
                .evaluate_with_weather(now, clock.current_step(), weather_tick)?
        };
        let outdoor_temp_c = weather.outdoor_temp_c;
        let pressure_pa = weather.pressure_kpa * 1000.0;
        let ghi = weather.ghi_w_m2;
        let dni = weather.dni_w_m2;
        let dhi = weather.dhi_w_m2;
        let day_of_year = weather.day_of_year;
        let pos = weather.solar_position;
        let solar_zenith_deg = (90.0 - pos.altitude_deg).max(0.0);
        let outdoor_humidity_ratio = weather.outdoor_humidity_ratio;
        #[cfg(feature = "profiling")]
        FORCING_NANOS.fetch_add(
            forcing_started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );

        // day_of_year is computed once (in the evaluator) and passed unchanged to solar_position(),
        // extraterrestrial_irradiance(), and the step's Perez sky. All consumers read the
        // same let-binding, so UTC-vs-civil divergence during DST transitions cannot
        // produce a split between solar geometry and irradiance computation.

        let ground_albedo = weather.ground_albedo;

        // Step 2: per-surface solar irradiance -- compute into self.solar_irradiance_buf,
        // then swap into state.weather.solar_irradiance so the old Vec's capacity is
        // returned to self.solar_irradiance_buf for reuse next step.
        self.solar_irradiance_buf.clear();
        if let Some(ref overrides) = self.solar_override {
            let idx = (step + self.weather_evaluator.start_row) % overrides.len();
            self.solar_irradiance_buf.extend_from_slice(&overrides[idx]);
            // The override rows follow the override's own surface order, so
            // the PV roof coverage is looked up by surface id rather than the
            // plan's dense column (which is aligned with `self.surfaces`).
            self.apply_pv_roof_coverage_by_surface_id();
        } else {
            // The step's sky, built once and projected onto the plan's unique
            // orientations: the same terms the per-surface calls computed,
            // with the step-invariant work hoisted out of the per-surface
            // loop. Each unique orientation evaluates once and scatters to
            // every surface that carries it, in the manager's surface order.
            let i0 = self.cached_extraterrestrial_irradiance(day_of_year);
            let sky = PerezStepSky::new(
                SkyIrradiance { ghi, dni, dhi },
                solar_zenith_deg,
                pos.azimuth_deg,
                ground_albedo,
                i0,
                self.weather_evaluator.weather_meta.elevation_m,
            );
            let plan = &mut self.solar_projection_plan;
            for (orientation, scratch) in plan
                .unique_orientations
                .iter()
                .zip(plan.orient_scratch.iter_mut())
            {
                *scratch = sky.evaluate(orientation);
            }
            for (slot, &(surface_id, orientation_idx)) in plan.surface_to_orient.iter().enumerate()
            {
                let poa = plan.orient_scratch[orientation_idx];
                let coverage = plan.pv_roof_coverage_slots[slot];
                let (direct_w_m2, diffuse_w_m2, reflected_w_m2) = if coverage != 0.0 {
                    let exposed = 1.0 - coverage;
                    (
                        poa.direct_w_m2 * exposed,
                        poa.diffuse_w_m2 * exposed,
                        poa.reflected_w_m2 * exposed,
                    )
                } else {
                    (poa.direct_w_m2, poa.diffuse_w_m2, poa.reflected_w_m2)
                };
                self.solar_irradiance_buf.push(SurfaceIrradiance {
                    surface_id,
                    direct_w_m2,
                    diffuse_w_m2,
                    reflected_w_m2,
                    angle_of_incidence_rad: poa.angle_of_incidence_rad,
                });
            }
        }

        // Swap solar irradiance buffer into state -- the previous Vec's capacity
        // flows back into self.solar_irradiance_buf for use next step.
        std::mem::swap(
            &mut state.weather.solar_irradiance,
            &mut self.solar_irradiance_buf,
        );

        // Step 3: air of the scheduled-space placements equipment occupies,
        // once per step (see `ambient_air`). Outdoor air enters every
        // placement and every envelope boundary, so a non-finite outdoor
        // dry-bulb fails the step instead of hiding behind a floor. The
        // conditioned-zone blend reads `state.zones`, the caller's live
        // zones on either update path.
        if !outdoor_temp_c.is_finite() {
            return Err(HaresError::NanDetected {
                step_index: clock.current_step(),
                zone_id: None,
                value_name: "outdoor dry-bulb".to_string(),
            });
        }
        let ambient_other_space_c = self.ambient_other_space_air(
            &state.zones,
            clock,
            outdoor_temp_c,
            outdoor_humidity_ratio,
            pressure_pa,
        )?;
        state.ambient_other_space_c = ambient_other_space_c;

        // Step 4: grid defaults / overrides. A runtime override replaces
        // the voltage and instantaneous frequency only; the declared
        // nominal frequency is always stamped from `base_grid`, so a
        // disturbance can never overwrite the service's nominal. The
        // fields are written in place (and the sub-bus vector cleared and
        // refilled into its retained capacity) so a steady-state step on a
        // single-bus or multi-bus dwelling allocates nothing here.
        let grid_source = self.grid_override.as_ref().unwrap_or(&self.base_grid);
        state.grid.voltage_pu = grid_source.voltage_pu;
        state.grid.frequency_hz = grid_source.frequency_hz;
        state.grid.nominal_frequency_hz = self.base_grid.nominal_frequency_hz;
        state.grid.island_bus_voltage_pu = grid_source.island_bus_voltage_pu;
        state.grid.main_energized_fraction = grid_source.main_energized_fraction;
        state.grid.sub_buses.clear();
        state
            .grid
            .sub_buses
            .extend_from_slice(&grid_source.sub_buses);

        // Step 5: domain slots -- the schedule and mains payloads are
        // written in place into their slots' retained vectors, so a
        // steady-state step allocates nothing here.

        // Every slot is unwritten until this step's writer fills it: the
        // solvers' upserts used to drain these entries out of the state
        // and push them back.
        #[cfg(test)]
        let alloc_before = hares_types::alloc_count::thread_allocations();
        state.domains.clear_step();

        // The schedule payload is written straight from the columns into the
        // slot's retained vector: an upsampled table holds its
        // source-resolution rows, so the per-step row divides by the
        // expansion once and every column reads the held row, the zero-order
        // hold the materialised rows carried. The direct write needs no
        // intermediate buffer and allocates nothing in steady state.
        let held_row = schedule_idx / self.schedule_upsample_factor as usize;
        let schedule_payload = state.domains.schedule.payload_mut();
        schedule_payload.clear();
        schedule_payload.extend(self.schedule.columns.iter().map(|col| col.get(held_row)));

        let mains_payload = state.domains.mains_water.payload_mut();
        mains_payload.clear();
        mains_payload.push(weather.mains_temp_c);
        state.schedule_row = Some(schedule_idx);
        // The flags carry one entry per held schedule row when unavailable
        // periods are configured; an empty vec means every step is
        // available. Any other length mismatch is a construction desync.
        state.unavailable_periods = if self.unavailable_flags.is_empty() {
            UnavailablePeriodState::default()
        } else {
            assert!(
                held_row < self.unavailable_flags.len(),
                "the unavailable-period flags cover {} schedule rows against held row {}: the flags and the schedule diverged at construction",
                self.unavailable_flags.len(),
                held_row
            );
            self.unavailable_flags[held_row]
        };
        #[cfg(test)]
        if let (Some(before), Some(after)) =
            (alloc_before, hares_types::alloc_count::thread_allocations())
        {
            self.slot_write_allocations += after.saturating_sub(before);
        }

        // Step 6: weather scalar fields, the evaluator's own evaluation.
        state.weather.outdoor_temp_c = weather.outdoor_temp_c;
        state.weather.outdoor_humidity_ratio = weather.outdoor_humidity_ratio;
        state.weather.outdoor_wet_bulb_c = weather.outdoor_wet_bulb_c;
        state.weather.outdoor_enthalpy_j_kg = weather.outdoor_enthalpy_j_kg;
        state.weather.wind_speed_m_s = weather.wind_speed_m_s;
        state.weather.wind_dir_deg = weather.wind_dir_deg;
        state.weather.ground_temp_c = weather.ground_temp_c;
        state.weather.sky_temp_c = weather.sky_temp_c;
        state.weather.pressure_kpa = weather.pressure_kpa;
        state.weather.ghi_w_m2 = ghi;
        state.weather.dni_w_m2 = dni;
        state.weather.dhi_w_m2 = dhi;
        state.weather.solar_altitude_deg = pos.altitude_deg;
        state.weather.solar_azimuth_deg = pos.azimuth_deg;
        state.weather.mains_temp_c = weather.mains_temp_c;
        #[cfg(feature = "observe")]
        {
            self.raw_mains_temp_f = weather.raw_mains_temp_f;
            self.obs_raw_day_of_year = weather.raw_day_of_year;
            // The civil ordinal, kept beside the standard-time one so a
            // daylight-saving transition's discrepancy stays diagnosable;
            // the weather's own `day_of_year` stays on standard time.
            self.obs_civil_day_of_year = self.dst_rule.civil_time(now).ordinal();
            self.obs_utc_day_of_year = weather.utc_day_of_year;
        }
        state.weather.rainfall_m = weather.rainfall_m;
        state.weather.ground_albedo = weather.ground_albedo;
        state.weather.ground_t_mean_c = weather.ground_t_mean_c;
        state.weather.ground_t_amplitude_c = weather.ground_t_amplitude_c;
        state.weather.ground_phase_day = weather.ground_phase_day;
        // The solar and mains calendar is local standard time: the evaluator's
        // `day_of_year` is the fixed-offset day, never a civil-shifted one.
        state.weather.day_of_year = day_of_year as f64;

        state.current_time = clock.current_time();
        // The step's civil offset, derived from the standard-time instant and
        // the resolved rule: zero-alloc, one offset computation per step, and
        // the single value every `EnvironmentState::civil_time()` consumer
        // reads.
        state.dst_offset_secs = self.dst_rule.offset_seconds_at(now);
        state.time_res = clock.time_res;
        state.price_signal = Default::default();
        state.electrical = Default::default();
        Ok(())
    }

    /// Update environment state for the current clock step.
    pub fn update(
        &mut self,
        clock: &SimClock,
        zone_states: &[ZoneState],
    ) -> Result<EnvironmentState, HaresError> {
        self.update_with_resolved_weather(clock, zone_states, None, false)
    }

    /// The assembly-time initial environment state: for external weather it
    /// uses the assembly-only initial tick (or baseline) and never consumes
    /// a runtime tick; for a file-backed source it is the file's step-0 read.
    pub(crate) fn update_initial(
        &mut self,
        clock: &SimClock,
        zone_states: &[ZoneState],
    ) -> Result<EnvironmentState, HaresError> {
        self.update_with_resolved_weather(clock, zone_states, None, true)
    }

    fn update_with_resolved_weather(
        &mut self,
        clock: &SimClock,
        zone_states: &[ZoneState],
        weather: Option<ResolvedWeatherTick>,
        initial: bool,
    ) -> Result<EnvironmentState, HaresError> {
        self.feed_zones(zone_states);
        let mut state = EnvironmentState {
            zones: Vec::new(),
            weather: WeatherState::default(),
            grid: self.base_grid.clone(),
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: clock.current_time(),
            time_res: clock.time_res,
            price_signal: Default::default(),
            electrical: Default::default(),
        };
        state.zones.extend_from_slice(&self.zones);
        self.update_in_place_inner(&mut state, clock, weather, initial)?;
        Ok(state)
    }

    /// The grid key this manager's forcing table was found or built under.
    #[must_use]
    pub fn forcing_key(&self) -> &ForcingKey {
        self.weather_evaluator.forcing_key()
    }

    /// The resolved weather metadata: the site's values, the leap-year
    /// rule and the header's own fields, the copy the per-step weather
    /// evaluation reads.
    #[must_use]
    pub fn weather_meta(&self) -> &WeatherMeta {
        &self.weather_evaluator.weather_meta
    }

    /// The shared surface-independent eager forcing table this manager
    /// reads, or `None` for per-step evaluation, lazy forcing blocks, or
    /// file-free external weather.
    #[must_use]
    pub fn forcing_table(&self) -> Option<&Arc<ForcingTable>> {
        self.weather_evaluator.forcing_table()
    }

    /// The lazy forcing block grid when the horizon exceeded the 32 MiB eager
    /// estimate, or `None` for eager/per-step evaluation and external weather.
    #[must_use]
    pub fn forcing_blocks(&self) -> Option<&Arc<LazyForcingBlocks>> {
        self.weather_evaluator.forcing_blocks()
    }
}

#[cfg(test)]
fn compute_mains_inputs(weather: &WeatherTimeSeries, step_secs: u32) -> (f64, f64) {
    hares_input::mains_climate_from_dry_bulb(weather.len(), step_secs, |index| {
        weather.dry_bulb_c[index]
    })
}

/// The unavailable periods' per-schedule-row flags over the manager's
/// schedule, from the parsed building's periods. Once per construction:
/// the debug log names each period's first and last flagged schedule row
/// and the equipment classes and schedule columns it gates (the
/// registry's end-use rows and the zeroed table rows).
fn unavailable_period_flags(
    building: &Building,
    schedule: &hares_input::ScheduleTimeSeries,
) -> Vec<UnavailablePeriodState> {
    let periods = &building.unavailable_periods;
    if periods.is_empty() {
        return Vec::new();
    }
    let flags = hares_input::unavailable_period_flags(schedule, periods);
    for period in periods {
        let kind_flag = |flag: &UnavailablePeriodState| match period.kind {
            hares_types::UnavailableKind::Vacancy => flag.vacancy,
            hares_types::UnavailableKind::PowerOutage => flag.power_outage,
            hares_types::UnavailableKind::NoSpaceHeating => flag.no_space_heating,
            hares_types::UnavailableKind::NoSpaceCooling => flag.no_space_cooling,
        };
        let first = flags.iter().position(kind_flag);
        let last = flags.iter().rposition(kind_flag);
        let gated_classes: Vec<&str> =
            hares_equipment::unavailable_period_gated_classes(period.kind);
        let gated_columns: Vec<&str> = hares_input::rows_zeroed_by_kind(period.kind);
        tracing::debug!(
            period = period.kind.column_name(),
            first_flagged_row = first,
            last_flagged_row = last,
            gated_equipment = ?gated_classes,
            gated_columns = ?gated_columns,
            "unavailable period gates the schedule columns and the equipment \
             classes answering to their table rows",
        );
    }
    flags
}

fn build_surface_geometry(
    building: &Building,
) -> Result<Vec<SurfaceGeometry>, EnvironmentManagerError> {
    building
        .boundaries
        .iter()
        .enumerate()
        .map(|(idx, boundary)| {
            let tilt_deg = boundary.tilt_deg.unwrap_or(90.0);
            let (azimuth_deg, omni_directional) = match boundary.azimuth_deg {
                Some(az) => (az, false),
                None => {
                    let is_exterior = boundary.exterior == hares_types::ZoneRef::Outdoor;
                    match (&boundary.boundary_type, is_exterior) {
                        (BoundaryType::Window, _) | (BoundaryType::Skylight, _) => {
                            return Err(EnvironmentManagerError::MissingAzimuth {
                                boundary_idx: idx,
                                surface_type: if matches!(
                                    boundary.boundary_type,
                                    BoundaryType::Skylight
                                ) {
                                    "Skylight"
                                } else {
                                    "Window"
                                }
                                .to_string(),
                            });
                        }
                        (BoundaryType::Wall, true) => {
                            tracing::warn!(
                                boundary_idx = idx,
                                surface_type = "Wall",
                                "wall surface has no azimuth; using omnidirectional \
                                 (azimuth-averaged) Perez model to avoid south-facing bias \
                                 — HPXML does not require azimuth on walls; this is a valid \
                                 input.  Non-solar consumers (LWR view factors, film \
                                 coefficients) default to 180° as documented in Known \
                                 Limitations"
                            );
                            (180.0, true)
                        }
                        (BoundaryType::Roof, true) => {
                            tracing::warn!(
                                boundary_idx = idx,
                                surface_type = "Roof",
                                "roof surface has no azimuth; using omnidirectional \
                                 (azimuth-averaged) Perez model — hip and flat roofs \
                                 receive solar from all azimuth angles.  Non-solar \
                                 consumers (LWR view factors, film coefficients) default \
                                 to 180° as documented in Known Limitations"
                            );
                            (180.0, true)
                        }
                        _ => {
                            // Interior surfaces (inside walls, furniture) or
                            // non-sky-facing boundaries (foundation, slab, floor,
                            // rim joist): azimuth is irrelevant for solar.
                            (180.0, false)
                        }
                    }
                }
            };
            Ok(SurfaceGeometry {
                surface_id: u32::try_from(idx).unwrap_or(u32::MAX),
                azimuth_deg,
                tilt_deg,
                area_m2: boundary.area_m2,
                omni_directional,
                overhang: effective_overhang(building, boundary),
            })
        })
        .collect()
}

/// Outdoor temperature threshold for selecting heating vs cooling setpoint
/// at initialization, matching OCHRE's Envelope.initialize_state().
const OUTDOOR_HEATING_COOLING_THRESHOLD_C: f64 = 12.0;
const DEFAULT_SETPOINT_C: f64 = 21.0;

/// The default weather state's outdoor humidity ratio (0.008 kg/kg, 55.2 %
/// RH at 20.0 °C), the fallback when a weather series is empty and the
/// outdoor value the initial zones otherwise start from is unavailable.
const DEFAULT_OUTDOOR_HUMIDITY_RATIO: f64 = 0.008;

fn initial_zones(
    building: &Building,
    outdoor_temp_c: f64,
    ground_temp_c: f64,
    initial_humidity_ratio: f64,
    start_time: DateTime<FixedOffset>,
    initial_rng: Option<ChaCha8Rng>,
    setpoint_deadband_c: Option<f64>,
) -> Result<Vec<ZoneState>, EnvironmentManagerError> {
    if building.zones.is_empty() {
        return Err(EnvironmentManagerError::NoZones);
    }
    let is_weekend = matches!(
        start_time.weekday(),
        chrono::Weekday::Sat | chrono::Weekday::Sun
    );
    let start_hour = start_time.hour() as usize;
    let multi_zone = building.is_multi_zone();
    let mut initial_rng = initial_rng;

    let zones: Vec<ZoneState> = building
        .zones
        .iter()
        .enumerate()
        .map(
            |(idx, zone)| -> Result<ZoneState, EnvironmentManagerError> {
                // Conditioned indoor zones start near their own HVAC setpoint;
                // the multi-zone path also pins other conditioned non-foundation
                // kinds. Draws follow canonical zone order so one conditioned
                // zone takes the identical first draw as the legacy path.
                // Foundations start at ground temperature and unconditioned
                // zones at outdoor temperature.
                let temp = match (zone.kind, zone.conditioning) {
                    (hares_types::SpaceKind::Foundation, _) => ground_temp_c,
                    (kind, hares_types::Conditioning::Conditioned)
                        if kind == hares_types::SpaceKind::Indoor || multi_zone =>
                    {
                        determine_initial_conditioned_temp_c(
                            building,
                            Some(zone),
                            outdoor_temp_c,
                            start_hour,
                            is_weekend,
                            &mut initial_rng,
                            setpoint_deadband_c,
                        )
                    }
                    _ => outdoor_temp_c,
                };
                let volume_m3 = zone
                    .volume_m3
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| EnvironmentManagerError::ZoneVolume {
                        zone_idx: idx,
                        zone_type: format!("{:?}", zone.kind),
                        volume_m3: zone.volume_m3,
                    })?;
                Ok(ZoneState {
                    id: ZoneId(u16::try_from(idx + 1).unwrap_or(u16::MAX)),
                    temperature_c: temp,
                    // EnergyPlus initializes every zone's humidity ratio from
                    // the outdoor air (HeatBalanceSurfaceManager.cc:2418-2419).
                    humidity_ratio: initial_humidity_ratio,
                    volume_m3,
                })
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    #[cfg(debug_assertions)]
    {
        // Free-float invariant: when no HVAC setpoints exist, conditioned-zone
        // initial temperature must match outdoor ambient within ±5 °C. Starting at
        // 21 °C (the old DEFAULT_SETPOINT_C fallback) biases multi-week thermal-mass
        // transients in heavyweight buildings. EnergyPlus ERM 26.1 requires
        // convergence to periodic steady state before results collection.
        let has_setpoints = building.heating_weekday_setpoints_c.is_some()
            || building.heating_weekend_setpoints_c.is_some()
            || building.cooling_weekday_setpoints_c.is_some()
            || building.cooling_weekend_setpoints_c.is_some()
            || building
                .zones
                .iter()
                .any(|zone| zone.heating_setpoint_c.is_some() || zone.cooling_setpoint_c.is_some());
        if !has_setpoints {
            for (idx, zone_state) in zones.iter().enumerate() {
                let zone = &building.zones[idx];
                if zone.kind == hares_types::SpaceKind::Indoor
                    && zone.conditioning == hares_types::Conditioning::Conditioned
                {
                    let delta = (zone_state.temperature_c - outdoor_temp_c).abs();
                    assert!(
                        delta <= 5.0,
                        "free-float conditioned zone {idx}: initial temp {:.2} °C differs \
                         from outdoor {:.2} °C by {delta:.2} °C (>5 °C)",
                        zone_state.temperature_c,
                        outdoor_temp_c
                    );
                }
            }
        }
    }

    Ok(zones)
}

/// Determines initial indoor temperature from HVAC setpoints and outdoor temp.
///
/// Matches OCHRE's `Envelope.initialize_state()`:
/// - outdoor > 12°C → cooling setpoint (building is in cooling mode)
/// - outdoor ≤ 12°C → heating setpoint (building is in heating mode)
/// - conditioned-zone temperature is randomized within half the deadband
///   around the selected setpoint
/// - No setpoints available → outdoor temperature (free-float zone)
///
/// `start_hour` must be in `[0, 23]` (e.g. from `chrono::DateTime::hour()`).
#[cfg(test)]
fn determine_initial_indoor_temp_c(
    building: &Building,
    outdoor_temp_c: f64,
    start_hour: usize,
    is_weekend: bool,
    initial_rng: Option<ChaCha8Rng>,
    setpoint_deadband_c: Option<f64>,
) -> f64 {
    let mut rng = initial_rng;
    determine_initial_conditioned_temp_c(
        building,
        None,
        outdoor_temp_c,
        start_hour,
        is_weekend,
        &mut rng,
        setpoint_deadband_c,
    )
}

/// Initializes one conditioned zone from its own declared setpoints when it
/// carries them, falling back to the building's start-hour profile otherwise.
/// The shared RNG draws once per conditioned zone in canonical zone order, so
/// the single-conditioned-zone path consumes exactly the same first draw.
fn determine_initial_conditioned_temp_c(
    building: &Building,
    zone: Option<&hares_input::hpxml::Zone>,
    outdoor_temp_c: f64,
    start_hour: usize,
    is_weekend: bool,
    initial_rng: &mut Option<ChaCha8Rng>,
    setpoint_deadband_c: Option<f64>,
) -> f64 {
    debug_assert!(start_hour <= 23, "start_hour out of range: {start_hour}");
    // A profile hour carrying the engine's disabled setpoint declares that
    // side off for the hour (the same value the thermostat's own
    // schedule-override path installs), so the start-hour read treats it as
    // the side's absence: an initialization at -999 °C or +999 °C is not a
    // comfort start, it is the off-state leaking into the initial condition.
    let comfort_setpoint =
        |sp: Option<f64>, disabled: f64| -> Option<f64> { sp.filter(|&value| value != disabled) };
    let profile = if is_weekend {
        (
            comfort_setpoint(
                building
                    .heating_weekend_setpoints_c
                    .as_ref()
                    .and_then(|v| v.get(start_hour).copied())
                    .or_else(|| {
                        building
                            .heating_weekday_setpoints_c
                            .as_ref()
                            .and_then(|v| v.get(start_hour).copied())
                    }),
                HEATING_DISABLED_SETPOINT_C,
            ),
            comfort_setpoint(
                building
                    .cooling_weekend_setpoints_c
                    .as_ref()
                    .and_then(|v| v.get(start_hour).copied())
                    .or_else(|| {
                        building
                            .cooling_weekday_setpoints_c
                            .as_ref()
                            .and_then(|v| v.get(start_hour).copied())
                    }),
                COOLING_DISABLED_SETPOINT_C,
            ),
        )
    } else {
        (
            comfort_setpoint(
                building
                    .heating_weekday_setpoints_c
                    .as_ref()
                    .and_then(|v| v.get(start_hour).copied())
                    .or_else(|| {
                        building
                            .heating_weekend_setpoints_c
                            .as_ref()
                            .and_then(|v| v.get(start_hour).copied())
                    }),
                HEATING_DISABLED_SETPOINT_C,
            ),
            comfort_setpoint(
                building
                    .cooling_weekday_setpoints_c
                    .as_ref()
                    .and_then(|v| v.get(start_hour).copied())
                    .or_else(|| {
                        building
                            .cooling_weekend_setpoints_c
                            .as_ref()
                            .and_then(|v| v.get(start_hour).copied())
                    }),
                COOLING_DISABLED_SETPOINT_C,
            ),
        )
    };
    let heating_sp = zone
        .and_then(|zone| zone.heating_setpoint_c)
        .map(|value| comfort_setpoint(Some(value), HEATING_DISABLED_SETPOINT_C))
        .unwrap_or(profile.0);
    let cooling_sp = zone
        .and_then(|zone| zone.cooling_setpoint_c)
        .map(|value| comfort_setpoint(Some(value), COOLING_DISABLED_SETPOINT_C))
        .unwrap_or(profile.1);

    let deadband_c = setpoint_deadband_c.unwrap_or(DEFAULT_SETPOINT_DEADBAND_C);

    let select_with_noise = |setpoint_c: f64, rng: &mut ChaCha8Rng| {
        let random_delta = (rng.random::<f64>() - 0.5) * deadband_c;
        setpoint_c + random_delta
    };

    match (heating_sp, cooling_sp) {
        (Some(h), Some(c)) => {
            // An inverted hour-0 pair (`cooling < heating`) reconciles to its
            // OpenStudio-HPXML midpoint before the outdoor-temperature rule
            // selects a side: the raw pair would start the zone above
            // `cool_turn_on` and trigger a spurious step-0 cooling call.
            let (h, c) = hares_equipment::hvac::ThermalSetpoints {
                heating_c: h,
                cooling_c: c,
            }
            .reconcile_inverted_to_midpoint()
            .map_or((h, c), |midpoint| (midpoint.heating_c, midpoint.cooling_c));
            if outdoor_temp_c > OUTDOOR_HEATING_COOLING_THRESHOLD_C {
                if let Some(rng) = initial_rng.as_mut() {
                    select_with_noise(c, rng)
                } else {
                    c
                }
            } else if let Some(rng) = initial_rng.as_mut() {
                select_with_noise(h, rng)
            } else {
                h
            }
        }
        (Some(h), None) => {
            if let Some(rng) = initial_rng.as_mut() {
                select_with_noise(h, rng)
            } else {
                h
            }
        }
        (None, Some(c)) => {
            if let Some(rng) = initial_rng.as_mut() {
                select_with_noise(c, rng)
            } else {
                c
            }
        }
        (None, None) => {
            // Free-float zone (no HVAC setpoints): start at outdoor temperature
            // rather than DEFAULT_SETPOINT_C. For heavyweight buildings the floor
            // concrete time constant can exceed 30 days; starting at 21 °C creates
            // a multi-week transient that biases annual results. EnergyPlus
            // Eng.Ref §1.2 requires zone temperatures to converge to periodic
            // steady state before results are collected.
            outdoor_temp_c
        }
    }
}

/// The engine's own per-step weather channels, exposed: one row per step
/// of the configured horizon, `Time` and the weather channels of
/// [`WeatherState`] the weather file drives, in the catalogue's names —
/// `Outdoor Dry Bulb (C)`, `Outdoor Humidity Ratio (kg/kg)`,
/// `Outdoor Pressure (kPa)`, `Wind Speed (m/s)`, `Sky Temperature (C)`,
/// `GHI (W/m2)`, `DNI (W/m2)`, `DHI (W/m2)`, `Temperature - Ground (C)`
/// and `Hot Water Mains Temperature (C)`.
///
/// The rows are the run's internal series: the evaluation is the same
/// `StepWeatherEvaluator` the environment update calls, so the exposed
/// channels match the run's own on bits. The wind direction is not one
/// of them: a direction has no mean over a period, so it is not a
/// catalogue variable.
///
/// # Errors
///
/// The weather input cannot be parsed or resampled, the timestep is not
/// a whole positive number of seconds, or a step's evaluation fails (a
/// non-finite mains input).
pub fn resample_weather(
    weather: &WeatherInput,
    site: &SiteLocation,
    config: &hares_input::SimulationConfig,
) -> Result<arrow::array::RecordBatch, HaresError> {
    use arrow::array::{Float64Array, RecordBatch, TimestampMillisecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

    if weather.is_external() {
        return Err(HaresError::InvalidState(
            "resample_weather does not support external weather (ExternalWeatherConfig): \
             external weather is stepped per tick, not resampled from a weather file"
                .to_string(),
        ));
    }
    let step_secs = u32::try_from(config.time_res.num_seconds())
        .map_err(|_| HaresError::InvalidState("the timestep exceeds u32 seconds".to_string()))?;
    if step_secs == 0 {
        return Err(HaresError::InvalidState(
            "the timestep must be a positive number of seconds".to_string(),
        ));
    }
    let steps = u64::try_from(config.duration.num_seconds())
        .map_err(|_| HaresError::InvalidState("the duration exceeds u64 seconds".to_string()))?
        / u64::from(step_secs);

    let handle = ParsedWeather::parse(weather)?;
    let file_series = handle.series().ok_or_else(|| {
        HaresError::InvalidState("ExternalWeatherConfig has no weather series".to_string())
    })?;
    // The run's simulated step count and step times: the calendar
    // mapping with the weather-year rule's Feb 29 skip inserted, the
    // same mapping the run's clock carries. The eager guard sizes the
    // eleven eight-byte output columns actually returned, not the full
    // source-year grid.
    let skip_feb29 = config.weather_year.skips_feb29(&file_series);
    let steps = if skip_feb29 {
        let end = config.start_time + config.duration;
        let skipped_secs = crate::clock::skipped_feb29_seconds(config.start_time, end);
        steps.saturating_sub(u64::try_from(skipped_secs / i64::from(step_secs)).unwrap_or(0))
    } else {
        steps
    };
    const OUTPUT_COLUMNS: usize = 11;
    let output_bytes = usize::try_from(steps)
        .ok()
        .and_then(|rows| rows.checked_mul(OUTPUT_COLUMNS * std::mem::size_of::<f64>()));
    if output_bytes.is_none_or(|bytes| bytes > hares_input::WEATHER_EAGER_LIMIT_BYTES) {
        return Err(HaresError::Io(format!(
            "the eager weather output exceeds the {} MiB limit",
            hares_input::WEATHER_EAGER_LIMIT_BYTES / (1024 * 1024)
        )));
    }
    let series = handle.resampled_grid(
        step_secs,
        config.first_hour_interpolation,
        config.start_time.naive_local(),
        config.weather_year,
    )?;
    let mut evaluator = StepWeatherEvaluator::new(
        series,
        file_series,
        config.weather_year,
        Some(site),
        step_secs,
        config.start_time,
        config.first_hour_interpolation,
        // The horizon the run's own table is sized to: the run's own
        // steps.
        Some(steps),
        Some(&handle),
    )
    .map_err(|err| match err {
        StepWeatherError::Manager(manager_error) => HaresError::Io(manager_error.to_string()),
        StepWeatherError::EmptyWeather => {
            HaresError::InvalidState("the weather series is empty".to_string())
        }
        StepWeatherError::Hares(hares_error) => hares_error,
    })?;

    // The channels, in the catalogue's order: the row plan's order.
    let mut time = Vec::with_capacity(steps as usize);
    let mut outdoor_temp = Vec::with_capacity(steps as usize);
    let mut humidity_ratio = Vec::with_capacity(steps as usize);
    let mut pressure = Vec::with_capacity(steps as usize);
    let mut wind_speed = Vec::with_capacity(steps as usize);
    let mut sky_temp = Vec::with_capacity(steps as usize);
    let mut ghi = Vec::with_capacity(steps as usize);
    let mut dni = Vec::with_capacity(steps as usize);
    let mut dhi = Vec::with_capacity(steps as usize);
    let mut ground_temp = Vec::with_capacity(steps as usize);
    let mut mains_temp = Vec::with_capacity(steps as usize);

    for step in 0..steps {
        let now = evaluator.time_at(step);
        let weather = evaluator.evaluate(now, step)?;
        // The Time column: the step's naive local wall clock, the same
        // convention the report's Time column carries (the wall-clock
        // digits, read as UTC epoch milliseconds).
        time.push(now.naive_local().and_utc().timestamp_millis());
        outdoor_temp.push(weather.outdoor_temp_c);
        humidity_ratio.push(weather.outdoor_humidity_ratio);
        pressure.push(weather.pressure_kpa);
        wind_speed.push(weather.wind_speed_m_s);
        sky_temp.push(weather.sky_temp_c);
        ghi.push(weather.ghi_w_m2);
        dni.push(weather.dni_w_m2);
        dhi.push(weather.dhi_w_m2);
        ground_temp.push(weather.ground_temp_c);
        mains_temp.push(weather.mains_temp_c);
    }

    let null = false;
    let schema = Schema::new(vec![
        Field::new(
            "Time",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            null,
        ),
        Field::new("Outdoor Dry Bulb (C)", DataType::Float64, null),
        Field::new("Outdoor Humidity Ratio (kg/kg)", DataType::Float64, null),
        Field::new("Outdoor Pressure (kPa)", DataType::Float64, null),
        Field::new("Wind Speed (m/s)", DataType::Float64, null),
        Field::new("Sky Temperature (C)", DataType::Float64, null),
        Field::new("GHI (W/m2)", DataType::Float64, null),
        Field::new("DNI (W/m2)", DataType::Float64, null),
        Field::new("DHI (W/m2)", DataType::Float64, null),
        Field::new("Temperature - Ground (C)", DataType::Float64, null),
        Field::new("Hot Water Mains Temperature (C)", DataType::Float64, null),
    ]);
    let batch = RecordBatch::try_new(
        std::sync::Arc::new(schema),
        vec![
            std::sync::Arc::new(TimestampMillisecondArray::from(time)),
            std::sync::Arc::new(Float64Array::from(outdoor_temp)),
            std::sync::Arc::new(Float64Array::from(humidity_ratio)),
            std::sync::Arc::new(Float64Array::from(pressure)),
            std::sync::Arc::new(Float64Array::from(wind_speed)),
            std::sync::Arc::new(Float64Array::from(sky_temp)),
            std::sync::Arc::new(Float64Array::from(ghi)),
            std::sync::Arc::new(Float64Array::from(dni)),
            std::sync::Arc::new(Float64Array::from(dhi)),
            std::sync::Arc::new(Float64Array::from(ground_temp)),
            std::sync::Arc::new(Float64Array::from(mains_temp)),
        ],
    )
    .map_err(|err| HaresError::Io(format!("the weather batch failed to build: {err}")))?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, FixedOffset, TimeZone};
    use hares_input::WeatherDstDates;
    use hares_input::WeatherYear;
    use hares_input::hpxml::building::XmlNode;
    use hares_input::hpxml::{Boundary, BoundaryType, Site, Window, Zone};
    use hares_input::schedule::ScheduleColumn;
    use hares_physics::psychrometrics::wet_bulb_from_humidity_ratio;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc as StdArc;

    use super::tracing_capture::WarningCapture;

    /// Two managers over one parsed weather, differing only in
    /// `weather_year`, hold different forcing tables: the rule changes
    /// which records a step reads, so it joins the forcing key and the
    /// two constructions never share one table.
    #[test]
    fn forcing_key_differs_by_weather_year() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let weather_path = repo.join("tests/fixtures/weather/G0600770_restamped_2020.csv");
        let handle = ParsedWeather::parse(&hares_input::WeatherInput::Path(weather_path))
            .expect("the weather parses");
        let step_secs = 3600u32;
        let start = FixedOffset::west_opt(6 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2020, 6, 1, 0, 0, 0)
            .single()
            .expect("start");
        let mut tables = Vec::new();
        for year in [WeatherYear::Typical, WeatherYear::Actual] {
            let options = EnvironmentInitOptions {
                weather_year: year,
                horizon_steps: Some(24),
                ..EnvironmentInitOptions::default()
            };
            let manager = EnvironmentManager::new_shared(
                &handle,
                schedule_series(),
                &building(Some(21.0)),
                std::time::Duration::from_secs(u64::from(step_secs)),
                start,
                &SiteLocation {
                    latitude_deg: 43.0,
                    longitude_deg: -89.0,
                    elevation_m: 300.0,
                    utc_offset_h: -6.0,
                    latitude_source: hares_input::FieldSource::WeatherFile,
                    longitude_source: hares_input::FieldSource::WeatherFile,
                    elevation_source: hares_input::FieldSource::WeatherFile,
                    utc_offset_source: hares_input::FieldSource::WeatherFile,
                },
                options,
            )
            .expect("the manager builds over the actual 2020 file");
            let table = manager
                .forcing_table()
                .expect("the forcing table was built")
                .clone();
            tables.push(table);
        }
        assert!(
            !StdArc::ptr_eq(&tables[0], &tables[1]),
            "two grids differing only in weather_year hold different tables"
        );
    }

    /// An omitted horizon sizes the forcing table to the resampled weather
    /// grid, so a direct manager construction retains eager evaluation across
    /// the whole series rather than falling back after its first step.
    #[test]
    fn default_forcing_horizon_covers_the_weather_grid() {
        let manager = EnvironmentManager::new(
            daily_weather(2),
            hourly_schedule(48),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("the manager builds with the default horizon");
        assert_eq!(manager.forcing_key().horizon_steps, 48);
        assert_eq!(manager.forcing_table().expect("eager forcing").len(), 48);
    }

    /// The forcing row's `weather_row_idx` is exactly the row the per-step
    /// calendar-date addressing resolves: the table stores what
    /// `WeatherAddressing::record_at` plus the record layout produce for each
    /// step. The cases span a typical leap-year skip, a weather wrap, a
    /// leap-year file, and an actual-year file, and the synthetic series'
    /// wind-speed column names its own row, so a step that read any other
    /// row would publish the wrong wind speed.
    #[test]
    fn forcing_weather_row_idx_matches_the_calendar_addressing() {
        let synthetic = [
            (
                "typical leap-year skip",
                row_indexed_weather(365),
                utc_offset().with_ymd_and_hms(2024, 2, 27, 0, 0, 0).unwrap(),
            ),
            (
                "typical weather wrap",
                row_indexed_weather(365),
                utc_offset()
                    .with_ymd_and_hms(2023, 12, 30, 0, 0, 0)
                    .unwrap(),
            ),
            (
                "leap-year file",
                row_indexed_weather(366),
                utc_offset().with_ymd_and_hms(2024, 2, 27, 0, 0, 0).unwrap(),
            ),
        ];
        for (name, weather, start) in synthetic {
            let mut manager = EnvironmentManager::new_with_options(
                weather,
                hourly_schedule(120),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                EnvironmentInitOptions {
                    horizon_steps: Some(120),
                    ..EnvironmentInitOptions::default()
                },
            )
            .expect("manager");
            assert_weather_row_idx_parity(&mut manager, name);
        }

        // An actual-year file: the stored index must equal the hash-addressed
        // record the per-step path resolves, never a typical-calendar one.
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let handle = ParsedWeather::parse(&hares_input::WeatherInput::Path(
            repo.join("tests/fixtures/weather/G0600770_restamped_2020.csv"),
        ))
        .expect("the weather parses");
        let start = FixedOffset::west_opt(6 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2020, 6, 1, 0, 0, 0)
            .single()
            .expect("start");
        let mut manager = EnvironmentManager::new_shared(
            &handle,
            hourly_schedule(48),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            &SiteLocation {
                latitude_deg: 43.0,
                longitude_deg: -89.0,
                elevation_m: 300.0,
                utc_offset_h: -6.0,
                latitude_source: hares_input::FieldSource::WeatherFile,
                longitude_source: hares_input::FieldSource::WeatherFile,
                elevation_source: hares_input::FieldSource::WeatherFile,
                utc_offset_source: hares_input::FieldSource::WeatherFile,
            },
            EnvironmentInitOptions {
                weather_year: WeatherYear::Actual,
                horizon_steps: Some(48),
                ..EnvironmentInitOptions::default()
            },
        )
        .expect("the manager builds over the actual 2020 file");
        assert_weather_row_idx_parity(&mut manager, "actual-year file");
    }

    /// Sub-hourly steps read their slot inside an hourly record's interpolated
    /// block, and multi-hour steps read the downsampled row. Expected values
    /// come straight from the original hourly fixture, independently of the
    /// evaluator's own layout mapping; the per-step evaluator is the parity
    /// oracle for the remaining weather channels. A mid-hour start exercises
    /// the interpolation's within-hour offset.
    #[test]
    fn forcing_weather_row_idx_matches_resampled_layouts() {
        for (name, step_secs, start) in [
            (
                "interpolated hourly weather",
                900,
                utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 30, 0).unwrap(),
            ),
            (
                "downsampled hourly weather",
                7200,
                utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            ),
        ] {
            let source = row_indexed_weather(365);
            let hourly_wind = source.wind_speed_m_s.clone();
            let mut manager = EnvironmentManager::new_with_options(
                source,
                hourly_schedule(120),
                &building(Some(21.0)),
                StdDuration::from_secs(step_secs),
                start,
                EnvironmentInitOptions {
                    horizon_steps: Some(120),
                    ..EnvironmentInitOptions::default()
                },
            )
            .expect("manager");
            let table = Arc::clone(manager.forcing_table().expect("the table built"));
            let evaluator = &mut manager.weather_evaluator;
            let mut per_step = evaluator.clone();
            per_step.set_forcing_mode_per_step();

            for step in 0..table.len() {
                let now = evaluator.time_at(step as u64);
                let record = now.ordinal0() as usize * 24 + now.hour() as usize;
                let (expected_row, expected_wind) = match step_secs {
                    900 => {
                        let row_in_hour =
                            (now.minute() as usize * 60 + now.second() as usize) / 900;
                        let weight = (row_in_hour + 1) as f64 / 4.0;
                        // The default first-hour rule uses hour 24 of the
                        // run's first day; later hours use the previous row.
                        let previous = if record == 0 { 23 } else { record - 1 };
                        (
                            record * 4 + row_in_hour,
                            hourly_wind[previous] * (1.0 - weight) + hourly_wind[record] * weight,
                        )
                    }
                    7200 => {
                        let row = record / 2;
                        (row, (hourly_wind[row * 2] + hourly_wind[row * 2 + 1]) / 2.0)
                    }
                    _ => unreachable!("the case table selects the layout"),
                };
                assert_eq!(
                    table.row(step).weather_row_idx as usize,
                    expected_row,
                    "{name}: step {step} stored the wrong resampled row"
                );
                let actual = evaluator.evaluate(now, step as u64).expect("evaluate");
                assert_eq!(
                    actual.wind_speed_m_s.to_bits(),
                    expected_wind.to_bits(),
                    "{name}: step {step} published weather from the wrong source rows"
                );
                let fallback = per_step.evaluate(now, step as u64).expect("per-step");
                assert_step_weather_bits_equal(&actual, &fallback, name);
            }
        }
    }

    /// Asserts every forcing row's `weather_row_idx` equals the row the
    /// per-step calendar-date addressing resolves, and that the evaluated
    /// step reads the wind speed of that stored row.
    fn assert_weather_row_idx_parity(manager: &mut EnvironmentManager, context: &str) {
        let table = Arc::clone(manager.forcing_table().expect("the table built"));
        let eval = &mut manager.weather_evaluator;
        assert!(!table.is_empty(), "{context}: the table holds rows");
        for step in 0..table.len() {
            let now = eval.time_at(step as u64);
            let row = table.row(step);
            assert!(
                eval.forcing_row(now, step)
                    .expect("the forcing lookup")
                    .is_some(),
                "{context}: step {step} must be a forcing hit so the stored row index is exercised"
            );
            let expected = eval
                .row_at(now.naive_local())
                .expect("the step is addressable");
            assert_eq!(
                row.weather_row_idx as usize, expected,
                "{context}: step {step} stored row index disagrees with the calendar addressing"
            );
            let weather = eval.evaluate(now, step as u64).expect("evaluate");
            let stored_wind = eval
                .file_weather()
                .get(WeatherField::WindSpeedMS, row.weather_row_idx as usize);
            assert_eq!(
                weather.wind_speed_m_s.to_bits(),
                stored_wind.to_bits(),
                "{context}: step {step} read weather row {} instead of the stored row",
                weather.wind_speed_m_s
            );
        }
    }

    /// A forcing miss recomputes every weather channel from the caller's
    /// clock, both past the table's horizon and when its time base diverges.
    /// The independent oracle is the same evaluator with no table, so a hit
    /// that incorrectly reuses the stored row fails by comparison.
    #[test]
    fn forcing_misses_use_the_clocks_own_calendar_addressing() {
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new_with_options(
            row_indexed_weather(365),
            hourly_schedule(120),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            EnvironmentInitOptions {
                horizon_steps: Some(2),
                ..EnvironmentInitOptions::default()
            },
        )
        .expect("manager");
        let evaluator = &mut manager.weather_evaluator;
        let mut per_step = evaluator.clone();
        per_step.set_forcing_mode_per_step();

        for (name, step, now) in [
            ("past the forcing horizon", 2, evaluator.time_at(2)),
            (
                "a divergent clock time base",
                1,
                evaluator.time_at(1) + Duration::hours(1),
            ),
        ] {
            assert!(
                evaluator
                    .forcing_row(now, step)
                    .expect("the forcing lookup")
                    .is_none(),
                "{name}: the case must miss the forcing table"
            );
            let actual = evaluator.evaluate(now, step as u64).expect("evaluate");
            let expected = per_step.evaluate(now, step as u64).expect("per-step");
            assert_step_weather_bits_equal(&actual, &expected, name);
        }
    }

    /// Compares every evaluated weather field by value bits, including the
    /// observe-only diagnostics when that feature is active.
    fn assert_step_weather_bits_equal(actual: &StepWeather, expected: &StepWeather, context: &str) {
        for (name, actual, expected) in [
            (
                "outdoor_temp_c",
                actual.outdoor_temp_c,
                expected.outdoor_temp_c,
            ),
            (
                "outdoor_humidity_ratio",
                actual.outdoor_humidity_ratio,
                expected.outdoor_humidity_ratio,
            ),
            (
                "outdoor_wet_bulb_c",
                actual.outdoor_wet_bulb_c,
                expected.outdoor_wet_bulb_c,
            ),
            (
                "outdoor_enthalpy_j_kg",
                actual.outdoor_enthalpy_j_kg,
                expected.outdoor_enthalpy_j_kg,
            ),
            (
                "wind_speed_m_s",
                actual.wind_speed_m_s,
                expected.wind_speed_m_s,
            ),
            ("wind_dir_deg", actual.wind_dir_deg, expected.wind_dir_deg),
            (
                "ground_temp_c",
                actual.ground_temp_c,
                expected.ground_temp_c,
            ),
            ("sky_temp_c", actual.sky_temp_c, expected.sky_temp_c),
            ("pressure_kpa", actual.pressure_kpa, expected.pressure_kpa),
            ("ghi_w_m2", actual.ghi_w_m2, expected.ghi_w_m2),
            ("dni_w_m2", actual.dni_w_m2, expected.dni_w_m2),
            ("dhi_w_m2", actual.dhi_w_m2, expected.dhi_w_m2),
            ("rainfall_m", actual.rainfall_m, expected.rainfall_m),
            (
                "ground_albedo",
                actual.ground_albedo,
                expected.ground_albedo,
            ),
            ("mains_temp_c", actual.mains_temp_c, expected.mains_temp_c),
            (
                "ground_t_mean_c",
                actual.ground_t_mean_c,
                expected.ground_t_mean_c,
            ),
            (
                "ground_t_amplitude_c",
                actual.ground_t_amplitude_c,
                expected.ground_t_amplitude_c,
            ),
            (
                "ground_phase_day",
                actual.ground_phase_day,
                expected.ground_phase_day,
            ),
            (
                "solar_altitude_deg",
                actual.solar_position.altitude_deg,
                expected.solar_position.altitude_deg,
            ),
            (
                "solar_azimuth_deg",
                actual.solar_position.azimuth_deg,
                expected.solar_position.azimuth_deg,
            ),
        ] {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{context}: {name} differs"
            );
        }
        assert_eq!(actual.day_of_year, expected.day_of_year, "{context}: day");
        #[cfg(feature = "observe")]
        {
            assert_eq!(actual.raw_day_of_year, expected.raw_day_of_year);
            assert_eq!(actual.utc_day_of_year, expected.utc_day_of_year);
            assert_eq!(
                actual.raw_mains_temp_f.to_bits(),
                expected.raw_mains_temp_f.to_bits()
            );
        }
    }

    /// Compares a forcing table row's fields to the per-step evaluation's
    /// own, on value bits.
    fn assert_forcing_row_matches_step(row: &ForcingRow, step: &StepWeather, context: &str) {
        for (name, actual, expected) in [
            (
                "humidity_ratio",
                row.humidity_ratio,
                step.outdoor_humidity_ratio,
            ),
            ("wet_bulb_c", row.wet_bulb_c, step.outdoor_wet_bulb_c),
            (
                "enthalpy_j_kg",
                row.enthalpy_j_kg,
                step.outdoor_enthalpy_j_kg,
            ),
            (
                "solar_altitude_deg",
                row.solar_altitude_deg,
                step.solar_position.altitude_deg,
            ),
            (
                "solar_azimuth_deg",
                row.solar_azimuth_deg,
                step.solar_position.azimuth_deg,
            ),
            ("mains_temp_c", row.mains_temp_c, step.mains_temp_c),
        ] {
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "{context}: {name} differs"
            );
        }
        assert_eq!(
            row.day_of_year, step.day_of_year,
            "{context}: day_of_year differs"
        );
        #[cfg(feature = "observe")]
        {
            assert_eq!(
                row.raw_day_of_year, step.raw_day_of_year,
                "{context}: raw_day_of_year differs"
            );
            assert_eq!(
                row.utc_day_of_year, step.utc_day_of_year,
                "{context}: utc_day_of_year differs"
            );
        }
    }

    /// A manager over an hourly synthetic weather on the given horizon,
    /// built the way the forcing tests build theirs.
    fn hourly_environment(
        weather: WeatherTimeSeries,
        horizon_steps: u64,
        start: DateTime<FixedOffset>,
    ) -> Result<EnvironmentManager, EnvironmentManagerError> {
        EnvironmentManager::new_with_options(
            weather,
            hourly_schedule(horizon_steps as usize),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            EnvironmentInitOptions {
                horizon_steps: Some(horizon_steps),
                ..EnvironmentInitOptions::default()
            },
        )
    }

    /// The forcing table and the per-step path agree bit for bit across
    /// six-year runs that cross the 2024 and 2028 Feb 29 cutoffs, for both
    /// 365-day and 366-day synthetic series. Both cases have empty record
    /// stamps (`daily_weather` sets `series.stamps = Vec::new()`), so both
    /// exercise the `skip_feb29 = true` path with precomputed Feb 29 cutoffs,
    /// hoisted solar geometry, and the day-of-year mains cache across
    /// multiple year boundaries; the non-skip actual-year path is covered by
    /// `crates/hares-core/tests/forcing_table.rs::forcing_table_run_equals_uncached_run_subhourly_actual_year`.
    #[test]
    fn forcing_table_matches_per_step_across_leap_year_boundaries() {
        for (name, days, start) in [
            (
                "365-day series across leap boundaries",
                365usize,
                utc_offset()
                    .with_ymd_and_hms(2023, 12, 30, 0, 0, 0)
                    .unwrap(),
            ),
            (
                "366-day series across leap boundaries",
                366usize,
                utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            ),
        ] {
            let horizon_steps = 6u64 * 365 * 24;
            let manager = hourly_environment(row_indexed_weather(days), horizon_steps, start)
                .expect("manager");
            let evaluator = &manager.weather_evaluator;
            let mut per_step = evaluator.clone();
            per_step.set_forcing_mode_per_step();
            let table = manager.forcing_table().expect("the table built");
            assert_eq!(
                table.len(),
                horizon_steps as usize,
                "{name}: the table holds the horizon"
            );
            for step in 0..table.len() {
                let now = evaluator.time_at(step as u64);
                let row = table.row(step);
                let expected_row = evaluator
                    .row_at(now.naive_local())
                    .expect("the step is addressable");
                assert_eq!(
                    row.weather_row_idx as usize, expected_row,
                    "{name}: step {step} stored the wrong weather row"
                );
                let expected = per_step.evaluate(now, step as u64).expect("per-step");
                assert_forcing_row_matches_step(row, &expected, name);
            }
        }
    }

    /// An out-of-calibration mains day keeps warning on every step of the
    /// table build, exactly as the per-step path does: the day cache
    /// bypasses out-of-range days rather than silencing the model's
    /// warning. A hot synthetic weather (annual mean 50 °C) drives the raw
    /// mains temperature above the 104 °F calibration maximum every step.
    #[test]
    fn forcing_table_preserves_out_of_range_mains_warnings() {
        const NEEDLE: &str = "outside calibrated range";
        let mut weather = daily_weather(365);
        weather.dry_bulb_c = vec![50.0; weather.dry_bulb_c.len()];
        let horizon_steps = 48u64;

        let build_capture = WarningCapture::new(NEEDLE);
        let manager;
        let build_count;
        {
            let _guard = build_capture.install();
            manager = hourly_environment(
                weather,
                horizon_steps,
                utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
            )
            .expect("manager");
            build_count = build_capture.count();
        }

        let step_capture = WarningCapture::new(NEEDLE);
        let step_count;
        {
            let _guard = step_capture.install();
            let evaluator = &manager.weather_evaluator;
            let mut per_step = evaluator.clone();
            per_step.set_forcing_mode_per_step();
            for step in 0..horizon_steps {
                let now = evaluator.time_at(step);
                per_step.evaluate(now, step).expect("per-step");
            }
            step_count = step_capture.count();
        }

        assert!(build_count > 0, "the hot weather must warn on the build");
        assert_eq!(
            build_count, step_count,
            "the table build must warn on the same steps the per-step path does"
        );
        assert_eq!(build_count, horizon_steps as usize, "one warning per step");
    }

    /// A step whose mains computation fails propagates the underlying
    /// physics error out of the forcing build rather than caching a default
    /// or a previous day's success. A 100 °C annual mean drives the mains
    /// model above the liquid-water range, so the build fails on its first
    /// step.
    #[test]
    fn forcing_table_propagates_mains_errors_without_caching() {
        let mut weather = daily_weather(365);
        weather.dry_bulb_c = vec![100.0; weather.dry_bulb_c.len()];
        let error = hourly_environment(
            weather,
            48,
            utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        )
        .expect_err("the forcing build must fail on the out-of-range mains temperature");
        let EnvironmentManagerError::Forcing(HaresError::Physics(message)) = error else {
            panic!("expected a physics error, got {error:?}");
        };
        assert!(
            message.contains("outside liquid water range"),
            "the underlying mains error must reach the caller, got: {message}"
        );
    }

    /// An elevation-derived series evaluates at the ISA pressure of the
    /// resolved site elevation, not its parse-time sea-level placeholder: the
    /// step's pressure and the humidity ratio derived from it both move to
    /// the resolved value, and the shared raw series is never mutated.
    #[test]
    fn elevation_derived_pressure_uses_the_resolved_site_elevation() {
        let series = Arc::new(elevation_derived_weather(365));
        let site = test_site(1609.344);
        let mut evaluator = evaluator_over(&series, Some(&site), 3600, 24);
        let resolved_kpa = hares_physics::air_properties::standard_pressure_kpa(1609.344);
        assert_ne!(
            resolved_kpa.to_bits(),
            hares_physics::air_properties::standard_pressure_kpa(0.0).to_bits(),
            "the case must move the pressure off the sea-level placeholder"
        );

        let step = evaluator.evaluate(ts(0), 0).expect("the step evaluates");
        assert_eq!(step.pressure_kpa.to_bits(), resolved_kpa.to_bits());
        let expected_ratio = humidity_ratio_from_tdp(10.0, resolved_kpa * 1000.0);
        assert_eq!(
            step.outdoor_humidity_ratio.to_bits(),
            expected_ratio.to_bits()
        );
        assert_eq!(
            series.pressure_kpa[0].to_bits(),
            hares_physics::air_properties::standard_pressure_kpa(0.0).to_bits(),
            "the shared raw series keeps its parse-time placeholder"
        );
    }

    /// Site-resolved pressure reads add no allocation to either the forcing
    /// table hit or the per-step fallback.
    #[test]
    fn elevation_derived_evaluation_allocates_nothing_per_step() {
        use hares_types::alloc_count::thread_allocations;

        std::hint::black_box(Box::new(0u8));
        let series = Arc::new(elevation_derived_weather(365));
        let site = test_site(1609.344);
        let mut evaluator = evaluator_over(&series, Some(&site), 3600, 24);
        let mut per_step = evaluator.clone();
        per_step.set_forcing_mode_per_step();

        for evaluator in [&mut evaluator, &mut per_step] {
            for step in 0..3u64 {
                let now = evaluator.time_at(step);
                evaluator.evaluate(now, step).expect("warm-up step");
            }
            let before = thread_allocations().expect("the test counting allocator is installed");
            for step in 3..7u64 {
                let now = evaluator.time_at(step);
                evaluator.evaluate(now, step).expect("measured step");
            }
            let after = thread_allocations().expect("the test counting allocator is installed");
            assert_eq!(after - before, 0, "the pressure read must stay scalar");
        }
    }

    /// Lazy weather and forcing block hits return stack values without
    /// allocating on the steady-state step path.
    #[test]
    fn lazy_block_cache_hits_allocate_nothing_per_step() {
        use hares_types::alloc_count::thread_allocations;

        std::hint::black_box(Box::new(0u8));
        let series = Arc::new(row_indexed_weather(365));
        let mut evaluator = evaluator_over(&series, None, 1, 7 * 86_400);
        assert!(evaluator.file_weather().is_hourly_blocks());
        assert!(matches!(evaluator.file_forcing(), ForcingMode::Lazy(_)));
        for step in 0..3u64 {
            let now = evaluator.time_at(step);
            evaluator
                .evaluate(now, step)
                .expect("warm-up step builds both blocks");
        }

        let before = thread_allocations().expect("the test counting allocator is installed");
        for step in 3..7u64 {
            let now = evaluator.time_at(step);
            evaluator
                .evaluate(now, step)
                .expect("measured step hits both blocks");
        }
        let after = thread_allocations().expect("the test counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "weather and forcing cache hits must not allocate"
        );
    }

    /// An explicit pressure series keeps its per-row column bitwise even when
    /// the resolved site elevation differs: only an elevation-derived series
    /// is superseded.
    #[test]
    fn explicit_pressure_ignores_the_resolved_site_elevation() {
        let series = Arc::new(weather_series());
        let site = test_site(3000.0);
        let mut evaluator = evaluator_over(&series, Some(&site), 3600, 24);
        let step = evaluator.evaluate(ts(0), 0).expect("the step evaluates");
        assert_eq!(
            step.pressure_kpa.to_bits(),
            series.pressure_kpa[0].to_bits(),
            "an explicit row stays authoritative"
        );
        assert_eq!(
            evaluator.pressure_kpa_at_checked(series.len()),
            None,
            "an out-of-range explicit read retains the checked fallback"
        );
    }

    /// The evaluator rejects an unphysical resolved elevation fail-closed for
    /// either pressure provenance, and the physical boundaries succeed.
    #[test]
    fn evaluator_rejects_unphysical_resolved_elevation() {
        for pressure_source in [PressureSource::Explicit, PressureSource::ElevationDerived] {
            let mut series = elevation_derived_weather(365);
            series.meta.pressure_source = pressure_source;
            let series = Arc::new(series);
            for elevation_m in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -500.1, 9000.1] {
                let site = test_site(elevation_m);
                let grid = Arc::new(
                    ResampledWeather::resample(
                        Arc::clone(&series),
                        3600,
                        hares_input::FirstHour::default(),
                        ts(0).naive_local(),
                        WeatherYear::Typical,
                    )
                    .expect("the grid resamples"),
                );
                let error = StepWeatherEvaluator::new(
                    grid,
                    Arc::clone(&series),
                    WeatherYear::Typical,
                    Some(&site),
                    3600,
                    ts(0),
                    hares_input::FirstHour::default(),
                    Some(24),
                    None,
                )
                .expect_err("an unphysical elevation must fail closed");
                assert!(
                    matches!(
                        error,
                        StepWeatherError::Manager(EnvironmentManagerError::InvalidElevation { .. })
                    ),
                    "expected InvalidElevation for {pressure_source:?} at {elevation_m}, got {error:?}"
                );
                assert!(
                    error.to_string().contains(&elevation_m.to_string()),
                    "the error must name the elevation {elevation_m}, got: {error}"
                );
            }
            for elevation_m in [-500.0, -86.0, 9000.0] {
                let site = test_site(elevation_m);
                evaluator_over(&series, Some(&site), 3600, 24);
            }
        }

        // With no separate site resolution, the series' own elevation is the
        // resolved value and must face the same check.
        let mut series = weather_series();
        series.meta.elevation_m = f64::NAN;
        let series = Arc::new(series);
        let error = evaluator_over_result(&series, None, 3600, 24)
            .expect_err("an unphysical series elevation must fail closed");
        assert!(matches!(
            error,
            StepWeatherError::Manager(EnvironmentManagerError::InvalidElevation { .. })
        ));
    }

    /// The evaluator rejects non-finite or out-of-range latitude, longitude,
    /// and UTC offset fail-closed for both site-resolved and series-metadata
    /// paths, while accepting physical boundary values.
    #[test]
    fn evaluator_rejects_unphysical_resolved_coordinates_and_utc_offset() {
        let series = Arc::new(weather_series());
        let base_site = test_site(1609.344);

        for latitude_deg in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -200.0, 95.0] {
            let site = SiteLocation {
                latitude_deg,
                ..base_site
            };
            let error = evaluator_over_result(&series, Some(&site), 3600, 24)
                .expect_err("an unphysical latitude must fail closed");
            assert!(
                matches!(
                    error,
                    StepWeatherError::Manager(EnvironmentManagerError::InvalidLatitude { .. })
                ),
                "expected InvalidLatitude for {latitude_deg}, got {error:?}"
            );
            assert!(
                error.to_string().contains(&latitude_deg.to_string()),
                "the error must name latitude {latitude_deg}, got: {error}"
            );
        }

        for longitude_deg in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -200.0, 200.0] {
            let site = SiteLocation {
                longitude_deg,
                ..base_site
            };
            let error = evaluator_over_result(&series, Some(&site), 3600, 24)
                .expect_err("an unphysical longitude must fail closed");
            assert!(
                matches!(
                    error,
                    StepWeatherError::Manager(EnvironmentManagerError::InvalidLongitude { .. })
                ),
                "expected InvalidLongitude for {longitude_deg}, got {error:?}"
            );
            assert!(
                error.to_string().contains(&longitude_deg.to_string()),
                "the error must name longitude {longitude_deg}, got: {error}"
            );
        }

        for utc_offset_h in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -15.0, 20.0] {
            let site = SiteLocation {
                utc_offset_h,
                ..base_site
            };
            let error = evaluator_over_result(&series, Some(&site), 3600, 24)
                .expect_err("an unphysical UTC offset must fail closed");
            assert!(
                matches!(
                    error,
                    StepWeatherError::Manager(EnvironmentManagerError::InvalidUtcOffset { .. })
                ),
                "expected InvalidUtcOffset for {utc_offset_h}, got {error:?}"
            );
            assert!(
                error.to_string().contains(&utc_offset_h.to_string()),
                "the error must name UTC offset {utc_offset_h}, got: {error}"
            );
        }

        // Physical boundaries succeed.
        for (latitude_deg, longitude_deg, utc_offset_h) in
            [(-90.0, -180.0, -14.0), (90.0, 180.0, 14.0)]
        {
            let site = SiteLocation {
                latitude_deg,
                longitude_deg,
                utc_offset_h,
                ..base_site
            };
            evaluator_over(&series, Some(&site), 3600, 24);
        }

        // Without separate site resolution, the series' own metadata faces the
        // same fail-closed validation.
        let mut bad_lat = weather_series();
        bad_lat.meta.latitude = -200.0;
        let error = evaluator_over_result(&Arc::new(bad_lat), None, 3600, 24)
            .expect_err("an unphysical series latitude must fail closed");
        assert!(matches!(
            error,
            StepWeatherError::Manager(EnvironmentManagerError::InvalidLatitude { .. })
        ));

        let mut bad_lon = weather_series();
        bad_lon.meta.longitude = 200.0;
        let error = evaluator_over_result(&Arc::new(bad_lon), None, 3600, 24)
            .expect_err("an unphysical series longitude must fail closed");
        assert!(matches!(
            error,
            StepWeatherError::Manager(EnvironmentManagerError::InvalidLongitude { .. })
        ));

        let mut bad_tz = weather_series();
        bad_tz.meta.timezone_offset_h = 20.0;
        let error = evaluator_over_result(&Arc::new(bad_tz), None, 3600, 24)
            .expect_err("an unphysical series UTC offset must fail closed");
        assert!(matches!(
            error,
            StepWeatherError::Manager(EnvironmentManagerError::InvalidUtcOffset { .. })
        ));
    }

    /// The eager forcing table and the per-step path agree bitwise for an
    /// elevation-derived series across the direct, interpolate and downsample
    /// layouts, and the table's derived humidity ratio is the value at the
    /// resolved site pressure rather than the sea-level placeholder.
    #[test]
    fn forcing_table_uses_resolved_pressure_across_layouts() {
        let series = Arc::new(elevation_derived_weather(365));
        let site = test_site(1609.344);
        let resolved_kpa = hares_physics::air_properties::standard_pressure_kpa(1609.344);
        let expected_ratio = humidity_ratio_from_tdp(10.0, resolved_kpa * 1000.0);
        for (name, step_secs) in [
            ("direct", 3600u32),
            ("interpolate", 900),
            ("downsample", 7200),
        ] {
            let evaluator = evaluator_over(&series, Some(&site), step_secs, 48);
            let mut per_step = evaluator.clone();
            per_step.set_forcing_mode_per_step();
            let table = match evaluator.file_forcing() {
                ForcingMode::Eager(table) => table,
                _ => panic!("the eager forcing table built"),
            };
            for step in 0..48usize {
                let now = evaluator.time_at(step as u64);
                let expected = per_step.evaluate(now, step as u64).expect("per-step");
                assert_forcing_row_matches_step(table.row(step), &expected, name);
                assert_eq!(
                    table.row(step).humidity_ratio.to_bits(),
                    expected_ratio.to_bits(),
                    "{name}: step {step} must use the resolved site pressure"
                );
            }
        }
    }

    /// A direct explicit-elevation ResStock parse and the production
    /// zero-location parse resolved to the same site evaluate to bitwise-equal
    /// steps across every field: the resolved elevation supersedes the
    /// parse-time placeholder without changing any other channel.
    #[test]
    fn direct_and_site_resolved_resstock_parses_evaluate_identically() {
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let path = repo.join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
        let latitude = 37.89;
        let longitude = -121.24;
        let timezone_offset_h = -8.0;
        let elevation_m = 1609.344;

        let direct = Arc::new(
            hares_input::parse_weather_with_location(
                &path,
                elevation_m,
                latitude,
                longitude,
                timezone_offset_h,
            )
            .expect("the direct parse"),
        );
        let production = ParsedWeather::parse(&WeatherInput::Path(path))
            .expect("the production parse")
            .series()
            .expect("file weather");
        let site = SiteLocation {
            latitude_deg: latitude,
            longitude_deg: longitude,
            elevation_m,
            utc_offset_h: timezone_offset_h,
            latitude_source: hares_input::FieldSource::Hpxml,
            longitude_source: hares_input::FieldSource::Hpxml,
            elevation_source: hares_input::FieldSource::Hpxml,
            utc_offset_source: hares_input::FieldSource::Hpxml,
        };

        let start = FixedOffset::west_opt(8 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
            .single()
            .expect("start");
        let direct_resampled = Arc::new(
            ResampledWeather::resample(
                Arc::clone(&direct),
                3600,
                hares_input::FirstHour::default(),
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the direct grid resamples"),
        );
        let production_resampled = Arc::new(
            ResampledWeather::resample(
                Arc::clone(&production),
                3600,
                hares_input::FirstHour::default(),
                start.naive_local(),
                WeatherYear::Typical,
            )
            .expect("the production grid resamples"),
        );
        let mut direct_eval = StepWeatherEvaluator::new(
            direct_resampled,
            Arc::clone(&direct),
            WeatherYear::Typical,
            None,
            3600,
            start,
            hares_input::FirstHour::default(),
            Some(24),
            None,
        )
        .expect("the direct evaluator");
        let mut production_eval = StepWeatherEvaluator::new(
            production_resampled,
            Arc::clone(&production),
            WeatherYear::Typical,
            Some(&site),
            3600,
            start,
            hares_input::FirstHour::default(),
            Some(24),
            None,
        )
        .expect("the production evaluator");

        assert_eq!(
            direct.meta.pressure_source,
            PressureSource::ElevationDerived
        );
        assert_eq!(
            production.meta.pressure_source,
            PressureSource::ElevationDerived
        );
        assert_ne!(
            direct.meta.elevation_m.to_bits(),
            production.meta.elevation_m.to_bits(),
            "the parses differ in elevation, so the resolved pressure does the work"
        );

        for step in 0..24u64 {
            let now = direct_eval.time_at(step);
            let direct_step = direct_eval.evaluate(now, step).expect("direct step");
            let production_step = production_eval
                .evaluate(now, step)
                .expect("production step");
            assert_step_weather_bits_equal(&direct_step, &production_step, "resstock parity");
            assert_eq!(
                direct_step.pressure_kpa.to_bits(),
                hares_physics::air_properties::standard_pressure_kpa(elevation_m).to_bits()
            );
        }
    }

    /// A synthetic hourly series of `days` days whose wind-speed column
    /// names its own row, so a step's published wind speed reports which
    /// weather row the evaluator read. The dry bulb stays physical (the
    /// mains model reads it), so the row identity rides a column no
    /// derivation consumes.
    fn row_indexed_weather(days: usize) -> WeatherTimeSeries {
        let mut series = daily_weather(days);
        let n = series.wind_speed_m_s.len();
        series.wind_speed_m_s = (0..n).map(|i| i as f64).collect();
        series
    }

    fn utc_offset() -> FixedOffset {
        FixedOffset::east_opt(0).expect("offset")
    }

    fn ts(hour: u32) -> DateTime<FixedOffset> {
        utc_offset()
            .with_ymd_and_hms(2024, 1, 1, hour, 0, 0)
            .single()
            .expect("time")
    }

    fn weather_series() -> WeatherTimeSeries {
        // One whole day, hourly: the even hours at the first value, the
        // odd hours at the second, so every hour is distinguishable and
        // the series covers whole days (the day-structured interpolation
        // requires it).
        let n = 24;
        let mix = |first: f64, second: f64| -> Vec<f64> {
            (0..n)
                .map(|h| if h % 2 == 0 { first } else { second })
                .collect()
        };
        WeatherTimeSeries {
            meta: WeatherMeta {
                location: "Test".to_string(),
                latitude: 40.0,
                longitude: 0.0,
                timezone_offset_h: 0.0,
                elevation_m: 1000.0,
                wf_allows_leap_years: true,
                source_step_secs: 3600,
                record_label: hares_input::RecordLabel::IntervalEnd,
                stamp_convention: hares_input::StampConvention::Standard,
                data_period: hares_input::DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: hares_input::PressureSource::Explicit,
                timezone_source: hares_input::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: mix(10.0, 20.0),
            dew_point_c: mix(2.0, 3.0),
            rel_humidity_pct: mix(50.0, 55.0),
            pressure_kpa: mix(100.0, 100.5),
            ghi_w_m2: mix(500.0, 600.0),
            dni_w_m2: mix(700.0, 800.0),
            dhi_w_m2: mix(100.0, 110.0),
            wind_speed_m_s: mix(3.0, 4.0),
            wind_dir_deg: mix(180.0, 190.0),
            opaque_sky_cover: mix(2.0, 3.0),
            horizontal_infrared_w_m2: mix(300.0, 310.0),
            sky_temp_c: mix(5.0, 6.0),
            ground_temp_c: mix(8.0, 9.0),
            liquid_precip_m: vec![0.0; n],
            surface_albedo: None,
        }
    }

    /// A complete-year hourly series tagged elevation-derived: the ResStock
    /// CSV shape, whose pressure column is a parse-time placeholder at the
    /// file's own sea-level elevation, with a non-trivial dew point so the
    /// derived humidity ratio depends on the pressure a step evaluates at.
    fn elevation_derived_weather(days: usize) -> WeatherTimeSeries {
        let mut series = daily_weather(days);
        series.meta.pressure_source = PressureSource::ElevationDerived;
        series.meta.elevation_m = 0.0;
        series.dew_point_c = vec![10.0; series.dew_point_c.len()];
        series.pressure_kpa = vec![
            hares_physics::air_properties::standard_pressure_kpa(0.0);
            series.pressure_kpa.len()
        ];
        series
    }

    /// The resolved site the evaluator patches into its own metadata copy.
    fn test_site(elevation_m: f64) -> SiteLocation {
        SiteLocation {
            latitude_deg: 40.0,
            longitude_deg: 0.0,
            elevation_m,
            utc_offset_h: 0.0,
            latitude_source: hares_input::FieldSource::Hpxml,
            longitude_source: hares_input::FieldSource::Hpxml,
            elevation_source: hares_input::FieldSource::Hpxml,
            utc_offset_source: hares_input::FieldSource::Hpxml,
        }
    }

    /// The evaluator over one synthetic series and resolved site, built the
    /// way the manager builds its own.
    fn evaluator_over(
        series: &Arc<WeatherTimeSeries>,
        site: Option<&SiteLocation>,
        step_secs: u32,
        horizon_steps: u64,
    ) -> StepWeatherEvaluator {
        evaluator_over_result(series, site, step_secs, horizon_steps).expect("the evaluator builds")
    }

    fn evaluator_over_result(
        series: &Arc<WeatherTimeSeries>,
        site: Option<&SiteLocation>,
        step_secs: u32,
        horizon_steps: u64,
    ) -> Result<StepWeatherEvaluator, StepWeatherError> {
        let grid = Arc::new(
            ResampledWeather::resample(
                Arc::clone(series),
                step_secs,
                hares_input::FirstHour::default(),
                ts(0).naive_local(),
                WeatherYear::Typical,
            )
            .map_err(|err| {
                StepWeatherError::Manager(EnvironmentManagerError::WeatherResample(err))
            })?,
        );
        StepWeatherEvaluator::new(
            grid,
            Arc::clone(series),
            WeatherYear::Typical,
            site,
            step_secs,
            ts(0),
            hares_input::FirstHour::default(),
            Some(horizon_steps),
            None,
        )
    }

    fn schedule_series() -> ScheduleTimeSeries {
        let mut index = HashMap::new();
        index.insert("known_schedule".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(vec![ts(0), ts(1)]),
            column_names: vec!["known_schedule".to_string()],
            columns: vec![ScheduleColumn::from_values(vec![1.23, 4.56])],
            column_index: index,
            source_step_secs: 3600,
            column_aggregations: vec![],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    /// Construct a schedule with `n` rows for offset computation tests.
    fn hourly_schedule(n: usize) -> ScheduleTimeSeries {
        let start = utc_offset().with_ymd_and_hms(2007, 1, 1, 0, 0, 0).unwrap();
        let timestamps: Vec<_> = (0..n).map(|i| start + Duration::hours(i as i64)).collect();
        let mut index = HashMap::new();
        index.insert("test".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["test".to_string()],
            columns: vec![ScheduleColumn::from_values(vec![0.0; n])],
            column_index: index,
            source_step_secs: 3600,
            column_aggregations: vec![],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    }

    /// An explicitly timestamped schedule of `n` rows starting at `start`,
    /// each row's single column its own index, so a read names its row.
    fn explicit_schedule(
        n: usize,
        start: DateTime<FixedOffset>,
        step_secs: u32,
        origin: ScheduleTimestampOrigin,
    ) -> ScheduleTimeSeries {
        let timestamps: Vec<DateTime<FixedOffset>> = (0..n)
            .map(|i| start + Duration::seconds(i64::from(step_secs) * i as i64))
            .collect();
        let values: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut index = HashMap::new();
        index.insert("row_idx".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["row_idx".to_string()],
            columns: vec![ScheduleColumn::from_values(values)],
            column_index: index,
            source_step_secs: step_secs,
            column_aggregations: vec![],
            timestamp_origin: origin,
            column_lifecycle: Default::default(),
        }
    }

    /// The schedule payload's first value for the manager's step.
    fn first_schedule_value(manager: &mut EnvironmentManager, clock: &SimClock) -> f64 {
        manager
            .update(clock, &[])
            .expect("update")
            .domains
            .schedule
            .get()
            .and_then(|d| d.custom_payload.clone())
            .and_then(|p| p.first().copied())
            .expect("schedule payload")
    }

    fn building(indoor_design_temp_c: Option<f64>) -> Building {
        let mut details_xml = XmlNode {
            name: "BuildingDetails".to_string(),
            attrs: HashMap::new(),
            text: String::new(),
            children: Vec::new(),
        };
        if let Some(temp) = indoor_design_temp_c {
            details_xml.children.push(XmlNode {
                name: "IndoorTemperature".to_string(),
                attrs: HashMap::new(),
                text: temp.to_string(),
                children: Vec::new(),
            });
        }

        Building {
            site: Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: Some(40.0),
                longitude_deg: Some(0.0),
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones: vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(244.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            }],
            boundaries: vec![
                Boundary {
                    exterior_override: None,
                    id: "south-wall".to_string(),
                    boundary_type: BoundaryType::Wall,
                    area_m2: 20.0,
                    azimuth_deg: Some(180.0),
                    assembly_r_value_m2_k_w: None,
                    r_value_layers_m2_k_w: vec![],
                    interior: hares_types::ZoneRef::modelled("conditioned"),
                    exterior: hares_types::ZoneRef::Outdoor,
                    material_layers: vec![],
                    construction_type: None,
                    finish_type: None,
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: None,
                    emittance: None,
                    tilt_deg: Some(90.0),
                    framing_factor: None,
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                },
                Boundary {
                    exterior_override: None,
                    id: "north-wall".to_string(),
                    boundary_type: BoundaryType::Wall,
                    area_m2: 20.0,
                    azimuth_deg: Some(0.0),
                    assembly_r_value_m2_k_w: None,
                    r_value_layers_m2_k_w: vec![],
                    interior: hares_types::ZoneRef::modelled("conditioned"),
                    exterior: hares_types::ZoneRef::Outdoor,
                    material_layers: vec![],
                    construction_type: None,
                    finish_type: None,
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: None,
                    emittance: None,
                    tilt_deg: Some(90.0),
                    framing_factor: None,
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                },
            ],
            windows: Vec::<Window>::new(),
            skylights: Vec::<Window>::new(),
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            unavailable_periods: Vec::new(),
            details_xml,
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    fn building_with_overhung_window() -> Building {
        let mut building = building(Some(21.0));
        let overhang = OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid overhang");
        building.windows.push(Window {
            id: "south-window".to_string(),
            area_m2: 4.0,
            azimuth_deg: Some(180.0),
            u_factor_w_m2_k: Some(1.8),
            shgc: Some(0.4),
            interior_shading_fraction: 1.0,
            winter_shading_fraction: 1.0,
            fraction_operable: 0.67,
            exterior_shading_summer: 1.0,
            exterior_shading_winter: 1.0,
            attached_to_wall_id: Some("south-wall".to_string()),
            height: Some(hares_input::hpxml::WindowHeight::Overhang(2.0)),
            overhang: Some(overhang),
        });
        let mut boundary = building.boundaries[0].clone();
        boundary.id = "south-window".to_string();
        boundary.boundary_type = BoundaryType::Window;
        boundary.area_m2 = 4.0;
        building.boundaries.push(boundary);
        building
    }

    fn building_with_missing_attic_volume() -> Building {
        let mut b = building(Some(21.0));
        b.zones.push(Zone {
            key: hares_types::ZoneKey::from("attic"),
            kind: hares_types::SpaceKind::Attic,
            conditioning: hares_types::Conditioning::Unconditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: None,
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented: true,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        });
        b
    }

    fn building_with_conditioned_foundation_and_garage() -> Building {
        let mut b = building(Some(21.0));
        b.zones = vec![
            Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            },
            Zone {
                key: hares_types::ZoneKey::from("foundation"),
                kind: hares_types::SpaceKind::Foundation,
                conditioning: hares_types::Conditioning::Unconditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(50.0),
                volume_m3: Some(120.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            },
            Zone {
                key: hares_types::ZoneKey::from("garage"),
                kind: hares_types::SpaceKind::Garage,
                conditioning: hares_types::Conditioning::Unconditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(40.0),
                volume_m3: Some(90.0),
                attached_wall_ids: vec![],
                duct_systems: vec![],
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            },
        ];
        b
    }

    fn clock() -> SimClock {
        let start = DateTime::parse_from_rfc3339("2024-06-21T12:00:00+00:00").expect("parse");
        SimClock::new(start, Duration::seconds(60), Duration::hours(2))
    }

    #[test]
    fn weather_step_0_interpolates_from_the_first_days_hour24() {
        // Start at 00:00 LST. The series is one whole day at the hour:
        // the run's first step is hour 1's first step at 60 s, which
        // interpolates from the first day's hour-24 record (20.0) toward
        // hour 1's own record (10.0) at weight 1/60.
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            start,
            None,
        )
        .expect("manager");
        let sim_clock = SimClock::new(start, Duration::seconds(60), Duration::hours(2));
        let env = manager.update(&sim_clock, &[]).unwrap();
        let w = 1.0_f64 / 60.0;
        let expected = 20.0 * (1.0 - w) + 10.0 * w;
        assert!((env.weather.outdoor_temp_c - expected).abs() < 1.0e-6);
    }

    fn ambient_test_manager(b: &Building) -> (EnvironmentManager, SimClock) {
        let mut weather = weather_series();
        weather.dry_bulb_c = vec![2.0, 30.0];
        weather.dew_point_c = vec![0.0, 20.0];
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let manager = EnvironmentManager::new(
            weather,
            schedule_series(),
            b,
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");
        let sim_clock = SimClock::new(start, Duration::seconds(3600), Duration::hours(2));
        (manager, sim_clock)
    }

    fn conditioned_zone_state(temperature_c: f64) -> Vec<ZoneState> {
        vec![ZoneState {
            id: ZoneId(1),
            temperature_c,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }]
    }

    /// Each occupied scheduled-space placement gets its air once per step:
    /// the OS-HPXML dry-bulb blend and floor, and the wet-bulb of the
    /// blended humidity ratio at that dry-bulb. Unoccupied placements are
    /// not computed.
    #[test]
    fn ambient_air_follows_the_scheduled_space_table_for_occupied_placements() {
        let (mut manager, mut sim_clock) = ambient_test_manager(&building(Some(21.0)));
        manager
            .set_ambient_locations([
                AmbientLocation::OtherHeatedSpace,
                AmbientLocation::OtherNonFreezingSpace,
                AmbientLocation::OtherHousingUnit,
            ])
            .expect("the building has a conditioned zone");
        let zones = conditioned_zone_state(22.0);

        // Step 0, outdoor 2.0 °C: heated max(0.5 x 22.0 + 0.5 x 2.0, 20.0)
        // = 20.0, non-freezing max(2.0, 40 °F) = 4.444, housing unit 22.0.
        let env0 = manager.update(&sim_clock, &zones).unwrap();
        let p = env0.weather.pressure_pa();
        let w_out = env0.weather.outdoor_humidity_ratio;
        let heated = env0.ambient_other_space_c.other_heated_space.unwrap();
        assert!((heated.dry_bulb_c - 20.0).abs() < 1e-12);
        assert_eq!(
            heated.wet_bulb_c,
            wet_bulb_from_humidity_ratio(20.0, 0.5 * 0.008 + 0.5 * w_out, p)
        );
        let non_freezing = env0.ambient_other_space_c.other_non_freezing_space.unwrap();
        assert!((non_freezing.dry_bulb_c - 40.0 / 9.0).abs() < 1e-12);
        let housing = env0.ambient_other_space_c.other_housing_unit.unwrap();
        assert_eq!(
            (housing.dry_bulb_c, housing.wet_bulb_c),
            (22.0, wet_bulb_from_humidity_ratio(22.0, 0.008, p))
        );
        assert_eq!(
            env0.ambient_other_space_c.other_multifamily_buffer_space, None,
            "an unoccupied placement is not computed"
        );

        // Step 1, outdoor 30.0 °C: heated max(26.0, 20.0) = 26.0.
        assert_eq!(sim_clock.next(), Some(0));
        let env1 = manager.update(&sim_clock, &zones).unwrap();
        let heated = env1.ambient_other_space_c.other_heated_space.unwrap();
        assert!((heated.dry_bulb_c - 26.0).abs() < 1e-12);
        assert!(heated.wet_bulb_c < heated.dry_bulb_c);
    }

    /// A placement defined relative to the conditioned zone cannot be
    /// occupied in a building without one; an outdoor-only placement can.
    #[test]
    fn ambient_placements_needing_the_conditioned_zone_are_rejected_without_one() {
        let mut b = building_with_conditioned_foundation_and_garage();
        b.zones
            .retain(|zone| !(zone.kind == hares_types::SpaceKind::Indoor && zone.is_conditioned()));
        let (mut manager, _) = ambient_test_manager(&b);
        for location in [
            AmbientLocation::OtherHeatedSpace,
            AmbientLocation::OtherMultifamilyBufferSpace,
            AmbientLocation::OtherHousingUnit,
        ] {
            manager
                .set_ambient_locations([location])
                .expect_err("no conditioned zone to blend with");
        }
        manager
            .set_ambient_locations([
                AmbientLocation::OtherNonFreezingSpace,
                AmbientLocation::OtherExterior,
            ])
            .expect("outdoor-only placements need no conditioned zone");
    }

    /// A non-finite conditioned-zone state fails the step for a placement
    /// that reads it, instead of substituting the outdoor air.
    #[test]
    fn ambient_air_rejects_a_non_finite_conditioned_zone() {
        let (mut manager, sim_clock) = ambient_test_manager(&building(Some(21.0)));
        manager
            .set_ambient_locations([AmbientLocation::OtherHousingUnit])
            .unwrap();
        let err = manager
            .update(&sim_clock, &conditioned_zone_state(f64::NAN))
            .expect_err("a NaN conditioned zone must fail the step");
        assert!(
            err.to_string().contains("conditioned zone temperature"),
            "the error must name the quantity, got: {err}"
        );
    }

    /// A non-finite outdoor dry-bulb is invalid weather: the step fails
    /// instead of every floored ambient series silently reading its floor.
    #[test]
    fn update_rejects_a_non_finite_outdoor_dry_bulb() {
        let mut weather = weather_series();
        weather.dry_bulb_c = vec![2.0, f64::NAN];
        weather.dew_point_c = vec![0.0, 0.0];
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");
        let mut sim_clock = SimClock::new(start, Duration::seconds(3600), Duration::hours(2));
        let zones = vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 22.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }];
        manager
            .update(&sim_clock, &zones)
            .expect("step 0 is finite");
        assert_eq!(sim_clock.next(), Some(0));
        let err = manager
            .update(&sim_clock, &zones)
            .expect_err("a NaN outdoor dry-bulb must fail the step");
        assert!(
            err.to_string().contains("dry-bulb"),
            "the error must name the quantity, got: {err}"
        );
    }

    /// A multi-zone building declares several conditioned indoor zones and
    /// constructs an environment with one zone state per modelled zone.
    #[test]
    fn manager_accepts_more_than_one_conditioned_zone() {
        let mut b = building(Some(21.0));
        let mut second = b.zones[0].clone();
        second.key = hares_types::ZoneKey::from("second");
        b.zones.push(second);
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &b,
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("two conditioned zones construct a multi-zone environment");
        let clock = SimClock::new(start, Duration::seconds(3600), Duration::hours(1));
        let env = manager.update(&clock, &[]).expect("initial update");
        assert_eq!(env.zones.len(), 2);
    }

    /// A building with no zones has nothing to simulate: construction fails
    /// instead of inventing a zone.
    #[test]
    fn manager_rejects_a_building_with_no_zones() {
        let mut b = building(Some(21.0));
        b.zones.clear();
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let err = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &b,
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect_err("a building with no zones must fail construction");
        assert!(
            err.to_string().contains("no zones"),
            "the error must say why, got: {err}"
        );
    }

    /// A zone whose volume neither the input nor a derivation gives is a
    /// typed error naming the zone, not a constant volume.
    #[test]
    fn zone_without_volume_or_derivation_errors() {
        let err = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building_with_missing_attic_volume(),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect_err("a zone with no volume must fail construction");
        assert!(
            matches!(&err, EnvironmentManagerError::ZoneVolume { zone_type, volume_m3: None, .. }
                if zone_type == "Attic"),
            "the error must name the attic and its missing volume, got: {err}"
        );
    }

    #[test]
    fn free_float_zone_starts_at_outdoor_temp() {
        let b = building(None);
        let result = determine_initial_indoor_temp_c(&b, 10.0, 0, false, None, None);
        assert!((result - 10.0).abs() < 1e-10, "expected 10.0, got {result}");
    }

    #[test]
    fn free_float_zone_starts_at_outdoor_temp_cold() {
        let b = building(None);
        let result = determine_initial_indoor_temp_c(&b, -10.0, 0, false, None, None);
        assert!(
            (result - (-10.0)).abs() < 1e-10,
            "expected -10.0, got {result}"
        );
    }

    #[test]
    fn conditioned_zone_with_setpoints_unchanged() {
        let mut b = building(None);
        b.heating_weekday_setpoints_c = Some(vec![20.0; 24]);
        b.heating_weekend_setpoints_c = Some(vec![20.0; 24]);
        let result = determine_initial_indoor_temp_c(&b, 0.0, 0, false, None, None);
        assert!((result - 20.0).abs() < 1e-10, "expected 20.0, got {result}");
    }

    /// An inverted hour-0 pair reconciles to its OpenStudio-HPXML midpoint
    /// before the outdoor rule selects a side: the raw 72 F / 68 F heating
    /// value (22.222 C) would start the zone above the cooling turn-on and
    /// trigger a spurious step-0 cooling call in cold outdoor air.
    #[test]
    fn inverted_hour_zero_pair_initializes_at_the_midpoint() {
        let mut b = building(None);
        let heating_f = 72.0;
        let cooling_f = 68.0;
        b.heating_weekday_setpoints_c =
            Some(vec![
                hares_physics::units::temperature_f_to_c(heating_f);
                24
            ]);
        b.heating_weekend_setpoints_c =
            Some(vec![
                hares_physics::units::temperature_f_to_c(heating_f);
                24
            ]);
        b.cooling_weekday_setpoints_c =
            Some(vec![
                hares_physics::units::temperature_f_to_c(cooling_f);
                24
            ]);
        b.cooling_weekend_setpoints_c =
            Some(vec![
                hares_physics::units::temperature_f_to_c(cooling_f);
                24
            ]);

        let expected_midpoint_c = 0.5
            * (hares_physics::units::temperature_f_to_c(heating_f)
                + hares_physics::units::temperature_f_to_c(cooling_f));
        // Cold outdoor air selects the heating side; the reconciled pair has
        // one midpoint, so the selection cannot start above cool_turn_on.
        let result = determine_initial_indoor_temp_c(&b, 0.0, 0, false, None, None);
        assert!(
            (result - expected_midpoint_c).abs() < 1e-10,
            "expected the midpoint {expected_midpoint_c}, got {result}"
        );
        assert!(
            result < hares_physics::units::temperature_f_to_c(heating_f),
            "the inverted pair must not initialize at the raw heating setpoint, got {result}"
        );
    }

    /// A profile hour carrying the engine's disabled setpoint declares that
    /// side off for the hour (Case 650/950's "Heating = always OFF" takes
    /// this form), so the start-hour read treats it as the side's absence:
    /// the initialization falls to the free-float outdoor start, never to
    /// the off-state value itself.
    #[test]
    fn disabled_setpoint_hours_do_not_initialize_the_zone_at_the_off_state() {
        let mut b = building(None);
        b.heating_weekday_setpoints_c = Some(vec![
                hares_physics::constants::HEATING_DISABLED_SETPOINT_C;
                24
            ]);
        b.heating_weekend_setpoints_c = Some(vec![
                hares_physics::constants::HEATING_DISABLED_SETPOINT_C;
                24
            ]);
        let result = determine_initial_indoor_temp_c(&b, 0.0, 0, false, None, None);
        assert!(
            (result - 0.0).abs() < 1e-10,
            "the heating-disabled hour must start the zone at the outdoor temperature, got {result}"
        );
    }

    #[test]
    fn initial_zone_temperatures_use_ground_for_foundation_and_outdoor_for_other_unconditioned() {
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building_with_conditioned_foundation_and_garage(),
            StdDuration::from_secs(60),
            start,
            None,
        )
        .expect("manager");
        let sim_clock = SimClock::new(start, Duration::seconds(60), Duration::hours(1));
        let env = manager.update(&sim_clock, &[]).unwrap();

        assert_eq!(env.zones.len(), 3);
        assert!(
            (env.zones[1].temperature_c - env.weather.ground_temp_c).abs() < 1.0e-9,
            "foundation zone must initialize from ground temperature"
        );
        assert!(
            (env.zones[2].temperature_c - env.weather.outdoor_temp_c).abs() < 1.0e-9,
            "garage (unconditioned non-foundation) must initialize from outdoor temperature"
        );
    }

    #[test]
    fn weather_step_59_reads_the_record_of_the_hour_it_ends() {
        // The series is one whole day at the hour; step 59 of 60 sub-hour
        // slots is the step ending at 01:00: hour 1's last step, whose
        // this-hour weight is 1.0, reads hour 1's record exactly (10.0).
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            start,
            None,
        )
        .expect("manager");
        let mut sim_clock = SimClock::new(start, Duration::seconds(60), Duration::hours(2));
        for _ in 0..59 {
            let _ = sim_clock.next();
        }
        let env = manager.update(&sim_clock, &[]).unwrap();
        // A record's value is reached at the end of its hour.
        assert_eq!(env.weather.outdoor_temp_c, 10.0);
    }

    #[test]
    fn wind_direction_is_populated_from_weather_series() {
        let start = utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 30, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            start,
            None,
        )
        .expect("manager");
        let sim_clock = SimClock::new(start, Duration::seconds(60), Duration::hours(2));
        let env = manager.update(&sim_clock, &[]).unwrap();
        // The run starts at 00:30, inside hour 1: the first step is the
        // hour's 31st, and the first-hour rule interpolates on the circle
        // from the first day's hour-24 record (190.0) toward hour 1's own
        // record (180.0) at weight 31/60.
        let w = 31.0_f64 / 60.0;
        let expected = 190.0 + w * (180.0 - 190.0);
        assert!((env.weather.wind_dir_deg - expected).abs() < 1.0e-6);
    }

    #[test]
    fn schedule_value_is_loaded_each_timestep() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let env = manager.update(&clock(), &[]).unwrap();
        let payload = env
            .domains
            .schedule
            .get()
            .and_then(|d| d.custom_payload.clone())
            .expect("schedule payload");
        assert!((payload[0] - 1.23).abs() < 1.0e-6);
    }

    /// The environment publishes the schedule row of the step's calendar
    /// time, with the 365-day schedule skipping a leap year's Feb 29.
    #[test]
    fn environment_publishes_the_calendar_schedule_row() {
        let row_at = |start: &str| {
            let mut manager = EnvironmentManager::new(
                weather_series(),
                hourly_schedule(8760),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
                None,
            )
            .expect("manager");
            let start = DateTime::parse_from_rfc3339(start).expect("parse");
            let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
            manager.update(&clock, &[]).expect("update").schedule_row
        };
        let march_2_05h = 60 * 24 + 5;
        assert_eq!(row_at("2023-03-02T05:00:00+00:00"), Some(march_2_05h));
        assert_eq!(row_at("2024-03-02T05:00:00+00:00"), Some(march_2_05h));
    }

    /// A run beginning before an explicit schedule's first timestamp reads
    /// the cycle's tail, the negative-elapsed counterpart of past-end wrap.
    #[test]
    fn explicit_schedule_before_its_first_timestamp_reads_the_cycle_tail() {
        let schedule_start =
            DateTime::parse_from_rfc3339("2023-07-01T00:00:00+00:00").expect("schedule start");
        let run_start = schedule_start - Duration::hours(1);

        for origin in [
            ScheduleTimestampOrigin::ExplicitOffsetAware,
            ScheduleTimestampOrigin::ExplicitLocalNaive,
        ] {
            let schedule = explicit_schedule(24, schedule_start, 3600, origin);
            let mut manager = EnvironmentManager::new(
                weather_series(),
                schedule,
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                run_start,
                None,
            )
            .expect("manager");
            let clock = SimClock::new(run_start, Duration::hours(1), Duration::hours(2));
            assert_eq!(
                manager.update(&clock, &[]).expect("update").schedule_row,
                Some(23),
                "one hour before the first row wraps to the last row for {origin:?}"
            );
        }
    }

    /// A timestamped CSV whose rows start on the run's own start date reads
    /// its row 0 at step 0, never a rotated Jan 1 row.
    #[test]
    fn timestamped_schedule_starting_mid_year_reads_row_zero() {
        let start = DateTime::parse_from_rfc3339("2023-07-01T00:00:00+00:00").expect("start");
        let schedule = explicit_schedule(
            8760,
            start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        assert_eq!(
            manager.update(&clock, &[]).expect("update").schedule_row,
            Some(0),
            "step 0 must read the schedule's own first row"
        );
    }

    /// An explicit schedule crosses Dec 31 into Jan 1 by elapsed seconds:
    /// the step at Jan 1 00:00 reads the row after Dec 31's, never the
    /// calendar's Jan 1 row.
    #[test]
    fn explicit_schedule_crosses_the_year_boundary_by_elapsed_seconds() {
        let start = DateTime::parse_from_rfc3339("2023-12-31T23:00:00+00:00").expect("start");
        let schedule = explicit_schedule(
            48,
            start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");
        let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(3));
        let mut rows = Vec::new();
        for _ in 0..3 {
            rows.push(manager.update(&clock, &[]).expect("update").schedule_row);
            clock.next();
        }
        assert_eq!(rows, vec![Some(0), Some(1), Some(2)]);
    }

    /// A 8784-row leap-year explicit schedule reads its own elapsed rows:
    /// with the leap day simulated, Feb 29 00:00 reads row 1416 and Mar 1
    /// reads row 1440; with the typical-year skip the run jumps from Feb 28
    /// to Mar 1, so the step whose linear time is Feb 29 reads Mar 1's row.
    #[test]
    fn explicit_leap_year_schedule_reads_elapsed_rows_with_and_without_the_feb29_skip() {
        let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").expect("start");
        let schedule = explicit_schedule(
            8784,
            start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );

        let manager_and_clock = |skip_feb29: bool| {
            let manager = EnvironmentManager::new(
                weather_series(),
                schedule.clone(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                None,
            )
            .expect("manager");
            let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(2000));
            clock.skip_feb29 = skip_feb29;
            (manager, clock)
        };
        let advance = |manager: &mut EnvironmentManager, clock: &mut SimClock, steps: u64| {
            for _ in 0..steps {
                clock.next();
            }
            manager.update(clock, &[]).expect("update").schedule_row
        };

        let (mut manager, mut clock) = manager_and_clock(false);
        // Feb 29 00:00 is 59 days in (Jan 31 + Feb 28) = 1416 h; Mar 1 is 1440 h.
        assert_eq!(advance(&mut manager, &mut clock, 1416), Some(1416));
        assert_eq!(advance(&mut manager, &mut clock, 24), Some(1440));

        let (mut manager, mut clock) = manager_and_clock(true);
        // The skipped day's rows are never read: Feb 29's step lands on Mar 1.
        assert_eq!(advance(&mut manager, &mut clock, 1416), Some(1440));
        assert_eq!(advance(&mut manager, &mut clock, 1), Some(1441));
    }

    /// A two-year explicit schedule cycles over its 17520-row span by
    /// elapsed seconds: 2024-01-01 reads the second year's Jan 1 (row 8760)
    /// and the span's own end (2024-12-31, 730 days on) wraps to row 0.
    #[test]
    fn explicit_multi_year_schedule_cycles_over_its_full_span() {
        let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00+00:00").expect("start");
        let schedule = explicit_schedule(
            17_520,
            start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");

        let row_at = |manager: &mut EnvironmentManager, when: &str| {
            let when = DateTime::parse_from_rfc3339(when).expect("when");
            let clock = SimClock::new(when, Duration::hours(1), Duration::hours(2));
            manager.update(&clock, &[]).expect("update").schedule_row
        };
        assert_eq!(
            row_at(&mut manager, "2024-01-01T00:00:00+00:00"),
            Some(8760)
        );
        assert_eq!(row_at(&mut manager, "2024-12-31T00:00:00+00:00"), Some(0));
    }

    /// A 2018-timestamped schedule run in 2023 addresses by elapsed seconds
    /// (five years on) and reports the uncovered span once, naming both
    /// years' drift.
    #[test]
    fn cross_year_explicit_schedule_addresses_by_elapsed_seconds_and_warns_uncovered() {
        let schedule_start =
            DateTime::parse_from_rfc3339("2018-01-01T00:00:00+00:00").expect("schedule");
        let schedule = explicit_schedule(
            24,
            schedule_start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let run_start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00+00:00").expect("run");
        let run_end = run_start + Duration::hours(2);

        let warning = schedule
            .coverage_warning(run_start, run_end)
            .expect("a 2018 schedule cannot cover a 2023 run");
        assert_eq!(warning.source.as_ref(), "schedule");
        assert!(
            warning.message.contains("2023") && warning.message.contains("2018"),
            "the warning names both years: {}",
            warning.message
        );

        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            run_start,
            None,
        )
        .expect("manager");
        let clock = SimClock::new(run_start, Duration::hours(1), Duration::hours(2));
        // 2018-01-01 to 2023-01-01 is a whole number of days, so the cyclic
        // span lands on row 0.
        assert_eq!(
            manager.update(&clock, &[]).expect("update").schedule_row,
            Some(0)
        );
    }

    /// A naive schedule whose stamps were localized under a `0.0` placeholder
    /// offset is addressed by local wall clock: a Denver run reads row 0 at
    /// its own start, never shifted by the site's offset.
    #[test]
    fn naive_schedule_with_placeholder_offset_reads_row_zero_at_the_run_start() {
        let naive_start = utc_offset()
            .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
            .single()
            .expect("naive start");
        let schedule = explicit_schedule(
            24,
            naive_start,
            3600,
            ScheduleTimestampOrigin::ExplicitLocalNaive,
        );
        let run_start = FixedOffset::west_opt(7 * 3600)
            .expect("offset")
            .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
            .single()
            .expect("run start");
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            run_start,
            None,
        )
        .expect("manager");
        let clock = SimClock::new(run_start, Duration::hours(1), Duration::hours(2));
        assert_eq!(
            manager.update(&clock, &[]).expect("update").schedule_row,
            Some(0)
        );
    }

    /// A mid-year explicit CSV upsampled from hourly rows to a 900 s grid
    /// holds its source rows: the per-step row divides by the expansion, so
    /// steps 0..3 read row 0 and step 4 reads row 1.
    #[test]
    fn held_row_upsampled_mid_year_csv_reads_row_zero_through_its_first_hour() {
        let start = DateTime::parse_from_rfc3339("2023-07-01T00:00:00+00:00").expect("start");
        let schedule = explicit_schedule(
            8760,
            start,
            3600,
            ScheduleTimestampOrigin::ExplicitOffsetAware,
        );
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(900),
            start,
            None,
        )
        .expect("manager");
        assert_eq!(manager.schedule_upsample_factor(), 4);
        let mut clock = SimClock::new(start, Duration::seconds(900), Duration::hours(2));
        let mut values = Vec::new();
        for _ in 0..5 {
            values.push(first_schedule_value(&mut manager, &clock));
            clock.next();
        }
        assert_eq!(values, vec![0.0, 0.0, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn schedule_index_wraps_after_schedule_length() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");

        let start = DateTime::parse_from_rfc3339("2024-06-21T12:00:00+00:00").expect("parse");
        let mut clock = SimClock::new(start, Duration::seconds(60), Duration::hours(3));

        for _ in 0..120 {
            let _ = clock.next();
        }
        let env = manager.update(&clock, &[]).unwrap();
        let payload = env
            .domains
            .schedule
            .get()
            .and_then(|d| d.custom_payload.clone())
            .expect("schedule payload");
        assert!((payload[0] - 1.23).abs() < 1.0e-6);
    }

    /// The shipped default schedule profiles, the generated schedule's
    /// source. Their month multipliers and hourly fractions are far enough
    /// apart that a wrong calendar date reads a different value.
    fn shipped_default_profiles() -> hares_input::DefaultProfiles {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults");
        hares_input::load_default_profiles(&dir).expect("the shipped defaults CSV loads")
    }

    /// The schedule payload's value for one named column at the addressed
    /// row, stepping the manager's clock to `sim_time` first.
    fn generated_payload_value_at(
        schedule: hares_input::ScheduleTimeSeries,
        step_secs: i64,
        sim_time: DateTime<FixedOffset>,
        column: &str,
    ) -> f64 {
        let col_idx = *schedule
            .column_index
            .get(column)
            .unwrap_or_else(|| panic!("column '{column}' is in the generated schedule"));
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(u64::try_from(step_secs).expect("positive step")),
            sim_time,
            None,
        )
        .expect("manager");
        let clock = SimClock::new(sim_time, Duration::seconds(step_secs), Duration::hours(24));
        let env = manager.update(&clock, &[]).expect("update");
        env.domains
            .schedule
            .get()
            .and_then(|d| d.custom_payload.clone())
            .expect("schedule payload")[col_idx]
    }

    /// A generated schedule is addressed by calendar date like the CSV
    /// path: a run starting mid-year reads, at its first step, the profile
    /// generated for the start's own calendar date. July 1 2023 is a
    /// Saturday: the value is the weekend fraction at hour 0 times July's
    /// month multiplier, not some other hour's or month's.
    #[test]
    fn generated_schedule_midyear_start_reads_its_own_calendar_date() {
        let step_secs = 900;
        let start = utc_offset()
            .with_ymd_and_hms(2023, 7, 1, 0, 0, 0)
            .single()
            .expect("start");
        let profiles = shipped_default_profiles();
        let lighting = profiles.get("Indoor Lighting").expect("profile");
        let expected = lighting.weekend_fractions[0] * lighting.month_multipliers[6];

        let schedule = hares_input::hpxml_schedule::generate_default_schedule(
            start,
            Duration::hours(24 * 7),
            Duration::seconds(step_secs),
            &profiles,
        )
        .expect("the profiles generate the schedule");
        let got = generated_payload_value_at(schedule, step_secs, start, "lighting_interior");
        assert!(
            (got - expected).abs() < 1.0e-12,
            "a Jul 1 start must read the Jul 1 profile at step 0: expected \
             {expected} (weekend hour 0 x July multiplier), got {got}"
        );
    }

    /// A leap-year run's dates after Feb 29 map onto the 365-day calendar
    /// the generated rows live on: March 1 2024 reads the profile
    /// evaluated at March 1 (March's multiplier), never the Feb 29 slot's
    /// February value. The month multiplier is the discriminator: the old
    /// run-start-anchored table put a Feb 29 row where the environment's
    /// addressing lands at Mar 1.
    #[test]
    fn generated_schedule_leap_year_start_reads_march_after_feb29() {
        let step_secs = 3600;
        let start = utc_offset()
            .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
            .single()
            .expect("start");
        let profiles = shipped_default_profiles();
        let lighting = profiles.get("Indoor Lighting").expect("profile");
        let expected = lighting.weekday_fractions[0] * lighting.month_multipliers[2];

        let schedule = hares_input::hpxml_schedule::generate_default_schedule(
            start,
            Duration::hours(24 * 70),
            Duration::seconds(step_secs),
            &profiles,
        )
        .expect("the profiles generate the schedule");
        let march_1 = utc_offset()
            .with_ymd_and_hms(2024, 3, 1, 0, 0, 0)
            .single()
            .expect("March 1");
        let got = generated_payload_value_at(schedule, step_secs, march_1, "lighting_interior");
        assert!(
            (got - expected).abs() < 1.0e-12,
            "a leap-year run's Mar 1 must read the Mar 1 profile: expected \
             {expected} (weekday hour 0 x March multiplier), got {got}"
        );
    }

    /// A run spanning Dec 31 into Jan 1 wraps onto the schedule's Jan 1
    /// row: the step at Jan 1 00:00 reads the profile evaluated at Jan 1
    /// (January's multiplier), never the schedule's start-of-run row for
    /// Dec 31 (December's).
    #[test]
    fn generated_schedule_dec31_wraps_to_the_jan1_profile() {
        let step_secs = 900;
        let start = utc_offset()
            .with_ymd_and_hms(2023, 12, 31, 0, 0, 0)
            .single()
            .expect("start");
        let profiles = shipped_default_profiles();
        let lighting = profiles.get("Indoor Lighting").expect("profile");
        let jan1 = utc_offset()
            .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
            .single()
            .expect("Jan 1");
        let expected = lighting.weekend_fractions[0] * lighting.month_multipliers[0];

        let schedule = hares_input::hpxml_schedule::generate_default_schedule(
            start,
            Duration::hours(48),
            Duration::seconds(step_secs),
            &profiles,
        )
        .expect("the profiles generate the schedule");
        let got = generated_payload_value_at(schedule, step_secs, jan1, "lighting_interior");
        assert!(
            (got - expected).abs() < 1.0e-12,
            "the step at Jan 1 must read the Jan 1 profile: expected {expected} \
             (January multiplier), got {got}"
        );
    }

    #[test]
    fn south_surface_receives_more_direct_solar_than_north_at_noon() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let env = manager.update(&clock(), &[]).unwrap();
        assert!(
            env.weather.solar_irradiance[0].direct_w_m2
                > env.weather.solar_irradiance[1].direct_w_m2
        );
    }

    #[test]
    fn zone_feedback_overrides_previous_zone_state() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let feedback = vec![ZoneState {
            id: ZoneId(1),
            temperature_c: 22.0,
            humidity_ratio: 0.008,
            volume_m3: 200.0,
        }];
        let env = manager.update(&clock(), &feedback).unwrap();
        assert_eq!(env.zones[0].temperature_c, 22.0);
    }

    #[test]
    fn grid_defaults_and_override_lifecycle_work() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");

        let env_default = manager.update(&clock(), &[]).unwrap();
        assert_eq!(env_default.grid.voltage_pu, 1.0);
        assert_eq!(env_default.grid.frequency_hz, 60.0);

        manager.set_grid_override(GridState {
            voltage_pu: 0.95,
            frequency_hz: 59.8,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        });
        let env_override = manager.update(&clock(), &[]).unwrap();
        assert_eq!(env_override.grid.voltage_pu, 0.95);
        assert_eq!(env_override.grid.frequency_hz, 59.8);

        manager.clear_grid_override();
        let env_cleared = manager.update(&clock(), &[]).unwrap();
        assert_eq!(env_cleared.grid.voltage_pu, 1.0);
    }

    #[test]
    fn declared_grid_service_sets_the_baseline_and_survives_a_disturbance() {
        let mut manager = EnvironmentManager::new_with_options(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            EnvironmentInitOptions {
                grid: GridServiceConfig {
                    frequency_hz: 50.0,
                    voltage_pu: 0.96,
                    ..GridServiceConfig::default()
                },
                ..EnvironmentInitOptions::default()
            },
        )
        .expect("manager");

        let baseline = manager.update(&clock(), &[]).unwrap();
        assert_eq!(
            baseline.grid,
            GridState {
                voltage_pu: 0.96,
                frequency_hz: 50.0,
                nominal_frequency_hz: 50.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            }
        );

        // A runtime disturbance replaces the voltage and instantaneous
        // frequency only: the declared nominal frequency is stamped from
        // the service, so the override's own nominal cannot overwrite it.
        manager.set_grid_override(GridState {
            voltage_pu: 0.85,
            frequency_hz: 49.2,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: Vec::new(),
        });
        let disturbed = manager.update(&clock(), &[]).unwrap();
        assert_eq!(disturbed.grid.voltage_pu, 0.85);
        assert_eq!(disturbed.grid.frequency_hz, 49.2);
        assert_eq!(disturbed.grid.nominal_frequency_hz, 50.0);

        manager.clear_grid_override();
        let cleared = manager.update(&clock(), &[]).unwrap();
        assert_eq!(
            cleared.grid, baseline.grid,
            "clearing the disturbance restores the declared service, not a hardcoded default"
        );
    }

    #[test]
    fn missing_setpoints_starts_at_outdoor_temp() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(None),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let env = manager.update(&clock(), &[]).unwrap();
        // Free-float zone (no HVAC setpoints) starts at the run's first
        // step's outdoor temperature, not 21 °C. The series is one whole
        // day at the hour: the first step at 60 s is hour 1's first step,
        // which interpolates from the first day's hour-24 record (20.0)
        // toward hour 1's own record (10.0) at weight 1/60.
        let w = 1.0_f64 / 60.0;
        let expected_first_step = 20.0 * (1.0 - w) + 10.0 * w;
        assert!((env.zones[0].temperature_c - expected_first_step).abs() < 1e-6);
    }

    /// Clear-sky solar noon on a south-facing tilted surface must produce non-zero
    /// diffuse irradiance via the Perez circumsolar term.
    ///
    /// With high DNI and moderate DHI, the Perez model applies a circumsolar
    /// brightening correction that makes `diffuse_w_m2 > 0` on a tilted surface,
    /// whereas a simple isotropic model would give much less or zero circumsolar
    /// contribution for surfaces tilted toward the sun.
    #[test]
    fn perez_model_produces_nonzero_diffuse_on_south_tilted_surface() {
        // June 21 at solar noon for a south-facing building at lat 40°N.
        // High DNI (800), moderate DHI (100) -- Perez conditions satisfied (dhi >= 1).
        let mut weather = weather_series();
        weather.dni_w_m2 = vec![800.0; 24];
        weather.dhi_w_m2 = vec![100.0; 24];
        weather.ghi_w_m2 = vec![700.0; 24];

        let mut manager = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");

        // Solar noon on June 21 UTC at longitude 0°, lat 40°N.
        // The test clock starts 2024-06-21T12:00:00Z -- solar altitude > 60°.
        let env = manager.update(&clock(), &[]).unwrap();

        // The building fixture has a south-facing vertical wall (azimuth 180°, tilt 90°).
        // Perez circumsolar term must produce diffuse_w_m2 > 0.
        let south_wall = env.weather.solar_irradiance.first().expect("surface");
        assert!(
            south_wall.diffuse_w_m2 > 0.0,
            "Perez model must produce non-zero diffuse on south-facing tilted surface, got {}",
            south_wall.diffuse_w_m2
        );
    }

    #[test]
    fn wet_bulb_and_enthalpy_are_derived_from_weather() {
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(60),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let env = manager.update(&clock(), &[]).unwrap();

        // Wet-bulb must be <= dry-bulb and finite.
        let wb = env.weather.outdoor_wet_bulb_c;
        let db = env.weather.outdoor_temp_c;
        assert!(wb.is_finite(), "wet-bulb must be finite");
        assert!(
            wb <= db + 0.01,
            "wet-bulb ({wb}) must be <= dry-bulb ({db})"
        );

        // Enthalpy at 10°C dry-bulb should be a small positive number.
        let h = env.weather.outdoor_enthalpy_j_kg;
        assert!(h.is_finite(), "enthalpy must be finite");
        assert!(h > 0.0, "enthalpy must be positive at 10°C");
    }

    /// Weather addressing: a simulation starting on 1 January reads the
    /// calendar slot its local standard time falls in. Starting at 02:00 LST
    /// reads the hourly row covering 02:00-03:00 (calendar slot 2, temp =
    /// 20 C); the retired midpoint shift would read slot 1 (5 C).
    #[test]
    fn weather_calendar_boundary_start_reads_the_calendar_slot_for_its_local_standard_time() {
        // Build 4-row hourly weather: temps = [-10, 5, 20, 35]
        let mut weather = weather_series();
        weather.dry_bulb_c = vec![-10.0, 5.0, 20.0, 35.0];
        weather.dew_point_c = vec![-15.0, 0.0, 10.0, 20.0];
        weather.rel_humidity_pct = vec![50.0; 4];
        weather.pressure_kpa = vec![101.3; 4];
        weather.ghi_w_m2 = vec![0.0; 4];
        weather.dni_w_m2 = vec![0.0; 4];
        weather.dhi_w_m2 = vec![0.0; 4];
        weather.wind_speed_m_s = vec![3.0; 4];
        weather.wind_dir_deg = vec![180.0; 4];
        weather.opaque_sky_cover = vec![2.0; 4];
        weather.horizontal_infrared_w_m2 = vec![300.0; 4];
        weather.sky_temp_c = vec![5.0; 4];
        weather.ground_temp_c = vec![8.0; 4];
        weather.liquid_precip_m = vec![0.0; 4];
        weather.surface_albedo = None;

        // Simulation starts at 02:00 LST: 7200 / 3600 == slot 2 (20 C),
        // whereas subtracting the retired 1800-second midpoint gives slot 1
        // (5 C).
        let start = utc_offset().with_ymd_and_hms(2024, 1, 1, 2, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");

        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        let env = manager.update(&clock, &[]).unwrap();
        assert!(
            (env.weather.outdoor_temp_c - 20.0).abs() < 1e-6,
            "step 0 at 02:00 LST should read calendar slot 2 (20 C), got {}",
            env.weather.outdoor_temp_c
        );
    }

    /// The held weather file's phase at a step boundary. OCHRE's step
    /// carries, at time T, the hourly record whose period contains T minus
    /// the fixed 30-minute shift: `set_annual_index` moves every stamp by a
    /// fixed `timedelta(minutes=30)` whatever the file's resolution
    /// (vendors/OCHRE/ochre/utils/schedule.py:169, applied at :110), and the
    /// weather step's `resample().ffill()` (:555) carries the last stamp at
    /// or before T. The EPW reader must give the adapter's held file the
    /// same lag, so the held read switches each hour's value at coverage
    /// start plus 30 minutes, exactly when OCHRE's step switches.
    #[test]
    fn held_weather_reads_the_record_covering_each_step() {
        // A held 900 s file: each hourly record repeated four times, dry
        // bulb 10 + the record's hour, so every hour is distinguishable.
        let mut lines = vec![
            "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,0.0,1609.3".to_string(),
            "DESIGN CONDITIONS,0".to_string(),
            "GROUND TEMPERATURES,0".to_string(),
            "TYPICAL/EXTREME PERIODS,0".to_string(),
            "HOLIDAYS/DAYLIGHT SAVINGS,Yes,0,0,0".to_string(),
            "COMMENTS 1,synthetic".to_string(),
            "COMMENTS 2,synthetic".to_string(),
            "DATA PERIODS,1,4,Data,Sunday, 1/ 1,12/31".to_string(),
        ];
        let jan1 = chrono::NaiveDate::from_ymd_opt(2021, 1, 1).expect("date");
        for day_index in 0..365usize {
            let date = jan1 + Duration::days(day_index as i64);
            for hod in 1..=24u32 {
                let hour = day_index * 24 + (hod as usize - 1);
                let dry_bulb = 10.0 + (hour % 24) as f64;
                for sub in 0..4usize {
                    lines.push(format!(
                        "2021,{},{},{},{}.0,0,{dry_bulb},10.0,50,101325,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0",
                        date.month(),
                        date.day(),
                        hod,
                        (sub + 1) * 15
                    ));
                }
            }
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("held_900s.epw");
        std::fs::write(&path, lines.join("\n") + "\n").expect("write held EPW");
        let weather = hares_input::epw::parse_epw(&path).expect("the held file parses");
        assert_eq!(weather.meta.source_step_secs, 900);
        assert_eq!(
            weather.meta.record_label,
            hares_input::RecordLabel::IntervalEnd
        );

        let start = utc_offset().with_ymd_and_hms(2021, 1, 1, 0, 0, 0).unwrap();
        let mut manager = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(900),
            start,
            None,
        )
        .expect("manager");

        let mut clock = SimClock::new(start, Duration::seconds(900), Duration::hours(4));
        // Step wall times and the record the step reads: the record
        // covering the step, stamped at the step's end (the file's
        // interval-end labels). Steps 0 to 3 end inside hour 1 (00:15 to
        // 01:00) and read hour 1's records; step 4 ends at 01:15 and is
        // the first step hour 2's record covers.
        let expected_by_step: [(u64, f64); 5] = [
            (2, 10.0),  // 00:30: hour 1 (rows 0..3)
            (3, 10.0),  // 01:00: hour 1's last record
            (4, 11.0),  // 01:15: the first step hour 2's record covers
            (8, 12.0),  // 02:15: the first step hour 3's record covers
            (12, 13.0), // 03:15: the first step hour 4's record covers
        ];
        for step in 0..16u64 {
            let env = manager.update(&clock, &[]).unwrap();
            for &(expected_step, expected_temp) in &expected_by_step {
                if step == expected_step {
                    assert!(
                        (env.weather.outdoor_temp_c - expected_temp).abs() < 1e-9,
                        "step {step} (wall {:?}): outdoor {} must be the reference \
                         convention's value {expected_temp}",
                        clock.current_time(),
                        env.weather.outdoor_temp_c
                    );
                }
            }
            if clock.next().is_none() {
                break;
            }
        }
    }

    // ----- the calendar-date addressing's unit tests (the
    // compute_annual_offset tests' replacements: the same values where
    // they were right, the leap-year-over-a-365-day-file cases where
    // they were one day late) -----

    /// A synthetic typical file of `days` days, hourly, every field a
    /// plain series (the record values the tests don't read through
    /// this helper).
    fn daily_weather(days: usize) -> WeatherTimeSeries {
        let n = days * 24;
        let mut series = weather_series();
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
            *column = vec![0.0; n];
        }
        series.stamps = Vec::new();
        series
    }

    /// The record a step at `t` reads over `days` days, typical rule.
    fn typical_record(days: usize, t: chrono::NaiveDateTime) -> usize {
        let series = daily_weather(days);
        WeatherAddressing::new(&series, WeatherYear::Typical)
            .expect("the addressing builds")
            .record_at(t)
            .expect("the step is addressable")
    }

    /// Leap year (2024), May 5 noon, over a 366-day file: the leap
    /// calendar's ordinal decides (126 -> day 125, +12 h = 3012).
    #[test]
    fn addressing_leap_year_may_5_noon_over_366() {
        let t = utc_offset()
            .with_ymd_and_hms(2024, 5, 5, 12, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(366, t), 3012);
    }

    /// Leap year (2024), May 5 noon, over a 365-day file: the shared
    /// 365-day ordinal decides (125 -> day 124, +12 h = 2988).
    #[test]
    fn addressing_leap_year_may_5_noon_over_365() {
        let t = utc_offset()
            .with_ymd_and_hms(2024, 5, 5, 12, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(365, t), 2988);
    }

    /// Non-leap year (2023), May 5 noon over a 365-day file:
    /// 124*24 + 12 = 2988.
    #[test]
    fn addressing_non_leap_year_may_5_noon() {
        let t = utc_offset()
            .with_ymd_and_hms(2023, 5, 5, 12, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(365, t), 2988);
    }

    /// Jan 1 00:00 → record 0, either year either file.
    #[test]
    fn addressing_jan_1() {
        for (y, days) in [(2024, 366usize), (2023, 365usize)] {
            let t = utc_offset()
                .with_ymd_and_hms(y, 1, 1, 0, 0, 0)
                .unwrap()
                .naive_local();
            assert_eq!(typical_record(days, t), 0);
        }
    }

    /// A leap-year run's Mar 1 reads the 365-day file's Mar 1 record
    /// (day 59), the case the running-index rule read one day late.
    #[test]
    fn addressing_leap_year_mar_1_over_365() {
        let t = utc_offset()
            .with_ymd_and_hms(2024, 3, 1, 0, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(365, t), 59 * 24);
    }

    /// The wrap: 2025's Jan 1 reads the file's Jan 1 (record 0).
    #[test]
    fn addressing_wraps_to_jan_1() {
        let t = utc_offset()
            .with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(365, t), 0);
    }

    /// A leap year's Feb 29 over a 366-day file reads the file's Feb 29
    /// records (day 59).
    #[test]
    fn addressing_feb_29_over_366() {
        let t = utc_offset()
            .with_ymd_and_hms(2024, 2, 29, 0, 0, 0)
            .unwrap()
            .naive_local();
        assert_eq!(typical_record(366, t), 59 * 24);
    }

    /// Sub-hourly resolution: a 15-min step's record is the same day
    /// slot arithmetic at 96 rows per day.
    #[test]
    fn addressing_15min_resolution() {
        let t = utc_offset()
            .with_ymd_and_hms(2023, 1, 1, 1, 30, 0)
            .unwrap()
            .naive_local();
        let series = daily_weather(365);
        let addressing =
            WeatherAddressing::new(&series, WeatherYear::Typical).expect("the addressing builds");
        // The FILE record at 1:30 (hour 2's slot 2 in hour-ending rows)
        // is 0*24 + 1; the row a 15-min step reads inside the hour is
        // the record's own slot arithmetic, exercised through row_at's
        // caller (the evaluator's interpolate layout), so here the
        // record is asserted.
        assert_eq!(addressing.record_at(t).expect("addressable"), 1);
    }

    /// Regression: non-DST running path produces correct schedule index after Feb 29.
    ///
    /// The original non-DST fallback used `(step + schedule_start_offset) % len`,
    /// which accumulates the step counter linearly. After Feb 29 in a leap year,
    /// the step counter is +1 relative to the adjusted doy0, permanently shifting
    /// the schedule by one day for the remainder of the year.
    #[test]
    fn non_dst_running_path_handles_leap_year_feb_29() {
        let n = 8760;
        // Schedule where each row has value == row_index for easy verification.
        let base = utc_offset().with_ymd_and_hms(2007, 1, 1, 0, 0, 0).unwrap();
        let timestamps: Vec<_> = (0..n).map(|i| base + Duration::hours(i as i64)).collect();
        let row_values: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut col_idx = HashMap::new();
        col_idx.insert("hour_idx".to_string(), 0);
        let schedule = ScheduleTimeSeries {
            timestamps: Arc::new(timestamps),
            column_names: vec!["hour_idx".to_string()],
            columns: vec![ScheduleColumn::from_values(row_values)],
            column_index: col_idx,
            source_step_secs: 3600,
            column_aggregations: vec![],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        };
        let weather = WeatherTimeSeries {
            meta: WeatherMeta {
                location: "Test".to_string(),
                latitude: 40.0,
                longitude: -74.0,
                timezone_offset_h: -5.0,
                elevation_m: 10.0,
                wf_allows_leap_years: true,
                source_step_secs: 3600,
                record_label: hares_input::RecordLabel::IntervalEnd,
                stamp_convention: hares_input::StampConvention::Standard,
                data_period: hares_input::DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: hares_input::PressureSource::Explicit,
                timezone_source: hares_input::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: vec![20.0; n],
            dew_point_c: vec![10.0; n],
            rel_humidity_pct: vec![50.0; n],
            pressure_kpa: vec![101.3; n],
            ghi_w_m2: vec![0.0; n],
            dni_w_m2: vec![0.0; n],
            dhi_w_m2: vec![0.0; n],
            wind_speed_m_s: vec![3.0; n],
            wind_dir_deg: vec![180.0; n],
            opaque_sky_cover: vec![2.0; n],
            horizontal_infrared_w_m2: vec![300.0; n],
            sky_temp_c: vec![5.0; n],
            ground_temp_c: vec![8.0; n],
            liquid_precip_m: vec![0.0; n],
            surface_albedo: None,
        };

        let est = FixedOffset::west_opt(5 * 3600).expect("offset");
        let start = est.with_ymd_and_hms(2024, 2, 28, 0, 0, 0).unwrap();
        let mut mgr = EnvironmentManager::new(
            weather,
            schedule,
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None, // no DST
        )
        .expect("manager");

        // Simulate 72 hours: Feb 28 00:00 through March 1 23:00.
        let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(72));

        // Feb 28 00:00 (step 0): doy0=58, no adjustment → 58*24+0 = 1392
        // Feb 29 00:00 (step 24): doy0=59, not >59, no adjustment → 59*24+0 = 1416
        // Mar  1 00:00 (step 48): doy0=60, adjusted -1 → 59*24+0 = 1416
        for step in 0..72u64 {
            let env = mgr.update(&clock, &[]).unwrap();
            let got = env
                .domains
                .schedule
                .get()
                .and_then(|d| d.custom_payload.as_ref())
                .and_then(|p| p.first())
                .copied()
                .expect("schedule domain payload");

            let sim_time = clock.current_time();
            let doy0 = u64::from(hares_types::schedule_day_ordinal(&sim_time)) - 1;
            let expected = (doy0 * 24 + sim_time.hour() as u64) as f64;

            assert!(
                (got - expected).abs() < 1e-6,
                "step {step}: civil {sim_time}, expected row {expected}, got {got}"
            );

            // Specific assertions at the key transition points.
            if step == 24 {
                assert!(
                    (got - 1416.0).abs() < 1e-6,
                    "Feb 29 00:00 should index schedule row 1416 (day 59), got {got}"
                );
            }
            if step == 48 {
                assert!(
                    (got - 1416.0).abs() < 1e-6,
                    "March 1 00:00 leap year should index schedule row 1416 \
                     (adjusted doy0 59), got {got} — step-counter bug would produce 1440"
                );
            }

            if clock.next().is_none() {
                break;
            }
        }
    }

    // ---------------------------------------------------------------

    /// Various climate offsets produce correct temperatures.
    #[test]
    fn weather_offset_winter_vs_summer() {
        // 8760-row annual weather: index i has temp = -20 + i * (50/8760)
        // So index 0 = -20 C (Jan), index 4380 ~ 5 C (Jul)
        let n = 8760;
        let mut weather = weather_series();
        weather.dry_bulb_c = (0..n)
            .map(|i| -20.0 + (i as f64) * 50.0 / (n as f64))
            .collect();
        weather.dew_point_c = vec![0.0; n];
        weather.rel_humidity_pct = vec![50.0; n];
        weather.pressure_kpa = vec![101.3; n];
        weather.ghi_w_m2 = vec![0.0; n];
        weather.dni_w_m2 = vec![0.0; n];
        weather.dhi_w_m2 = vec![0.0; n];
        weather.wind_speed_m_s = vec![3.0; n];
        weather.wind_dir_deg = vec![180.0; n];
        weather.opaque_sky_cover = vec![2.0; n];
        weather.horizontal_infrared_w_m2 = vec![300.0; n];
        weather.sky_temp_c = vec![5.0; n];
        weather.ground_temp_c = vec![8.0; n];
        weather.liquid_precip_m = vec![0.0; n];
        weather.surface_albedo = None;

        // Start Jan 1 00:00 -> offset 0 -> temp ~ -20 C
        let jan_start = utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let mut mgr = EnvironmentManager::new(
            weather.clone(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            jan_start,
            None,
        )
        .expect("jan");
        let clock_jan = SimClock::new(jan_start, Duration::hours(1), Duration::hours(1));
        let env_jan = mgr.update(&clock_jan, &[]).unwrap();
        assert!(
            env_jan.weather.outdoor_temp_c < -15.0,
            "January start should be cold, got {}",
            env_jan.weather.outdoor_temp_c
        );
        let mains_jan = env_jan
            .domains
            .mains_water
            .get()
            .and_then(|d| d.custom_payload.as_ref())
            .and_then(|p| p.first())
            .copied()
            .expect("mains domain payload");
        assert!(
            (2.0..=8.0).contains(&mains_jan),
            "January mains should be near winter trough (2-8C), got {}",
            mains_jan
        );

        // Start Jul 1 00:00 → offset ~4344 → temp should be positive
        let jul_start = utc_offset().with_ymd_and_hms(2024, 7, 1, 0, 0, 0).unwrap();
        let mut mgr = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            jul_start,
            None,
        )
        .expect("jul");
        let clock_jul = SimClock::new(jul_start, Duration::hours(1), Duration::hours(1));
        let env_jul = mgr.update(&clock_jul, &[]).unwrap();
        assert!(
            env_jul.weather.outdoor_temp_c > 0.0,
            "July start should be warm, got {}",
            env_jul.weather.outdoor_temp_c
        );
        let mains_jul = env_jul
            .domains
            .mains_water
            .get()
            .and_then(|d| d.custom_payload.as_ref())
            .and_then(|p| p.first())
            .copied()
            .expect("mains domain payload");
        assert!(
            (12.0..=22.0).contains(&mains_jul),
            "July mains should be near summer peak (12-22C), got {}",
            mains_jul
        );
        assert!(
            mains_jul > mains_jan + 5.0,
            "mains temperature should vary seasonally, jan={} jul={}",
            mains_jan,
            mains_jul
        );
    }

    /// `WeatherState.mains_temp_c` must be populated from the Burch-Christensen
    /// model and differ from the static 10°C fallback for a real climate.
    #[test]
    fn weather_state_mains_temp_c_is_populated_and_not_constant() {
        // 8760-row annual weather with enough seasonal variation to produce
        // a mains temperature that differs from the 10°C fallback.
        let n = 8760;
        let mut weather = weather_series();
        weather.dry_bulb_c = (0..n)
            .map(|i| -10.0 + (i as f64) * 30.0 / (n as f64))
            .collect();
        weather.dew_point_c = vec![0.0; n];
        weather.rel_humidity_pct = vec![50.0; n];
        weather.pressure_kpa = vec![101.3; n];
        weather.ghi_w_m2 = vec![0.0; n];
        weather.dni_w_m2 = vec![0.0; n];
        weather.dhi_w_m2 = vec![0.0; n];
        weather.wind_speed_m_s = vec![3.0; n];
        weather.wind_dir_deg = vec![180.0; n];
        weather.opaque_sky_cover = vec![2.0; n];
        weather.horizontal_infrared_w_m2 = vec![300.0; n];
        weather.sky_temp_c = vec![5.0; n];
        weather.ground_temp_c = vec![8.0; n];
        weather.liquid_precip_m = vec![0.0; n];
        weather.surface_albedo = None;

        let start = utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let mut mgr = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .expect("manager");

        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));
        let env = mgr.update(&clock, &[]).unwrap();

        // The field must be finite and populated.
        assert!(
            env.weather.mains_temp_c.is_finite(),
            "mains_temp_c must be finite, got {}",
            env.weather.mains_temp_c
        );
        // For a moderate US-like climate the annual average is ~5 C, so mains in
        // winter (January) will be well below the 10°C fallback default.
        assert!(
            env.weather.mains_temp_c < 10.0,
            "January mains_temp_c ({}) should be below 10°C fallback for a cold-start climate",
            env.weather.mains_temp_c
        );
    }

    /// For a Northern-hemisphere site, mains temp at day 1 (winter) must be
    /// strictly lower than mains temp at day 180 (summer).
    #[test]
    fn mains_temp_c_winter_lower_than_summer_northern_hemisphere() {
        let n = 8760;
        let mut weather = weather_series();
        // Moderate US climate: annual avg ~10°C, range ~28°C.
        weather.dry_bulb_c = (0..n)
            .map(|i| {
                let day_frac = (i as f64) / (n as f64);
                10.0 + 14.0 * (2.0 * std::f64::consts::PI * (day_frac - 0.5)).sin()
            })
            .collect();
        weather.dew_point_c = vec![0.0; n];
        weather.rel_humidity_pct = vec![50.0; n];
        weather.pressure_kpa = vec![101.3; n];
        weather.ghi_w_m2 = vec![0.0; n];
        weather.dni_w_m2 = vec![0.0; n];
        weather.dhi_w_m2 = vec![0.0; n];
        weather.wind_speed_m_s = vec![3.0; n];
        weather.wind_dir_deg = vec![180.0; n];
        weather.opaque_sky_cover = vec![2.0; n];
        weather.horizontal_infrared_w_m2 = vec![300.0; n];
        weather.sky_temp_c = vec![5.0; n];
        weather.ground_temp_c = vec![8.0; n];
        weather.liquid_precip_m = vec![0.0; n];
        weather.surface_albedo = None;

        // Day 1 of year (Jan 1, winter).
        let winter_start = utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        let mut mgr_winter = EnvironmentManager::new(
            weather.clone(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            winter_start,
            None,
        )
        .expect("winter manager");
        let clock_winter = SimClock::new(winter_start, Duration::hours(1), Duration::hours(1));
        let env_winter = mgr_winter.update(&clock_winter, &[]).unwrap();
        let mains_winter = env_winter.weather.mains_temp_c;

        // Day 180 of year (~late June, summer).
        let summer_start = utc_offset().with_ymd_and_hms(2024, 6, 28, 0, 0, 0).unwrap();
        let mut mgr_summer = EnvironmentManager::new(
            weather,
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            summer_start,
            None,
        )
        .expect("summer manager");
        let clock_summer = SimClock::new(summer_start, Duration::hours(1), Duration::hours(1));
        let env_summer = mgr_summer.update(&clock_summer, &[]).unwrap();
        let mains_summer = env_summer.weather.mains_temp_c;

        assert!(
            mains_winter < mains_summer,
            "Northern hemisphere: winter mains ({mains_winter:.2}°C) must be \
             lower than summer mains ({mains_summer:.2}°C)"
        );
    }

    #[test]
    fn register_pv_surface_deduplicates() {
        let mut env = manager();
        let initial_count = env.surface_count();
        env.register_pv_surface(pv_surface(999_999)).unwrap();
        assert_eq!(env.surface_count(), initial_count + 1);
        env.register_pv_surface(pv_surface(999_999)).unwrap();
        assert_eq!(env.surface_count(), initial_count + 1);
    }

    #[test]
    fn retain_pv_surfaces_drops_only_unreferenced_pv_surfaces() {
        let mut env = manager();
        let envelope_ids: Vec<u32> = env
            .surface_geometry()
            .iter()
            .map(|s| s.surface_id)
            .collect();
        env.register_pv_surface(pv_surface(999_999)).unwrap();
        env.register_pv_surface(pv_surface(888_888)).unwrap();
        assert_eq!(env.surface_count(), envelope_ids.len() + 2);

        // Only the still-referenced orientation survives; the envelope
        // surfaces are untouched.
        env.retain_pv_surfaces(&[888_888]);
        let ids: Vec<u32> = env
            .surface_geometry()
            .iter()
            .map(|s| s.surface_id)
            .collect();
        assert_eq!(ids.len(), envelope_ids.len() + 1);
        assert!(ids.starts_with(&envelope_ids));
        assert!(ids.contains(&888_888));
        assert!(!ids.contains(&999_999));
    }

    #[test]
    fn retain_pv_surfaces_keeps_an_envelope_surface_a_panel_reused() {
        let mut env = manager();
        let envelope_count = env.surface_count();
        // A caller-supplied PV surface id can coincide with an envelope
        // boundary id; the registration dedups the geometry.
        let envelope_id = env.surface_geometry()[0].surface_id;
        env.register_pv_surface(pv_surface(envelope_id)).unwrap();
        assert_eq!(env.surface_count(), envelope_count);

        // Dropping every orientation must not remove the envelope surface.
        env.retain_pv_surfaces(&[]);
        assert_eq!(env.surface_count(), envelope_count);
        assert_eq!(env.surface_geometry()[0].surface_id, envelope_id);
    }

    #[test]
    fn reconcile_pv_roof_coverage_sums_per_surface_and_ignores_non_envelope_ids() {
        let mut env = manager();
        let roof_id = env.surface_geometry()[0].surface_id;
        let roof_area = env.surface_geometry()[0].area_m2;

        // Two panels on one envelope surface sum their collector area; an id
        // beyond the envelope prefix is not a surface and contributes nothing.
        env.reconcile_pv_roof_coverage(&[(roof_id, 4000.0), (roof_id, 1500.0), (999_999, 1000.0)]);
        let expected = 4000.0 * crate::COLLECTOR_AREA_PER_W / roof_area
            + 1500.0 * crate::COLLECTOR_AREA_PER_W / roof_area;
        assert_eq!(env.pv_roof_coverage(roof_id), Some(expected));
        assert_eq!(env.pv_roof_coverage(999_999), None);

        // A resized panel replaces the old coverage, not adds to it.
        env.reconcile_pv_roof_coverage(&[(roof_id, 1000.0)]);
        let resized = 1000.0 * crate::COLLECTOR_AREA_PER_W / roof_area;
        assert_eq!(env.pv_roof_coverage(roof_id), Some(resized));

        // No attachments leaves no roof shaded.
        env.reconcile_pv_roof_coverage(&[]);
        assert_eq!(env.pv_roof_coverage(roof_id), None);
    }

    fn dark(surface_id: u32) -> SurfaceIrradiance {
        SurfaceIrradiance {
            surface_id,
            direct_w_m2: 0.0,
            diffuse_w_m2: 0.0,
            reflected_w_m2: 0.0,
            angle_of_incidence_rad: 0.0,
        }
    }

    fn pv_surface(surface_id: u32) -> SurfaceGeometry {
        SurfaceGeometry {
            surface_id,
            azimuth_deg: 180.0,
            tilt_deg: 30.0,
            area_m2: 1.0,
            omni_directional: false,
            overhang: None,
        }
    }

    #[test]
    fn projection_plan_deduplicates_only_identical_overhang_orientations() {
        let deep = OverhangGeometry::new(1.5, 0.5, 2.0).expect("valid overhang");
        let shallow = OverhangGeometry::new(0.6, 0.2, 2.0).expect("valid overhang");
        let surfaces: Vec<_> = [None, Some(deep), Some(shallow), Some(deep)]
            .into_iter()
            .enumerate()
            .map(|(index, overhang)| SurfaceGeometry {
                surface_id: index as u32,
                tilt_deg: 90.0,
                overhang,
                ..pv_surface(index as u32)
            })
            .collect();

        let plan = SolarProjectionPlan::build(&surfaces, &std::collections::HashMap::new());

        assert_eq!(
            plan.unique_orientations.len(),
            3,
            "unshaded, deep and shallow orientations each evaluate once"
        );
        assert_ne!(plan.surface_to_orient[0].1, plan.surface_to_orient[1].1);
        assert_ne!(plan.surface_to_orient[1].1, plan.surface_to_orient[2].1);
        assert_eq!(
            plan.surface_to_orient[1].1, plan.surface_to_orient[3].1,
            "identical overhang geometry shares one orientation slot"
        );
    }

    fn override_for(env: &EnvironmentManager, skip: u32) -> Vec<Vec<SurfaceIrradiance>> {
        let row: Vec<SurfaceIrradiance> = env
            .surface_geometry()
            .iter()
            .filter(|s| s.surface_id != skip)
            .map(|s| dark(s.surface_id))
            .collect();
        vec![row; 2]
    }

    fn manager() -> EnvironmentManager {
        EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            ts(0),
            None,
        )
        .unwrap()
    }

    #[test]
    fn a_solar_override_must_carry_every_pv_surface() {
        let mut env = manager();
        env.register_pv_surface(pv_surface(999_999)).unwrap();
        let err = env
            .set_solar_override(override_for(&env, 999_999))
            .unwrap_err();
        assert_eq!(
            err,
            HaresError::SolarOverrideMissingSurface {
                timestep: 0,
                surface_id: 999_999
            }
        );
        assert!(!env.has_solar_override());
        env.set_solar_override(override_for(&env, u32::MAX))
            .expect("an override carrying the PV surface is accepted");
        assert!(env.has_solar_override());
    }

    #[test]
    fn a_pv_surface_the_active_override_lacks_is_rejected() {
        let mut env = manager();
        env.set_solar_override(override_for(&env, u32::MAX))
            .unwrap();
        let surfaces = env.surface_count();
        let err = env.register_pv_surface(pv_surface(999_999)).unwrap_err();
        assert_eq!(
            err,
            HaresError::SolarOverrideMissingSurface {
                timestep: 0,
                surface_id: 999_999
            }
        );
        assert_eq!(env.surface_count(), surfaces);
    }

    #[test]
    fn an_empty_solar_override_is_rejected() {
        let mut env = manager();
        assert!(env.set_solar_override(Vec::new()).is_err());
        assert!(!env.has_solar_override());
    }

    #[test]
    fn pv_roof_shading_reduces_irradiance() {
        use chrono::Duration as ChronoDuration;
        let start = ts(12);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();

        let clock = SimClock::new(
            start,
            ChronoDuration::seconds(3600),
            ChronoDuration::hours(1),
        );

        // Get baseline irradiance on first surface.
        let baseline = env.update(&clock, &[]).unwrap();
        let surface_0_id = baseline.weather.solar_irradiance[0].surface_id;
        let baseline_direct = baseline.weather.solar_irradiance[0].direct_w_m2;

        assert!(
            baseline_direct > 0.0,
            "the noon fixture needs direct sun to prove shading"
        );

        // Set 50% coverage on that surface. The dense plan slot must scale the
        // next computed row by exactly the legacy multiplication.
        env.set_pv_roof_coverage(surface_0_id, 0.5);
        let shaded = env.update(&clock, &[]).unwrap();
        let shaded_direct = shaded.weather.solar_irradiance[0].direct_w_m2;
        assert_eq!(
            shaded_direct.to_bits(),
            (baseline_direct * 0.5).to_bits(),
            "50% coverage must halve the computed direct beam bit for bit"
        );
    }

    /// The solar override stays authoritative and PV roof coverage still scales
    /// it: the override's rows are published in the override's own order, and a
    /// covered surface's direct, diffuse and reflected components are reduced
    /// by `(1 - coverage)` while its angle of incidence is untouched.
    #[test]
    fn solar_override_rows_are_scaled_by_pv_roof_coverage() {
        let start = ts(0);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));
        let ids: Vec<u32> = env
            .surface_geometry()
            .iter()
            .map(|surface| surface.surface_id)
            .collect();
        let row: Vec<SurfaceIrradiance> = ids
            .iter()
            .rev()
            .map(|&surface_id| SurfaceIrradiance {
                surface_id,
                direct_w_m2: 100.0,
                diffuse_w_m2: 50.0,
                reflected_w_m2: 25.0,
                angle_of_incidence_rad: 1.0,
            })
            .collect();
        env.set_solar_override(vec![row]).unwrap();
        env.set_pv_roof_coverage(ids[1], 0.25);

        let state = env.update(&clock, &[]).unwrap();
        assert_eq!(state.weather.solar_irradiance.len(), ids.len());
        for (index, irr) in state.weather.solar_irradiance.iter().enumerate() {
            let scale: f64 = if irr.surface_id == ids[1] { 0.75 } else { 1.0 };
            assert_eq!(
                irr.surface_id,
                ids[ids.len() - 1 - index],
                "the override's own order"
            );
            assert_eq!(irr.direct_w_m2.to_bits(), (100.0 * scale).to_bits());
            assert_eq!(irr.diffuse_w_m2.to_bits(), (50.0 * scale).to_bits());
            assert_eq!(irr.reflected_w_m2.to_bits(), (25.0 * scale).to_bits());
            assert_eq!(irr.angle_of_incidence_rad.to_bits(), 1.0_f64.to_bits());
        }
    }

    /// `update_in_place_preserving_zones` writes exactly what the
    /// `feed_zones` + `update_in_place` pair writes for the same zones and
    /// step: the preserved zones are the fed ones, and the scheduled-space
    /// air reads them either way. The conditioned-zone temperature evolves
    /// across the steps, so the blend's dependence on the live zones is
    /// exercised rather than a constant.
    #[test]
    fn preserving_zones_matches_the_feed_and_update_pair() {
        let start = ts(0);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();
        env.set_ambient_locations([
            AmbientLocation::OtherHeatedSpace,
            AmbientLocation::OtherHousingUnit,
        ])
        .expect("the building has a conditioned zone");
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        let base = env.update(&clock, &[]).unwrap();

        for step in 0..4 {
            let zones = conditioned_zone_state(20.0 + step as f64 * 1.5);

            let mut fed = base.clone();
            env.feed_zones(&zones);
            env.update_in_place(&mut fed, &clock).unwrap();

            let mut preserved = base.clone();
            preserved.zones = zones.clone();
            env.update_in_place_preserving_zones(&mut preserved, &clock)
                .unwrap();

            assert_eq!(fed, preserved, "step {step}: the two update paths diverge");
            assert_ambient_air_bits_equal(
                &fed.ambient_other_space_c,
                &preserved.ambient_other_space_c,
                step,
            );
        }
    }

    /// A caller starting from an empty state receives the manager's initial
    /// zones; after that seeding, the preserving update owns no second copy.
    #[test]
    fn preserving_zones_seeds_an_empty_state_from_the_manager() {
        let mut env = manager();
        let clock = SimClock::new(ts(0), Duration::hours(1), Duration::hours(1));
        let expected = env.update(&clock, &[]).unwrap();
        let mut state = expected.clone();
        state.zones.clear();

        env.update_in_place_preserving_zones(&mut state, &clock)
            .unwrap();

        assert_eq!(state, expected);
    }

    /// `update_in_place_preserving_zones` computes the scheduled-space air
    /// from the zones the caller holds in `state`, not from the manager's
    /// internal buffer: a state carrying a conditioned zone the manager never
    /// saw blends that zone, so a stale internal buffer cannot leak into the
    /// air.
    #[test]
    fn preserving_zones_reads_the_callers_zones_for_scheduled_space_air() {
        let start = ts(0);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();
        env.set_ambient_locations([AmbientLocation::OtherHousingUnit])
            .expect("the building has a conditioned zone");
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        let mut state = env.update(&clock, &[]).unwrap();

        // The manager's internal buffer holds the construction zones; give
        // the state a deliberately different conditioned zone.
        state.zones = conditioned_zone_state(30.0);
        env.update_in_place_preserving_zones(&mut state, &clock)
            .unwrap();
        let air = state
            .ambient_other_space_c
            .other_housing_unit
            .expect("the occupied placement is computed");
        assert_eq!(
            air.dry_bulb_c.to_bits(),
            30.0_f64.to_bits(),
            "the housing-unit air must read the caller's zone, got {}",
            air.dry_bulb_c
        );
    }

    /// Asserts two scheduled-space air results are bit-identical, `-0.0` and
    /// `0.0` distinguished.
    fn assert_ambient_air_bits_equal(
        a: &AmbientOtherSpaceTemps,
        b: &AmbientOtherSpaceTemps,
        step: usize,
    ) {
        let slots = [
            (
                "other_heated_space",
                a.other_heated_space,
                b.other_heated_space,
            ),
            (
                "other_multifamily_buffer_space",
                a.other_multifamily_buffer_space,
                b.other_multifamily_buffer_space,
            ),
            (
                "other_non_freezing_space",
                a.other_non_freezing_space,
                b.other_non_freezing_space,
            ),
            (
                "other_housing_unit",
                a.other_housing_unit,
                b.other_housing_unit,
            ),
        ];
        for (name, left, right) in slots {
            match (left, right) {
                (Some(left), Some(right)) => {
                    assert_eq!(
                        left.dry_bulb_c.to_bits(),
                        right.dry_bulb_c.to_bits(),
                        "step {step}: {name} dry bulb bits"
                    );
                    assert_eq!(
                        left.wet_bulb_c.to_bits(),
                        right.wet_bulb_c.to_bits(),
                        "step {step}: {name} wet bulb bits"
                    );
                }
                (None, None) => {}
                _ => panic!("step {step}: {name} presence differs between the two paths"),
            }
        }
    }

    /// `update_in_place` allocates nothing in steady state on the computed,
    /// solar-override, PV-roof-coverage, and zone-preserving paths: the
    /// projection plan, its scratch and the step's buffers are all sized
    /// before the measured steps, so each step is a pure write into retained
    /// capacity. The counting allocator is installed by this crate's test
    /// build.
    #[test]
    fn update_in_place_allocates_nothing_in_steady_state() {
        use hares_types::alloc_count::thread_allocations;

        // Prime the allocator's installed flag so both reads below are `Some`.
        std::hint::black_box(Box::new(0u8));

        let start = ts(0);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building_with_overhung_window(),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        let mut state = env.update(&clock, &[]).unwrap();

        // The computed path: the first swaps settle the state's solar vec and
        // the domain slots' retained capacity.
        for _ in 0..3 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let before = thread_allocations().expect("the test build installs the counting allocator");
        for _ in 0..4 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let after = thread_allocations().expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "the computed path allocated {} times in steady state",
            after - before
        );

        // The preserving-zones path, the dwelling's own update: the live
        // zones stay in `state` and the scheduled-space air reads them, so
        // the step allocates nothing here either.
        env.set_ambient_locations([AmbientLocation::OtherHeatedSpace])
            .expect("the building has a conditioned zone");
        for _ in 0..3 {
            env.update_in_place_preserving_zones(&mut state, &clock)
                .unwrap();
        }
        let before = thread_allocations().expect("the test build installs the counting allocator");
        for _ in 0..4 {
            env.update_in_place_preserving_zones(&mut state, &clock)
                .unwrap();
        }
        let after = thread_allocations().expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "the preserving-zones path allocated {} times in steady state",
            after - before
        );

        // The solar-override path with PV coverage: the override's rows are
        // copied into the retained buffer and shaded by surface id.
        let roof_id = env.surface_geometry()[0].surface_id;
        env.set_pv_roof_coverage(roof_id, 0.25);
        env.set_solar_override(override_for(&env, u32::MAX))
            .unwrap();
        for _ in 0..2 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let before = thread_allocations().expect("the test build installs the counting allocator");
        for _ in 0..4 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let after = thread_allocations().expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "the solar-override path allocated {} times in steady state",
            after - before
        );

        // The PV-roof-coverage path: the dense coverage column scales the
        // computed rows without touching the map.
        env.clear_solar_override();
        for _ in 0..2 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let before = thread_allocations().expect("the test build installs the counting allocator");
        for _ in 0..4 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let after = thread_allocations().expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "the PV-roof-coverage path allocated {} times in steady state",
            after - before
        );
    }

    /// A multi-bus grid override allocates nothing in steady state: the
    /// in-place update clears the retained `sub_buses` vector and refills it
    /// from the override, so the second and later steps reuse the capacity
    /// the first step grew. This is the path a dwelling with an inline UPS
    /// sub-bus runs every step.
    #[test]
    fn multi_bus_grid_override_allocates_nothing_in_steady_state() {
        use hares_types::alloc_count::thread_allocations;

        std::hint::black_box(Box::new(0u8));

        let start = ts(0);
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();
        env.set_grid_override(GridState {
            voltage_pu: 1.0,
            frequency_hz: 60.0,
            nominal_frequency_hz: 60.0,
            island_bus_voltage_pu: None,
            main_energized_fraction: 1.0,
            sub_buses: vec![
                hares_types::SubBusGridState::new(hares_types::BusId(1)),
                hares_types::SubBusGridState::new(hares_types::BusId(2)),
            ],
        });
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
        let mut state = env.update(&clock, &[]).unwrap();

        // The first steps grow `state.grid.sub_buses` to the override's
        // length; the measured steps then reuse that capacity.
        for _ in 0..3 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        assert_eq!(state.grid.sub_buses.len(), 2, "the override's buses landed");
        let before = thread_allocations().expect("the test build installs the counting allocator");
        for _ in 0..4 {
            env.update_in_place(&mut state, &clock).unwrap();
        }
        let after = thread_allocations().expect("the test build installs the counting allocator");
        assert_eq!(
            after - before,
            0,
            "the multi-bus override path allocated {} times in steady state",
            after - before
        );

        let retained_capacity = state.grid.sub_buses.capacity();
        env.clear_grid_override();
        env.update_in_place(&mut state, &clock).unwrap();
        assert!(
            state.grid.sub_buses.is_empty(),
            "clearing the override must not leave stale sub-bus state behind"
        );
        assert_eq!(state.grid, GridState::default());
        assert_eq!(
            state.grid.sub_buses.capacity(),
            retained_capacity,
            "returning to the base grid must retain the allocation for a later override"
        );
    }

    /// The reconciled roof coverage reaches the computed irradiance, not only
    /// the coverage map: deriving coverage from attachments and rebuilding the
    /// plan scales the published rows on the next step.
    #[test]
    fn reconciled_roof_coverage_scales_the_computed_irradiance() {
        let start = ts(12);
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));
        let new_manager = || {
            EnvironmentManager::new(
                weather_series(),
                schedule_series(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                None,
            )
            .unwrap()
        };

        let mut baseline_env = new_manager();
        let baseline = baseline_env.update(&clock, &[]).unwrap();
        let roof_id = baseline.weather.solar_irradiance[0].surface_id;
        let baseline_direct = baseline.weather.solar_irradiance[0].direct_w_m2;
        assert!(
            baseline_direct > 0.0,
            "the noon step must carry a direct beam for the shading to scale"
        );

        let mut shaded_env = new_manager();
        let roof_area = shaded_env.surface_geometry()[0].area_m2;
        let capacity_w = 0.5 * roof_area / crate::COLLECTOR_AREA_PER_W;
        shaded_env.reconcile_pv_roof_coverage(&[(roof_id, capacity_w)]);
        let shaded = shaded_env.update(&clock, &[]).unwrap();
        let shaded_direct = shaded.weather.solar_irradiance[0].direct_w_m2;
        let ratio = shaded_direct / baseline_direct;
        assert!(
            (ratio - 0.5).abs() < 1e-12,
            "the reconciled coverage must halve the computed direct beam, got ratio {ratio}"
        );
    }

    /// Registering a PV surface appends it to the published irradiance on the
    /// next step, and retaining only the live orientations drops the stale one:
    /// the projection plan rebuilds with the surface list, so no step reads a
    /// surface the roster no longer carries.
    #[test]
    fn published_irradiance_follows_registered_surfaces() {
        let start = ts(12);
        let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));
        let mut env = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building(Some(21.0)),
            StdDuration::from_secs(3600),
            start,
            None,
        )
        .unwrap();

        env.register_pv_surface(pv_surface(999_999)).unwrap();
        let registered: Vec<u32> = env
            .surface_geometry()
            .iter()
            .map(|surface| surface.surface_id)
            .collect();
        let published: Vec<u32> = env
            .update(&clock, &[])
            .unwrap()
            .weather
            .solar_irradiance
            .iter()
            .map(|irr| irr.surface_id)
            .collect();
        assert_eq!(
            published, registered,
            "the registered PV surface must be published in registration order"
        );

        env.retain_pv_surfaces(&[]);
        let registered: Vec<u32> = env
            .surface_geometry()
            .iter()
            .map(|surface| surface.surface_id)
            .collect();
        let published: Vec<u32> = env
            .update(&clock, &[])
            .unwrap()
            .weather
            .solar_irradiance
            .iter()
            .map(|irr| irr.surface_id)
            .collect();
        assert_eq!(
            published, registered,
            "the dropped PV surface must leave the published irradiance"
        );
        assert!(
            !published.contains(&999_999),
            "the retained-away surface must not be published"
        );
    }

    // ---- Regression tests for Kusuda amplitude derivation ----

    /// Regression for Defect 1: leap-year weather (8784 hourly records)
    /// must use 29-day February when computing monthly means for the Kusuda amplitude.
    ///
    /// The bug: `month_days` was hardcoded to `[31, 28, ...]` so February consumed only
    /// 672 samples instead of 696.  With the fix, February has 29 days for leap-year data.
    ///
    /// Fixture: 8784-record series where March has a constant +100°C and all other
    /// months are 0°C.  With correct 29-day February, March mean = 100.0°C exactly,
    /// range = 100.0°C.  With the bug, the 29th February day leaks into March, lowering
    /// the observed March mean below 100°C and shrinking the range.
    #[test]
    fn leap_year_february_uses_29_days_for_monthly_mean() {
        // 8784 hours in a leap year (366 days × 24).
        let n = 8784usize;
        let step_secs = 3600u32; // hourly

        let jan_hours = 31 * 24; // 744
        let feb_hours = 29 * 24; // 696

        // Build dry_bulb_c: March = 100°C, all other months = 0°C.
        // With correct 29-day February, March's slice starts at the right offset
        // and its mean is exactly 100°C, giving range = 100°C.
        // With buggy 28-day February, the 29th Feb day (0°C) leaks into March,
        // lowering the March mean below 100°C and shrinking the range.
        let mut dry_bulb = vec![0.0f64; n];
        let mar_start = jan_hours + feb_hours;
        let mar_end = mar_start + 31 * 24;
        for v in &mut dry_bulb[mar_start..mar_end] {
            *v = 100.0;
        }

        let weather = WeatherTimeSeries {
            meta: WeatherMeta {
                location: "Leap-034".to_string(),
                latitude: 40.0,
                longitude: 0.0,
                timezone_offset_h: 0.0,
                elevation_m: 0.0,
                wf_allows_leap_years: true,
                source_step_secs: step_secs,
                record_label: hares_input::RecordLabel::IntervalEnd,
                stamp_convention: hares_input::StampConvention::Standard,
                data_period: hares_input::DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: hares_input::PressureSource::Explicit,
                timezone_source: hares_input::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: dry_bulb,
            dew_point_c: vec![0.0; n],
            rel_humidity_pct: vec![50.0; n],
            pressure_kpa: vec![101.325; n],
            ghi_w_m2: vec![0.0; n],
            dni_w_m2: vec![0.0; n],
            dhi_w_m2: vec![0.0; n],
            wind_speed_m_s: vec![1.0; n],
            wind_dir_deg: vec![180.0; n],
            opaque_sky_cover: vec![0.0; n],
            horizontal_infrared_w_m2: vec![250.0; n],
            sky_temp_c: vec![0.0; n],
            ground_temp_c: vec![10.0; n],
            liquid_precip_m: vec![0.0; n],
            surface_albedo: None,
        };

        let (_avg, range) = compute_mains_inputs(&weather, step_secs);

        // With correct 29-day February, March mean = 100.0°C exactly, range = 100.0.
        // With buggy 28-day February, March slice starts 24 hours early, absorbing one
        // day of zero temperature from the gap region, lowering the mean to ≈96.77°C
        // and shrinking the range.
        assert!(
            (range - 100.0).abs() < 0.01,
            "expected monthly range = 100.0°C when March is \
             100°C and all other months 0°C in a leap-year (8784-hour) series, \
             but got {range:.4} — indicates February is not using 29-day slice"
        );
    }

    /// Regression for Defect 2: when weather has fewer than 8760 hourly
    /// records, the fallback must derive the amplitude from whatever monthly means are
    /// available, NOT from the instantaneous min/max of the raw hourly series.
    ///
    /// Fixture: 48-hour series (2 days) where values alternate between -20 C and
    /// +20 C, giving an instantaneous range of 40 C.  No full calendar month can be
    /// assembled (31 days minimum), so the correct behaviour is to return amplitude = 0.0
    /// (constant ground temperature equal to annual mean, the physically conservative
    /// choice per Kusuda & Achenbach 1965).
    #[test]
    fn short_weather_fallback_uses_monthly_means_not_instantaneous_extremes() {
        let step_secs = 3600u32;
        let n = 48usize; // 2 days — far less than one full calendar month

        // Alternating -20 C / +20 C: instantaneous range = 40 C.
        let dry_bulb_c: Vec<f64> = (0..n)
            .map(|i| if i % 2 == 0 { -20.0 } else { 20.0 })
            .collect();

        let weather = WeatherTimeSeries {
            meta: WeatherMeta {
                location: "Short-034".to_string(),
                latitude: 40.0,
                longitude: 0.0,
                timezone_offset_h: 0.0,
                elevation_m: 0.0,
                wf_allows_leap_years: true,
                source_step_secs: step_secs,
                record_label: hares_input::RecordLabel::IntervalEnd,
                stamp_convention: hares_input::StampConvention::Standard,
                data_period: hares_input::DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: hares_input::PressureSource::Explicit,
                timezone_source: hares_input::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c,
            dew_point_c: vec![0.0; n],
            rel_humidity_pct: vec![50.0; n],
            pressure_kpa: vec![101.325; n],
            ghi_w_m2: vec![0.0; n],
            dni_w_m2: vec![0.0; n],
            dhi_w_m2: vec![0.0; n],
            wind_speed_m_s: vec![1.0; n],
            wind_dir_deg: vec![180.0; n],
            opaque_sky_cover: vec![0.0; n],
            horizontal_infrared_w_m2: vec![250.0; n],
            sky_temp_c: vec![0.0; n],
            ground_temp_c: vec![0.0; n],
            liquid_precip_m: vec![0.0; n],
            surface_albedo: None,
        };

        let (_avg, range) = compute_mains_inputs(&weather, step_secs);

        // The Burch-Christensen model requires the monthly-mean range.  When fewer
        // than 2 full months are available, the amplitude should be 0.0 (constant
        // ground temperature = annual mean), not the instantaneous 40°C range.
        // The fallback path uses monthly means only (never simple_range on raw temps).
        assert!(
            (range - 0.0).abs() < 1e-9,
            "expected amplitude ≈ 0.0 for 48-hour weather \
             (fewer than one full calendar month), but got {range:.4} — \
             indicates amplitude is derived from instantaneous hourly extremes \
             instead of monthly means"
        );
    }

    /// DoD requirement: a weather series with exactly 2 full months of data
    /// must derive the amplitude from monthly means, not from instantaneous
    /// hourly extremes.  Additionally, a partial third month must not be
    /// included in the accumulation.
    ///
    /// Fixture: 1416-hour series (31 + 28 = 59 days, non-leap 2 months).
    /// January alternates −10°C / +10°C (mean = 0°C, hourly extremes −10..+10).
    /// February alternates +20 C / +40 C (mean = 30 C, hourly extremes +20..+40).
    /// Old Defect-2 code: `simple_range(&temps)` = 40 − (−10) = 50°C.
    /// Correct code: `simple_range(&month_means)` = 30 − 0 = 30°C.
    #[test]
    fn partial_year_two_months_uses_monthly_mean_range() {
        let step_secs = 3600u32;
        let samples_per_day = 24usize;
        let jan_days = 31usize;
        let feb_days = 28usize;
        let jan_samples = jan_days * samples_per_day;
        let feb_samples = feb_days * samples_per_day;
        let n = jan_samples + feb_samples; // 1416 — exactly 2 calendar months

        // January: alternating −10/+10 °C → mean 0 °C, hourly extremes −10..+10
        // February: alternating +20/+40 °C → mean 30 °C, hourly extremes +20..+40
        let mut dry_bulb = vec![0.0f64; n];
        for (h, v) in dry_bulb.iter_mut().enumerate().take(jan_samples) {
            *v = if h % 2 == 0 { -10.0 } else { 10.0 };
        }
        for (h, v) in dry_bulb.iter_mut().enumerate().skip(jan_samples) {
            *v = if h % 2 == 0 { 20.0 } else { 40.0 };
        }

        let weather = WeatherTimeSeries {
            meta: WeatherMeta {
                location: "TwoMonths-034".to_string(),
                latitude: 40.0,
                longitude: 0.0,
                timezone_offset_h: 0.0,
                elevation_m: 0.0,
                wf_allows_leap_years: true,
                source_step_secs: step_secs,
                record_label: hares_input::RecordLabel::IntervalEnd,
                stamp_convention: hares_input::StampConvention::Standard,
                data_period: hares_input::DataPeriod::complete_year(),
                has_embedded_location: true,
                station_wmo: None,
                dst_dates: WeatherDstDates::Absent,
                pressure_source: hares_input::PressureSource::Explicit,
                timezone_source: hares_input::WeatherTimezoneSource::Explicit,
            },
            design_conditions: None,
            stamps: Vec::new(),
            dry_bulb_c: dry_bulb,
            dew_point_c: vec![0.0; n],
            rel_humidity_pct: vec![50.0; n],
            pressure_kpa: vec![101.325; n],
            ghi_w_m2: vec![0.0; n],
            dni_w_m2: vec![0.0; n],
            dhi_w_m2: vec![0.0; n],
            wind_speed_m_s: vec![1.0; n],
            wind_dir_deg: vec![180.0; n],
            opaque_sky_cover: vec![0.0; n],
            horizontal_infrared_w_m2: vec![250.0; n],
            sky_temp_c: vec![0.0; n],
            ground_temp_c: vec![10.0; n],
            liquid_precip_m: vec![0.0; n],
            surface_albedo: None,
        };

        let (_avg, range) = compute_mains_inputs(&weather, step_secs);

        // With two full months available, the loop processes Jan and Feb
        // (cursor advances through each), then breaks on March because
        // cursor + 31*24 > n.  Jan mean = 0 °C, Feb mean = 30 °C,
        // range = 30 °C.  The old Defect-2 path returned 50 °C
        // (instantaneous extremes −10..+40); the fix returns 30 °C.
        assert!(
            (range - 30.0).abs() < 0.01,
            "expected 2-month range = 30.0 °C (Jan mean = 0 °C, Feb mean = 30 °C), \
             but got {range:.4} — indicates amplitude derivation for partial-year \
             data is not using monthly means"
        );
    }

    // ---- Civil-time schedule addressing tests ----

    mod civil_schedule_tests {
        use super::*;

        /// Build an annual hourly schedule (8760 rows) where column 0 holds
        /// `value = hour_of_year` (0..8759), making it easy to verify which
        /// schedule row was selected.
        fn annual_hourly_schedule() -> ScheduleTimeSeries {
            let n = 8760;
            let start = utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
            let timestamps: Vec<DateTime<FixedOffset>> =
                (0..n).map(|i| start + Duration::hours(i as i64)).collect();
            let values: Vec<f64> = (0..n).map(|i| i as f64).collect();
            let mut index = HashMap::new();
            index.insert("hour_idx".to_string(), 0);
            ScheduleTimeSeries {
                timestamps: Arc::new(timestamps),
                column_names: vec!["hour_idx".to_string()],
                columns: vec![ScheduleColumn::from_values(values)],
                column_index: index,
                source_step_secs: 3600,
                column_aggregations: vec![],
                timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
                column_lifecycle: Default::default(),
            }
        }

        /// Build an annual hourly weather series (8760 rows) with constant
        /// values. Only the dry-bulb field varies so we can verify weather
        /// indexing is independent of DST.
        fn annual_hourly_weather() -> WeatherTimeSeries {
            let n = 8760;
            WeatherTimeSeries {
                meta: WeatherMeta {
                    location: "Test".to_string(),
                    latitude: 40.0,
                    longitude: -74.0,
                    timezone_offset_h: -5.0,
                    elevation_m: 10.0,
                    wf_allows_leap_years: true,
                    source_step_secs: 3600,
                    record_label: hares_input::RecordLabel::IntervalEnd,
                    stamp_convention: hares_input::StampConvention::Standard,
                    data_period: hares_input::DataPeriod::complete_year(),
                    has_embedded_location: true,
                    station_wmo: None,
                    dst_dates: WeatherDstDates::Absent,
                    pressure_source: hares_input::PressureSource::Explicit,
                    timezone_source: hares_input::WeatherTimezoneSource::Explicit,
                },
                design_conditions: None,
                stamps: Vec::new(),
                dry_bulb_c: (0..n).map(|i| i as f64 * 0.01).collect(),
                dew_point_c: vec![2.0; n],
                rel_humidity_pct: vec![50.0; n],
                pressure_kpa: vec![101.3; n],
                ghi_w_m2: vec![0.0; n],
                dni_w_m2: vec![0.0; n],
                dhi_w_m2: vec![0.0; n],
                wind_speed_m_s: vec![3.0; n],
                wind_dir_deg: vec![180.0; n],
                opaque_sky_cover: vec![2.0; n],
                horizontal_infrared_w_m2: vec![300.0; n],
                sky_temp_c: vec![5.0; n],
                ground_temp_c: vec![8.0; n],
                liquid_precip_m: vec![0.0; n],
                surface_albedo: None,
            }
        }

        /// Helper: extract the first schedule value from an EnvironmentState.
        fn schedule_val(env: &EnvironmentState) -> f64 {
            env.domains
                .schedule
                .get()
                .and_then(|d| d.custom_payload.as_ref())
                .and_then(|p| p.first())
                .copied()
                .expect("schedule domain payload")
        }

        /// `None` civil_timezone produces the same schedule index as the
        /// pre-DST fixed-offset behavior.
        #[test]
        fn schedule_without_dst_unchanged() {
            // Use 2023 (non-leap year) to isolate DST behaviour from leap-year
            // schedule offset concerns.
            let start = utc_offset().with_ymd_and_hms(2023, 3, 12, 6, 0, 0).unwrap();
            let mut mgr_no_dst = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                None,
            )
            .expect("no-dst manager");
            let clock = SimClock::new(start, Duration::hours(1), Duration::hours(4));
            let env = mgr_no_dst.update(&clock, &[]).unwrap();
            // March 12, 2023 (non-leap): ordinal0 = 70.  Hour 6: row = 70*24 + 6 = 1686.
            let val = schedule_val(&env);
            assert!(
                (val - 1686.0).abs() < 1e-6,
                "expected schedule row 1686, got {val}"
            );
        }

        /// Spring forward (America/New_York, 2023-03-12 at 2:00 AM EST → 3:00 AM EDT):
        /// Civil time jumps from 1:59:59 to 3:00:00. Schedule row for civil
        /// hour 2 AM is never accessed; hour 3 AM is used instead.
        /// Uses 2023 (non-leap year) to isolate DST behaviour from leap-year
        /// schedule offset concerns.
        #[test]
        fn schedule_spring_forward_skips_civil_hour() {
            // EST = UTC-5. At 2023-03-12T07:00:00Z the wall clock is 2:00 AM EST,
            // which is the instant of spring-forward → becomes 3:00 AM EDT.
            let est = FixedOffset::west_opt(5 * 3600).expect("offset");
            let start = est.with_ymd_and_hms(2023, 3, 12, 1, 0, 0).unwrap();

            let mut mgr = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("America/New_York"),
            )
            .expect("dst manager");

            // Step 0 → civil 1:00 AM EST, Step 1 → civil 3:00 AM EDT (skips 2 AM).
            let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(4));
            let env0 = mgr.update(&clock, &[]).unwrap();
            let val0 = schedule_val(&env0);
            // March 12 (non-leap): ordinal0 = 70.  Hour 1: row = 70*24 + 1 = 1681.
            assert!(
                (val0 - 1681.0).abs() < 1e-6,
                "step 0: expected civil hour 1 (row 1681), got {val0}"
            );

            let _ = clock.next(); // advance to step 1
            let env1 = mgr.update(&clock, &[]).unwrap();
            let val1 = schedule_val(&env1);
            // Civil time is now 3:00 AM EDT (skipped 2 AM). Row = 70*24 + 3 = 1683.
            assert!(
                (val1 - 1683.0).abs() < 1e-6,
                "step 1: expected civil hour 3 (row 1683, spring-forward skip), got {val1}"
            );
        }

        /// Fall back (America/New_York, 2023-11-05 at 2:00 AM EDT → 1:00 AM EST):
        /// Civil time 1:00 AM occurs twice. The schedule row for civil hour 1 AM
        /// is reused for both occurrences.
        /// Uses 2023 (non-leap year) to isolate DST behaviour from leap-year
        /// schedule offset concerns.
        #[test]
        fn schedule_fall_back_reuses_civil_hour() {
            // EDT = UTC-4. At 2023-11-05T05:00:00Z the wall clock is 1:00 AM EDT.
            // One hour later (06:00Z), clocks fall back: 1:00 AM EST again.
            let edt = FixedOffset::west_opt(4 * 3600).expect("offset");
            let start = edt.with_ymd_and_hms(2023, 11, 5, 0, 0, 0).unwrap();

            let mut mgr = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("America/New_York"),
            )
            .expect("dst manager");

            // Step 1 → civil 1:00 AM EDT (first occurrence).
            let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(6));
            let _ = clock.next(); // step 1
            let env1 = mgr.update(&clock, &[]).unwrap();
            let val1 = schedule_val(&env1);
            // Nov 5, 2023 = day 308 (ordinal0). Hour 1: row = 308*24 + 1 = 7393.
            assert!(
                (val1 - 7393.0).abs() < 1e-6,
                "first 1 AM: expected row 7393, got {val1}"
            );

            let _ = clock.next(); // step 2 → civil 2:00 AM EDT → falls back to 1:00 AM EST
            let env2 = mgr.update(&clock, &[]).unwrap();
            let val2 = schedule_val(&env2);
            // Civil time is 1:00 AM EST (second occurrence). Same row 7393.
            assert!(
                (val2 - 7393.0).abs() < 1e-6,
                "second 1 AM (fall-back): expected row 7393, got {val2}"
            );
        }

        /// America/Denver at a summer start, for all three origins: the
        /// synthetic annual table reads the civil wall clock (MDT), while
        /// both explicit origins read elapsed time from their own first
        /// timestamp and never apply DST a second time.
        #[test]
        fn denver_summer_start_addresses_each_origin_correctly() {
            let denver = FixedOffset::west_opt(7 * 3600).expect("offset");
            let start = denver.with_ymd_and_hms(2023, 7, 1, 0, 0, 0).unwrap();
            // The run's start is 01:00 civil time in Denver (MDT, UTC-6).
            let tz: chrono_tz::Tz = "America/Denver".parse().unwrap();
            let civil = start.with_timezone(&tz);
            let civil_row = (u64::from(hares_types::schedule_day_ordinal(&civil)) - 1) * 24
                + u64::from(civil.hour());
            assert_eq!(civil_row, 181 * 24 + 1, "the summer start is 01:00 civil");

            let row_for = |origin: ScheduleTimestampOrigin| {
                let schedule = explicit_schedule(8760, start, 3600, origin);
                let mut manager = EnvironmentManager::new(
                    annual_hourly_weather(),
                    schedule,
                    &building(Some(21.0)),
                    StdDuration::from_secs(3600),
                    start,
                    Some("America/Denver"),
                )
                .expect("manager");
                let clock = SimClock::new(start, Duration::hours(1), Duration::hours(2));
                manager.update(&clock, &[]).expect("update").schedule_row
            };

            assert_eq!(
                row_for(ScheduleTimestampOrigin::SyntheticAnnual),
                Some(civil_row as usize),
                "the synthetic table reads the civil wall clock"
            );
            assert_eq!(
                row_for(ScheduleTimestampOrigin::ExplicitOffsetAware),
                Some(0),
                "an offset-aware table reads elapsed instants from its first row"
            );
            assert_eq!(
                row_for(ScheduleTimestampOrigin::ExplicitLocalNaive),
                Some(0),
                "a naive table reads local standard time from its first row"
            );
        }

        /// Observer diagnostics retain both calendars at a civil-midnight
        /// boundary: the weather row stays standard while the civil ordinal
        /// advances.
        #[cfg(feature = "observe")]
        #[test]
        fn observe_civil_ordinal_is_distinct_from_the_standard_ordinal() {
            let est = FixedOffset::west_opt(5 * 3600).expect("offset");
            let start = est.with_ymd_and_hms(2024, 3, 10, 23, 0, 0).unwrap();
            let mut manager = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("America/New_York"),
            )
            .expect("manager");
            let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));

            let env = manager.update(&clock, &[]).expect("update");

            assert_eq!(manager.obs_raw_day_of_year, 70);
            assert_eq!(manager.obs_civil_day_of_year, 71);
            assert_eq!(env.weather.day_of_year, 70.0);
            assert_eq!(env.dst_offset_secs, 3600);
        }

        /// Weather state is identical regardless of whether DST is enabled.
        /// DST only affects schedule indexing, never weather.
        #[test]
        fn weather_unaffected_by_dst_setting() {
            let est = FixedOffset::west_opt(5 * 3600).expect("offset");
            let start = est.with_ymd_and_hms(2024, 6, 21, 12, 0, 0).unwrap();
            let weather = annual_hourly_weather();

            let mut mgr_no_dst = EnvironmentManager::new(
                weather.clone(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                None,
            )
            .expect("no-dst");

            let mut mgr_dst = EnvironmentManager::new(
                weather,
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("America/Denver"),
            )
            .expect("dst");

            let clock = SimClock::new(start, Duration::hours(1), Duration::hours(4));
            let env_no = mgr_no_dst.update(&clock, &[]).unwrap();
            let env_yes = mgr_dst.update(&clock, &[]).unwrap();

            assert_eq!(
                env_no.weather.outdoor_temp_c, env_yes.weather.outdoor_temp_c,
                "dry-bulb must match"
            );
            assert_eq!(
                env_no.weather.pressure_kpa, env_yes.weather.pressure_kpa,
                "pressure must match"
            );
            assert_eq!(
                env_no.weather.wind_speed_m_s, env_yes.weather.wind_speed_m_s,
                "wind speed must match"
            );
        }

        /// A full-year simulation with DST verifies that schedule rows align
        /// with civil time at every hour.
        #[test]
        fn year_round_schedule_alignment() {
            // Use 2023 (non-leap year = 8760 hours) so the loop covers the full year.
            let est = FixedOffset::west_opt(5 * 3600).expect("offset");
            let start = est.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap();

            let mut mgr = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("America/New_York"),
            )
            .expect("year-round manager");

            let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(8760));

            let tz: chrono_tz::Tz = "America/New_York".parse().unwrap();
            for step in 0..8760u64 {
                let sim_time = clock.current_time();
                let civil = sim_time.with_timezone(&tz);
                let expected_row = civil.ordinal0() as u64 * 24 + civil.hour() as u64;
                let env = mgr.update(&clock, &[]).unwrap();
                let got = schedule_val(&env);
                let expected = (expected_row as usize % 8760) as f64;
                assert!(
                    (got - expected).abs() < 1e-6,
                    "step {step}: civil {civil}, expected row {expected}, got {got}"
                );
                if clock.next().is_none() {
                    break;
                }
            }
        }

        /// Invalid timezone string returns an error.
        #[test]
        fn invalid_timezone_returns_error() {
            let start = utc_offset().with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
            let result = EnvironmentManager::new(
                annual_hourly_weather(),
                annual_hourly_schedule(),
                &building(Some(21.0)),
                StdDuration::from_secs(3600),
                start,
                Some("Not/A/Timezone"),
            );
            assert!(
                matches!(result, Err(EnvironmentManagerError::InvalidTimezone(_))),
                "expected InvalidTimezone error, got {result:?}"
            );
        }

        /// A five-day March table at 900 s (the generated table's span and
        /// convention), each row's value its own index, so a read names
        /// its row.
        fn five_day_march_table() -> ScheduleTimeSeries {
            let start = FixedOffset::west_opt(7 * 3600)
                .expect("offset")
                .with_ymd_and_hms(2024, 3, 9, 0, 0, 0)
                .unwrap();
            let n = 6912; // the run's civil span: ordinal(Mar 9) minus one day, five days, at 900 s
            let timestamps: Vec<DateTime<FixedOffset>> = (0..n)
                .map(|i| start + Duration::seconds(900 * i as i64))
                .collect();
            let values: Vec<f64> = (0..n).map(|i| i as f64).collect();
            let mut index = HashMap::new();
            index.insert("row_idx".to_string(), 0);
            ScheduleTimeSeries {
                timestamps: Arc::new(timestamps),
                column_names: vec!["row_idx".to_string()],
                columns: vec![ScheduleColumn::from_values(values)],
                column_index: index,
                source_step_secs: 900,
                column_aggregations: vec![],
                timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
                column_lifecycle: Default::default(),
            }
        }

        /// The documented cyclic-addressing convention's DST edge: a
        /// five-day March run at 900 s over
        /// America/Denver's 2024 spring-forward. The table spans the run
        /// in fixed-offset time, each row's value its own index; after
        /// the spring-forward the civil clock runs up to 3600 s past the
        /// table's end, and the run's last four steps' civil addresses
        /// fall past the span. The addressing is CYCLIC past the span
        /// (the schedule-table convention; see
        /// docs/alignment/DIVERGENCES.md, "Schedule addressing is cyclic
        /// past the table's span"): the tail reads the cycle's opening
        /// rows, the January rows. A hold-the-end clamp was assessed and
        /// rejected against this convention: it would break the pinned
        /// periodic-read tests (`schedule_index_wraps_after_schedule_length`,
        /// `schedule_value_is_loaded_each_timestep`).
        #[test]
        fn dst_run_tail_past_the_generated_tables_span_wraps_per_the_cyclic_convention() {
            let start = FixedOffset::west_opt(7 * 3600)
                .expect("offset")
                .with_ymd_and_hms(2024, 3, 9, 0, 0, 0)
                .unwrap();
            let mut mgr = EnvironmentManager::new(
                annual_hourly_weather(),
                five_day_march_table(),
                &building(Some(21.0)),
                StdDuration::from_secs(900),
                start,
                Some("America/Denver"),
            )
            .expect("dst manager");

            // Five days over the 2024 spring-forward (Mar 10 in Denver).
            let mut clock =
                SimClock::new(start, Duration::seconds(900), Duration::seconds(432_000));
            let tz: chrono_tz::Tz = "America/Denver".parse().unwrap();
            let mut tail_rows = Vec::new();
            for step in 0..480u64 {
                let sim_time = clock.current_time();
                let civil = sim_time.with_timezone(&tz);
                let civil_secs = (u64::from(hares_types::schedule_day_ordinal(&civil)) - 1)
                    * 86_400
                    + u64::from(civil.hour()) * 3600
                    + u64::from(civil.minute()) * 60
                    + u64::from(civil.second());
                let row = civil_secs / 900;
                // Cyclic addressing: past the table's span the address
                // wraps to the cycle's start.
                let expected = (row % 6912) as f64;
                let env = mgr.update(&clock, &[]).unwrap();
                let got = schedule_val(&env);
                assert!(
                    (got - expected).abs() < 1e-6,
                    "step {step}: civil {civil}, expected row {expected}, got {got}"
                );
                if row >= 6912 {
                    tail_rows.push((step, got));
                }
                if clock.next().is_none() {
                    break;
                }
            }
            // The convention's edge, exactly: the run's last four steps'
            // civil addresses fall past the table's span and read the
            // cycle's opening rows (January's, e.g. the Occupancy
            // profile's 0.00833 night fraction) rather than holding the
            // end state.
            assert_eq!(
                tail_rows,
                vec![(476, 0.0), (477, 1.0), (478, 2.0), (479, 3.0)],
                "the spring-forward's tail must wrap to the cycle's opening rows per \
                 the documented cyclic convention"
            );
        }
    }

    // ---------------------------------------------------------------
    // Omnidirectional surface geometry tests
    // ---------------------------------------------------------------

    /// Exterior wall with `azimuth_deg: None` must produce a `SurfaceGeometry`
    /// with `omni_directional: true` so the solar loop uses azimuth-averaged
    /// Perez rather than a 180° default.
    #[test]
    fn wall_missing_azimuth_sets_omni_directional_flag() {
        let building = {
            let mut b = building(Some(21.0));
            // Add an exterior wall with no azimuth.
            b.boundaries.push(Boundary {
                exterior_override: None,
                id: "wall-no-az".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 15.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            });
            b
        };
        let manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building,
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let surfaces = manager.surface_geometry();
        let no_az_wall = surfaces
            .iter()
            .find(|s| s.surface_id == 2)
            .expect("wall-no-az surface");
        assert!(
            no_az_wall.omni_directional,
            "exterior wall with missing azimuth must have omni_directional=true, got false"
        );
        // azimuth_deg retained at 180° for non-solar consumers.
        assert!((no_az_wall.azimuth_deg - 180.0).abs() < 1e-9);
    }

    /// Exterior wall with explicit azimuth must have `omni_directional: false`.
    #[test]
    fn wall_with_explicit_azimuth_has_omni_directional_false() {
        let building = building(Some(21.0));
        let manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building,
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let surfaces = manager.surface_geometry();
        for s in surfaces {
            assert!(
                !s.omni_directional,
                "surface {} with explicit azimuth must have omni_directional=false, got true",
                s.surface_id
            );
        }
    }

    /// Exterior roof with missing azimuth must set `omni_directional: true`.
    #[test]
    fn roof_missing_azimuth_sets_omni_directional_flag() {
        let building = {
            let mut b = building(Some(21.0));
            b.boundaries.push(Boundary {
                exterior_override: None,
                id: "roof-no-az".to_string(),
                boundary_type: BoundaryType::Roof,
                area_m2: 80.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(30.0),
                framing_factor: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            });
            b
        };
        let manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building,
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let surfaces = manager.surface_geometry();
        let no_az_roof = surfaces
            .iter()
            .find(|s| s.surface_id == 2)
            .expect("roof-no-az surface");
        assert!(
            no_az_roof.omni_directional,
            "exterior roof with missing azimuth must have omni_directional=true, got false"
        );
    }

    /// Interior wall with missing azimuth must NOT be omnidirectional
    /// (azimuth is irrelevant for interior surfaces — no solar gain).
    #[test]
    fn interior_wall_missing_azimuth_is_not_omni_directional() {
        let building = {
            let mut b = building(Some(21.0));
            b.boundaries.push(Boundary {
                exterior_override: None,
                id: "interior-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 10.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::modelled("conditioned"), // interior surface
                material_layers: vec![],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            });
            b
        };
        let manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building,
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");
        let surfaces = manager.surface_geometry();
        let interior_wall = surfaces
            .iter()
            .find(|s| s.surface_id == 2)
            .expect("interior-wall surface");
        assert!(
            !interior_wall.omni_directional,
            "interior wall with missing azimuth must have omni_directional=false, got true"
        );
    }

    /// Omnidirectional wall must produce lower direct irradiance at solar noon
    /// than the south-facing wall, confirming the azimuth averaging avoids
    /// the south-facing over-estimation bias.
    #[test]
    fn omni_wall_direct_lower_than_south_facing_at_noon() {
        let building = {
            // Keep the existing south and north walls, add an omni wall.
            let mut b = building(Some(21.0));
            b.boundaries.push(Boundary {
                exterior_override: None,
                id: "omni-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: vec![],
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            });
            b
        };
        let mut manager = EnvironmentManager::new(
            weather_series(),
            schedule_series(),
            &building,
            StdDuration::from_secs(3600),
            utc_offset().with_ymd_and_hms(1970, 1, 1, 0, 0, 0).unwrap(),
            None,
        )
        .expect("manager");

        // Solar noon on June 21 at 40°N — south surface 0, north surface 1, omni surface 2.
        let env = manager.update(&clock(), &[]).unwrap();
        let south = &env.weather.solar_irradiance[0];
        let north = &env.weather.solar_irradiance[1];
        let omni = &env.weather.solar_irradiance[2];

        // South must get the most direct beam; north the least.
        assert!(
            south.direct_w_m2 > omni.direct_w_m2,
            "south direct ({:.1}) must exceed omni direct ({:.1}) at solar noon",
            south.direct_w_m2,
            omni.direct_w_m2
        );
        assert!(
            omni.direct_w_m2 > north.direct_w_m2,
            "omni direct ({:.1}) must exceed north direct ({:.1}) — \
             omnidirectional averaging should place it between south and north",
            omni.direct_w_m2,
            north.direct_w_m2
        );
    }

    /// The lazy forcing blocks equal the eager table row for row on bits,
    /// including across the Feb 29 skip window and after the four-block
    /// cache evicts and rebuilds its first block.
    #[test]
    fn lazy_forcing_blocks_match_the_eager_table_bitwise() {
        let start = utc_offset()
            .with_ymd_and_hms(2024, 2, 27, 0, 0, 0)
            .single()
            .expect("start");
        for step_secs in [900u32, 300, 60, 1] {
            let horizon_steps = (3 * 86_400 / u64::from(step_secs)).max(5_400);
            let manager = EnvironmentManager::new_with_options(
                row_indexed_weather(365),
                hourly_schedule(120),
                &building(Some(21.0)),
                StdDuration::from_secs(u64::from(step_secs)),
                start,
                EnvironmentInitOptions {
                    horizon_steps: Some(horizon_steps),
                    ..EnvironmentInitOptions::default()
                },
            )
            .expect("manager");
            let evaluator = &manager.weather_evaluator;
            let last_step = horizon_steps - 1;
            let max_linear = evaluator.start_time
                + chrono::Duration::seconds(
                    i64::from(step_secs) * i64::try_from(last_step).unwrap(),
                );
            let feb29_midnights = if evaluator.skip_feb29 {
                crate::clock::feb29_midnights(evaluator.start_time, max_linear)
            } else {
                Vec::new()
            };
            let spec = ForcingGridSpec {
                weather: Arc::clone(evaluator.file_weather()),
                weather_meta: evaluator.weather_meta.clone(),
                addressing: evaluator.file_addressing().clone(),
                layout: evaluator.file_layout(),
                step_secs,
                start_time: evaluator.start_time,
                skip_feb29: evaluator.skip_feb29,
                feb29_midnights,
                horizon_steps,
                mains_t_annual_avg_c: evaluator.mains_t_annual_avg_c,
                mains_dt_annual_range_c: evaluator.mains_dt_annual_range_c,
                site_pressure_override_kpa: evaluator.site_pressure_override_kpa,
            };
            let eager = build_forcing_table(&spec).expect("the eager table builds");
            let lazy = LazyForcingBlocks::new(spec);
            assert_eq!(lazy.horizon_steps(), horizon_steps);
            assert_eq!(lazy.max_retained_rows(), 4 * 900);
            let assert_row_equal = |step: usize| {
                let expected = eager.row(step);
                let actual = lazy.row_at(step as u64).expect("the lazy row builds");
                assert_eq!(
                    actual.humidity_ratio.to_bits(),
                    expected.humidity_ratio.to_bits(),
                    "step {step} humidity"
                );
                assert_eq!(
                    actual.wet_bulb_c.to_bits(),
                    expected.wet_bulb_c.to_bits(),
                    "step {step} wet bulb"
                );
                assert_eq!(
                    actual.enthalpy_j_kg.to_bits(),
                    expected.enthalpy_j_kg.to_bits(),
                    "step {step} enthalpy"
                );
                assert_eq!(actual.day_of_year, expected.day_of_year, "step {step} day");
                assert_eq!(
                    actual.weather_row_idx, expected.weather_row_idx,
                    "step {step} weather row"
                );
                assert_eq!(
                    actual.solar_altitude_deg.to_bits(),
                    expected.solar_altitude_deg.to_bits(),
                    "step {step} altitude"
                );
                assert_eq!(
                    actual.solar_azimuth_deg.to_bits(),
                    expected.solar_azimuth_deg.to_bits(),
                    "step {step} azimuth"
                );
                assert_eq!(
                    actual.mains_temp_c.to_bits(),
                    expected.mains_temp_c.to_bits(),
                    "step {step} mains"
                );
                #[cfg(feature = "observe")]
                {
                    assert_eq!(actual.raw_day_of_year, expected.raw_day_of_year);
                    assert_eq!(actual.utc_day_of_year, expected.utc_day_of_year);
                }
            };
            for step in [0usize, 900, 1_800, 2_700, 3_600, 4_500, 0] {
                assert_row_equal(step);
            }
            for step in 0..eager.len() {
                assert_row_equal(step);
            }
        }
    }
}
