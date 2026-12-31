//! File-free external weather: the canonical per-tick weather record, the
//! annual climate summary a site without a weather file supplies, and the
//! validated derivation of the environment's fields from them.

use hares_physics::air_properties::standard_pressure_pa;
use hares_physics::psychrometrics::{dew_point, humidity_ratio_from_rh, humidity_ratio_from_tdp};
use serde::{Deserialize, Serialize};

use crate::epw::{
    DHI_MAX_W_M2, DHI_MIN_W_M2, DNI_MAX_W_M2, DNI_MIN_W_M2, DRY_BULB_MAX_C, DRY_BULB_MIN_C,
    GHI_MAX_W_M2, GHI_MIN_W_M2, OPAQUE_SKY_COVER_MAX, OPAQUE_SKY_COVER_MIN, PRESSURE_MAX_KPA,
    PRESSURE_MIN_KPA, RELATIVE_HUMIDITY_MAX, RELATIVE_HUMIDITY_MIN, SkyTempModel,
    WIND_SPEED_MAX_M_S, WIND_SPEED_MIN_M_S, compute_sky_temp_c,
};
use crate::site_location::{
    SiteLocation, is_valid_elevation_m, is_valid_latitude_deg, is_valid_longitude_deg,
    is_valid_utc_offset_h,
};
use crate::weather::{
    DataPeriod, PressureSource, RecordLabel, StampConvention, WeatherDstDates, WeatherError,
    WeatherMeta,
};

const SKY_TEMP_MIN_C: f64 = -150.0;
const SKY_TEMP_MAX_C: f64 = 100.0;
const DEW_POINT_MIN_C: f64 = -100.0;
/// Allowance for last-bit rounding of ResStock's synthesised dew point
/// (observed <= 7.1e-15 C) and independent resampling.
const DEW_POINT_OVER_DRY_BULB_TOLERANCE_C: f64 = 1e-9;
const DEW_POINT_MAX_C: f64 = DRY_BULB_MAX_C + DEW_POINT_OVER_DRY_BULB_TOLERANCE_C;
const CLIMATE_MEAN_MIN_C: f64 = -60.0;
const CLIMATE_MEAN_MAX_C: f64 = 55.0;
const CLIMATE_AMPLITUDE_MAX_C: f64 = 80.0;
const GROUND_PHASE_MIN_DAY: f64 = 1.0;
const GROUND_PHASE_MAX_DAY: f64 = 366.0;

/// One canonical weather tick: the validated, exact-UTC-timestamped step
/// weather an external co-simulator supplies or a caller overrides one step
/// with.
///
/// The seven required fields are the step's observations. The four optional
/// fields are authoritative when supplied; omitted values are derived from
/// the site and the required fields (`pressure_kpa` from the site ISA
/// pressure, `dew_point_c` and humidity from the exact ASHRAE HOF 2021
/// saturation curve, and `sky_temp_c` from the configured sky model with the
/// opaque sky cover). A supplied `dew_point_c` is the single authoritative
/// moisture input: it preserves its bits and derives the humidity ratio
/// through `humidity_ratio_from_tdp`. When `sky_temp_c` is omitted, the
/// dew-point clear-sky models (Clark-Allen and Berdahl-Martin) read that dew
/// point, while the relative-humidity models (Brunt and Idso) read the
/// observed `outdoor_rh_frac`. Construction outside this crate uses
/// [`Self::new`] and the `with_*` builders.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WeatherTick {
    /// Exact UTC epoch second of the step's start; compared with zero skew
    /// against the dwelling clock's UTC instant.
    pub timestamp_unix_s: i64,
    /// Outdoor dry-bulb temperature `C`.
    pub outdoor_drybulb_c: f64,
    /// Outdoor relative humidity as a fraction in `[0, 1]`.
    pub outdoor_rh_frac: f64,
    /// Global horizontal irradiance `[W/m^2]`.
    pub ghi_w_m2: f64,
    /// Direct normal irradiance `[W/m^2]`.
    pub dni_w_m2: f64,
    /// Diffuse horizontal irradiance `[W/m^2]`.
    pub dhi_w_m2: f64,
    /// Wind speed `[m/s]`.
    pub wind_speed_m_s: f64,
    /// Authoritative barometric pressure `[kPa]`, or `None` to derive the
    /// site's ISA pressure from elevation.
    #[serde(default)]
    pub pressure_kpa: Option<f64>,
    /// Authoritative dew point `[C]`, or `None` to derive it and the humidity
    /// ratio from `outdoor_rh_frac` through the exact ASHRAE HOF 2021
    /// saturation curve. When supplied, it drives the humidity ratio and is
    /// preserved verbatim; `outdoor_rh_frac` remains observed and is not
    /// reconciled with it.
    #[serde(default)]
    pub dew_point_c: Option<f64>,
    /// Authoritative sky temperature `[C]`, or `None` to derive it from the
    /// required fields and the configured sky model.
    #[serde(default)]
    pub sky_temp_c: Option<f64>,
    /// Authoritative opaque sky cover `[tenths 0..=10]`, or `None` for clear
    /// sky when deriving the sky temperature.
    #[serde(default)]
    pub opaque_sky_cover: Option<f64>,
}

impl WeatherTick {
    /// A tick with the seven required observations and no authoritative
    /// optional fields.
    #[must_use]
    pub fn new(
        timestamp_unix_s: i64,
        outdoor_drybulb_c: f64,
        outdoor_rh_frac: f64,
        ghi_w_m2: f64,
        dni_w_m2: f64,
        dhi_w_m2: f64,
        wind_speed_m_s: f64,
    ) -> Self {
        Self {
            timestamp_unix_s,
            outdoor_drybulb_c,
            outdoor_rh_frac,
            ghi_w_m2,
            dni_w_m2,
            dhi_w_m2,
            wind_speed_m_s,
            pressure_kpa: None,
            dew_point_c: None,
            sky_temp_c: None,
            opaque_sky_cover: None,
        }
    }

    /// Set the authoritative barometric pressure `[kPa]`.
    #[must_use]
    pub fn with_pressure_kpa(mut self, pressure_kpa: f64) -> Self {
        self.pressure_kpa = Some(pressure_kpa);
        self
    }

    /// Set the authoritative dew point `[C]`.
    #[must_use]
    pub fn with_dew_point_c(mut self, dew_point_c: f64) -> Self {
        self.dew_point_c = Some(dew_point_c);
        self
    }

    /// Set the authoritative sky temperature `[C]`.
    #[must_use]
    pub fn with_sky_temp_c(mut self, sky_temp_c: f64) -> Self {
        self.sky_temp_c = Some(sky_temp_c);
        self
    }

    /// Set the authoritative opaque sky cover `[tenths]`.
    #[must_use]
    pub fn with_opaque_sky_cover(mut self, opaque_sky_cover: f64) -> Self {
        self.opaque_sky_cover = Some(opaque_sky_cover);
        self
    }

    /// Validate every supplied field fail-closed against the physical bounds
    /// the weather parsers enforce.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] naming the field, its range, and the
    /// offending value.
    pub fn validate(&self) -> Result<(), WeatherError> {
        validate_range(
            "outdoor_drybulb_c",
            self.outdoor_drybulb_c,
            DRY_BULB_MIN_C,
            DRY_BULB_MAX_C,
        )?;
        if let Some(value) = self.dew_point_c {
            validate_range("dew_point_c", value, DEW_POINT_MIN_C, DEW_POINT_MAX_C)?;
            if value > self.outdoor_drybulb_c + DEW_POINT_OVER_DRY_BULB_TOLERANCE_C {
                return Err(WeatherError::Validation(format!(
                    "dew_point_c ({value}) exceeds outdoor_drybulb_c ({}) by more than {} C",
                    self.outdoor_drybulb_c, DEW_POINT_OVER_DRY_BULB_TOLERANCE_C
                )));
            }
        }
        validate_range(
            "outdoor_rh_frac",
            self.outdoor_rh_frac,
            RELATIVE_HUMIDITY_MIN,
            RELATIVE_HUMIDITY_MAX,
        )?;
        validate_range("ghi_w_m2", self.ghi_w_m2, GHI_MIN_W_M2, GHI_MAX_W_M2)?;
        validate_range("dni_w_m2", self.dni_w_m2, DNI_MIN_W_M2, DNI_MAX_W_M2)?;
        validate_range("dhi_w_m2", self.dhi_w_m2, DHI_MIN_W_M2, DHI_MAX_W_M2)?;
        validate_range(
            "wind_speed_m_s",
            self.wind_speed_m_s,
            WIND_SPEED_MIN_M_S,
            WIND_SPEED_MAX_M_S,
        )?;
        if let Some(value) = self.pressure_kpa {
            validate_range("pressure_kpa", value, PRESSURE_MIN_KPA, PRESSURE_MAX_KPA)?;
        }
        if let Some(value) = self.sky_temp_c {
            validate_range("sky_temp_c", value, SKY_TEMP_MIN_C, SKY_TEMP_MAX_C)?;
        }
        if let Some(value) = self.opaque_sky_cover {
            validate_range(
                "opaque_sky_cover",
                value,
                OPAQUE_SKY_COVER_MIN,
                OPAQUE_SKY_COVER_MAX,
            )?;
        }
        Ok(())
    }

    /// Resolve the tick into the environment's weather channels, deriving
    /// every omitted value from the required fields, the site elevation and
    /// the sky model.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] when the tick or a derived quantity is
    /// non-finite or unphysical.
    pub fn resolve(
        &self,
        elevation_m: f64,
        sky_model: SkyTempModel,
    ) -> Result<ResolvedWeatherTick, WeatherError> {
        self.validate()?;
        if !is_valid_elevation_m(elevation_m) {
            return Err(WeatherError::Validation(format!(
                "elevation_m must be finite and within [{}, {}] m, got {elevation_m}",
                crate::site_location::ELEVATION_MIN_M,
                crate::site_location::ELEVATION_MAX_M,
            )));
        }
        let pressure_kpa = self
            .pressure_kpa
            .unwrap_or_else(|| standard_pressure_pa(elevation_m) / 1000.0);
        let pressure_pa = pressure_kpa * 1000.0;
        let rel_humidity_pct = self.outdoor_rh_frac * 100.0;
        let (humidity_ratio, dew_point_c) = match self.dew_point_c {
            Some(dew_point_c) => (
                humidity_ratio_from_tdp(dew_point_c, pressure_pa),
                dew_point_c,
            ),
            None => {
                let humidity_ratio = humidity_ratio_from_rh(
                    self.outdoor_drybulb_c,
                    self.outdoor_rh_frac,
                    pressure_pa,
                );
                (humidity_ratio, dew_point(humidity_ratio, pressure_pa))
            }
        };
        if !humidity_ratio.is_finite() || !dew_point_c.is_finite() {
            return Err(WeatherError::Validation(format!(
                "weather tick at {} derives a non-finite humidity state from dry-bulb {} C, \
                 RH {}, dew point {:?}, pressure {} kPa",
                self.timestamp_unix_s,
                self.outdoor_drybulb_c,
                self.outdoor_rh_frac,
                self.dew_point_c,
                pressure_kpa
            )));
        }
        let opaque_sky_cover = self.opaque_sky_cover.unwrap_or(0.0);
        let sky_temp_c = self.sky_temp_c.unwrap_or_else(|| {
            compute_sky_temp_c(
                0.0,
                self.outdoor_drybulb_c,
                dew_point_c,
                rel_humidity_pct,
                opaque_sky_cover,
                sky_model,
            )
        });
        if !sky_temp_c.is_finite() {
            return Err(WeatherError::Validation(format!(
                "weather tick at {} derives a non-finite sky temperature",
                self.timestamp_unix_s
            )));
        }
        Ok(ResolvedWeatherTick {
            dry_bulb_c: self.outdoor_drybulb_c,
            dew_point_c,
            rel_humidity_pct,
            humidity_ratio,
            pressure_kpa,
            ghi_w_m2: self.ghi_w_m2,
            dni_w_m2: self.dni_w_m2,
            dhi_w_m2: self.dhi_w_m2,
            wind_speed_m_s: self.wind_speed_m_s,
            opaque_sky_cover,
            sky_temp_c,
        })
    }
}

/// A [`WeatherTick`]'s derived weather channels, ready for one step's
/// environment evaluation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedWeatherTick {
    pub dry_bulb_c: f64,
    pub dew_point_c: f64,
    pub rel_humidity_pct: f64,
    pub humidity_ratio: f64,
    pub pressure_kpa: f64,
    pub ghi_w_m2: f64,
    pub dni_w_m2: f64,
    pub dhi_w_m2: f64,
    pub wind_speed_m_s: f64,
    pub opaque_sky_cover: f64,
    pub sky_temp_c: f64,
}

/// The annual climate summary a file-free site supplies: the ground, mains
/// and infiltration climate constants that a weather file's annual series
/// otherwise derives.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnnualClimateSummary {
    /// Annual mean outdoor dry-bulb temperature `[C]`; the Kusuda ground mean
    /// and the Burch and Christensen water-mains mean.
    pub annual_mean_temp_c: f64,
    /// Half-swing monthly-mean amplitude `[C]`: passed directly to the Kusuda
    /// ground model and doubled to the peak-to-peak monthly range for the
    /// water-mains model.
    pub annual_temp_amplitude_c: f64,
    /// Required annual mean wind speed `[m/s]`; no invented default stands in.
    pub annual_mean_wind_speed_m_s: f64,
    /// The ASHRAE 62.2 weather and shielding factor, required only when the
    /// building's ventilation needs it; absent otherwise.
    #[serde(default)]
    pub ashrae_622_wsf: Option<f64>,
    /// Day of year of the minimum ground temperature, or `None` for the
    /// hemisphere default (35 north, 217.5 south).
    #[serde(default)]
    pub ground_phase_day: Option<f64>,
    /// Sky temperature model used when a tick omits `sky_temp_c`, or `None`
    /// for [`SkyTempModel::default`].
    #[serde(default)]
    pub sky_model: Option<SkyTempModel>,
}

impl AnnualClimateSummary {
    /// A summary with the three required fields and no optional overrides.
    #[must_use]
    pub fn new(
        annual_mean_temp_c: f64,
        annual_temp_amplitude_c: f64,
        annual_mean_wind_speed_m_s: f64,
    ) -> Self {
        Self {
            annual_mean_temp_c,
            annual_temp_amplitude_c,
            annual_mean_wind_speed_m_s,
            ashrae_622_wsf: None,
            ground_phase_day: None,
            sky_model: None,
        }
    }

    /// Set the ASHRAE 62.2 weather and shielding factor.
    #[must_use]
    pub fn with_ashrae_622_wsf(mut self, wsf: f64) -> Self {
        self.ashrae_622_wsf = Some(wsf);
        self
    }

    /// Set the ground temperature phase day.
    #[must_use]
    pub fn with_ground_phase_day(mut self, phase_day: f64) -> Self {
        self.ground_phase_day = Some(phase_day);
        self
    }

    /// Set the sky temperature model.
    #[must_use]
    pub fn with_sky_model(mut self, sky_model: SkyTempModel) -> Self {
        self.sky_model = Some(sky_model);
        self
    }

    /// Validate every field fail-closed.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] naming the out-of-range field.
    pub fn validate(&self) -> Result<(), WeatherError> {
        validate_range(
            "annual_mean_temp_c",
            self.annual_mean_temp_c,
            CLIMATE_MEAN_MIN_C,
            CLIMATE_MEAN_MAX_C,
        )?;
        validate_range(
            "annual_temp_amplitude_c",
            self.annual_temp_amplitude_c,
            0.0,
            CLIMATE_AMPLITUDE_MAX_C,
        )?;
        validate_range(
            "annual_mean_wind_speed_m_s",
            self.annual_mean_wind_speed_m_s,
            WIND_SPEED_MIN_M_S,
            WIND_SPEED_MAX_M_S,
        )?;
        if let Some(wsf) = self.ashrae_622_wsf
            && !(wsf.is_finite() && wsf > 0.0)
        {
            return Err(WeatherError::Validation(format!(
                "ashrae_622_wsf must be finite and positive, got {wsf}"
            )));
        }
        if let Some(phase) = self.ground_phase_day {
            validate_range(
                "ground_phase_day",
                phase,
                GROUND_PHASE_MIN_DAY,
                GROUND_PHASE_MAX_DAY,
            )?;
        }
        Ok(())
    }

    /// The sky temperature model the site's omitted sky temperatures derive
    /// with.
    #[must_use]
    pub fn sky_temp_model(&self) -> SkyTempModel {
        self.sky_model.unwrap_or_default()
    }

    /// The ground temperature phase day for a site at `latitude_deg`.
    #[must_use]
    pub fn ground_phase_day_for(&self, latitude_deg: f64) -> f64 {
        self.ground_phase_day.unwrap_or(if latitude_deg < 0.0 {
            hares_physics::ground::DEFAULT_PHASE_DAY_SOUTHERN
        } else {
            hares_physics::ground::DEFAULT_PHASE_DAY_NORTHERN
        })
    }

    /// The twelve monthly mean dry-bulb temperatures synthesized from the
    /// annual mean and half-swing, for the climate-driven monthly rules that
    /// read twelve values (the ceiling-fan season mask).
    #[must_use]
    pub fn monthly_avg_dry_bulb_c(&self, latitude_deg: f64) -> [f64; 12] {
        let phase = self.ground_phase_day_for(latitude_deg);
        let mut months = [0.0_f64; 12];
        for (slot, day) in months.iter_mut().zip(crate::epw::MID_MONTH_ANCHOR_NON_LEAP) {
            let angle = 2.0 * std::f64::consts::PI * (day - phase) / 365.0;
            *slot = self.annual_mean_temp_c - self.annual_temp_amplitude_c * libm::cos(angle);
        }
        months
    }
}

/// File-free external weather construction: the explicit site, its annual
/// climate summary, and the optional assembly-only initial weather.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalWeatherConfig {
    /// The site the weather is evaluated at.
    pub site_location: SiteLocation,
    /// The ground, mains and infiltration climate constants.
    pub climate: AnnualClimateSummary,
    /// Initial weather used to seed the zones and the assembly environment
    /// state; validated against the run's start epoch and never reused as
    /// step 0's runtime tick. `None` uses the documented baseline (annual
    /// mean temperature, 50 percent relative humidity, annual mean wind, zero
    /// solar and ISA pressure).
    #[serde(default)]
    pub initial_weather: Option<WeatherTick>,
}

impl ExternalWeatherConfig {
    /// A config from the explicit site and climate summary, with the
    /// documented baseline initial weather.
    #[must_use]
    pub fn new(site_location: SiteLocation, climate: AnnualClimateSummary) -> Self {
        Self {
            site_location,
            climate,
            initial_weather: None,
        }
    }

    /// Set the assembly-only initial weather.
    #[must_use]
    pub fn with_initial_weather(mut self, initial_weather: WeatherTick) -> Self {
        self.initial_weather = Some(initial_weather);
        self
    }

    /// Validate the site, climate summary and any supplied initial tick.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] naming the invalid field.
    pub fn validate(&self) -> Result<(), WeatherError> {
        let site = &self.site_location;
        if !is_valid_latitude_deg(site.latitude_deg) {
            return Err(WeatherError::Validation(format!(
                "site latitude must be finite and within [{}, {}] degrees, got {}",
                crate::site_location::LATITUDE_MIN_DEG,
                crate::site_location::LATITUDE_MAX_DEG,
                site.latitude_deg
            )));
        }
        if !is_valid_longitude_deg(site.longitude_deg) {
            return Err(WeatherError::Validation(format!(
                "site longitude must be finite and within [{}, {}] degrees, got {}",
                crate::site_location::LONGITUDE_MIN_DEG,
                crate::site_location::LONGITUDE_MAX_DEG,
                site.longitude_deg
            )));
        }
        if !is_valid_elevation_m(site.elevation_m) {
            return Err(WeatherError::Validation(format!(
                "site elevation must be finite and within [{}, {}] m, got {}",
                crate::site_location::ELEVATION_MIN_M,
                crate::site_location::ELEVATION_MAX_M,
                site.elevation_m
            )));
        }
        if !is_valid_utc_offset_h(site.utc_offset_h) {
            return Err(WeatherError::Validation(format!(
                "site UTC offset must be finite and within [{}, {}] hours, got {}",
                crate::site_location::UTC_OFFSET_MIN_H,
                crate::site_location::UTC_OFFSET_MAX_H,
                site.utc_offset_h
            )));
        }
        self.climate.validate()?;
        if let Some(tick) = &self.initial_weather {
            tick.validate()?;
        }
        Ok(())
    }

    /// The site's weather metadata for the file-free source.
    #[must_use]
    pub fn weather_meta(&self) -> WeatherMeta {
        WeatherMeta {
            location: String::new(),
            latitude: self.site_location.latitude_deg,
            longitude: self.site_location.longitude_deg,
            timezone_offset_h: self.site_location.utc_offset_h,
            elevation_m: self.site_location.elevation_m,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: RecordLabel::IntervalEnd,
            stamp_convention: StampConvention::Standard,
            data_period: DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: PressureSource::ElevationDerived,
            timezone_source: crate::WeatherTimezoneSource::Explicit,
        }
    }

    /// The baseline initial weather tick at `timestamp_unix_s`: the annual
    /// mean temperature, 50 percent relative humidity, annual mean wind,
    /// zero solar irradiance and the site's ISA pressure.
    #[must_use]
    pub fn baseline_tick(&self, timestamp_unix_s: i64) -> WeatherTick {
        WeatherTick::new(
            timestamp_unix_s,
            self.climate.annual_mean_temp_c,
            0.5,
            0.0,
            0.0,
            0.0,
            self.climate.annual_mean_wind_speed_m_s,
        )
    }

    /// Resolve the assembly initial weather at the run's start epoch,
    /// validating that a supplied `initial_weather` carries the exact start
    /// timestamp.
    ///
    /// # Errors
    ///
    /// [`WeatherError::Validation`] when the config or initial tick is
    /// invalid or the tick's timestamp is not the start epoch.
    pub fn resolve_initial_weather(
        &self,
        start_timestamp_unix_s: i64,
    ) -> Result<ResolvedWeatherTick, WeatherError> {
        self.validate()?;
        let tick = match &self.initial_weather {
            Some(tick) => {
                if tick.timestamp_unix_s != start_timestamp_unix_s {
                    return Err(WeatherError::Validation(format!(
                        "initial_weather timestamp {} does not match the run start epoch {}",
                        tick.timestamp_unix_s, start_timestamp_unix_s
                    )));
                }
                *tick
            }
            None => self.baseline_tick(start_timestamp_unix_s),
        };
        tick.resolve(
            self.site_location.elevation_m,
            self.climate.sky_temp_model(),
        )
    }
}

fn validate_range(field: &str, value: f64, low: f64, high: f64) -> Result<(), WeatherError> {
    if !(value.is_finite() && (low..=high).contains(&value)) {
        return Err(WeatherError::Validation(format!(
            "{field} must be finite and within [{low}, {high}], got {value}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site_location::FieldSource;

    fn site() -> SiteLocation {
        SiteLocation {
            latitude_deg: 39.74,
            longitude_deg: -104.99,
            elevation_m: 1609.0,
            utc_offset_h: -7.0,
            latitude_source: FieldSource::CallerOverride,
            longitude_source: FieldSource::CallerOverride,
            elevation_source: FieldSource::CallerOverride,
            utc_offset_source: FieldSource::CallerOverride,
        }
    }

    #[test]
    fn omitted_optional_fields_resolve_from_site_and_climate() {
        let tick = WeatherTick::new(1_700_000_000, 20.0, 0.5, 500.0, 300.0, 100.0, 3.0);
        let resolved = tick
            .resolve(1609.0, SkyTempModel::ClarkAllen)
            .expect("valid tick resolves");
        assert_eq!(resolved.pressure_kpa, standard_pressure_pa(1609.0) / 1000.0);
        assert_eq!(resolved.rel_humidity_pct, 50.0);
        assert!(resolved.humidity_ratio > 0.0);
        assert!(resolved.dew_point_c < 20.0);
        assert!(resolved.sky_temp_c < 20.0);
        assert!(resolved.sky_temp_c.is_finite());
        assert_eq!(tick.dew_point_c, None);
    }

    #[test]
    fn supplied_dew_point_is_authoritative_for_humidity_dew_and_sky() {
        let dry_bulb_c = 20.0;
        let rh = 0.9;
        let dew_point_c = 5.25;
        let pressure_kpa = 101.325;
        let opacity = 4.0;
        let tick = WeatherTick::new(1_700_000_000, dry_bulb_c, rh, 0.0, 0.0, 0.0, 2.0)
            .with_pressure_kpa(pressure_kpa)
            .with_dew_point_c(dew_point_c)
            .with_opaque_sky_cover(opacity);
        let resolved = tick
            .resolve(1609.0, SkyTempModel::ClarkAllen)
            .expect("valid tick resolves");
        let pressure_pa = pressure_kpa * 1000.0;
        let expected_ratio = humidity_ratio_from_tdp(dew_point_c, pressure_pa);
        let rh_ratio = humidity_ratio_from_rh(dry_bulb_c, rh, pressure_pa);
        assert_ne!(
            expected_ratio.to_bits(),
            rh_ratio.to_bits(),
            "the fixture separates dew-point and RH humidity derivations"
        );
        assert_eq!(
            resolved.humidity_ratio.to_bits(),
            expected_ratio.to_bits(),
            "supplied dew point drives the humidity ratio"
        );
        assert_eq!(
            resolved.dew_point_c.to_bits(),
            dew_point_c.to_bits(),
            "supplied dew point bits are preserved"
        );
        assert_eq!(resolved.pressure_kpa.to_bits(), pressure_kpa.to_bits());
        let expected_sky = compute_sky_temp_c(
            0.0,
            dry_bulb_c,
            dew_point_c,
            rh * 100.0,
            opacity,
            SkyTempModel::ClarkAllen,
        );
        let rh_dew_point = dew_point(rh_ratio, pressure_pa);
        let rh_sky = compute_sky_temp_c(
            0.0,
            dry_bulb_c,
            rh_dew_point,
            rh * 100.0,
            opacity,
            SkyTempModel::ClarkAllen,
        );
        assert_ne!(expected_sky.to_bits(), rh_sky.to_bits());
        assert_eq!(
            resolved.sky_temp_c.to_bits(),
            expected_sky.to_bits(),
            "supplied dew point feeds omitted sky temperature"
        );
        let expected_wet_bulb = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            dry_bulb_c,
            expected_ratio,
            pressure_pa,
        );
        let expected_enthalpy =
            hares_physics::psychrometrics::moist_air_enthalpy(dry_bulb_c, expected_ratio);
        assert!(expected_wet_bulb < dry_bulb_c);
        assert!(expected_enthalpy > 0.0);
    }

    #[test]
    fn supplied_sub_zero_dew_point_uses_the_ice_branch_and_pressure_ordering() {
        let pressure_kpa = 80.0;
        let dew_point_c = -25.0;
        let tick = WeatherTick::new(100, -20.0, 0.8, 0.0, 0.0, 0.0, 1.0)
            .with_pressure_kpa(pressure_kpa)
            .with_dew_point_c(dew_point_c);
        let resolved = tick
            .resolve(1609.0, SkyTempModel::ClarkAllen)
            .expect("valid sub-zero tick resolves");
        let supplied_pressure_ratio = humidity_ratio_from_tdp(dew_point_c, pressure_kpa * 1000.0);
        let site_pressure_ratio =
            humidity_ratio_from_tdp(dew_point_c, standard_pressure_pa(1609.0));
        assert_ne!(
            supplied_pressure_ratio.to_bits(),
            site_pressure_ratio.to_bits()
        );
        assert_eq!(resolved.pressure_kpa.to_bits(), pressure_kpa.to_bits());
        assert_eq!(
            resolved.humidity_ratio.to_bits(),
            supplied_pressure_ratio.to_bits(),
            "authoritative pressure resolves before the dew-point humidity ratio"
        );
        assert_eq!(resolved.dew_point_c.to_bits(), dew_point_c.to_bits());
        assert!(resolved.dew_point_c < 0.0);
    }

    #[test]
    fn sub_zero_tick_uses_the_ice_branch_psychrometrics() {
        let tick = WeatherTick::new(100, -20.0, 0.8, 0.0, 0.0, 0.0, 1.0);
        let resolved = tick
            .resolve(0.0, SkyTempModel::ClarkAllen)
            .expect("valid tick resolves");
        let expected_w = humidity_ratio_from_rh(-20.0, 0.8, 101_325.0);
        assert_eq!(resolved.humidity_ratio.to_bits(), expected_w.to_bits());
        assert!(resolved.dew_point_c < 0.0);
        assert!(resolved.dew_point_c > -30.0);
    }

    #[test]
    fn validate_rejects_every_out_of_bounds_and_non_finite_field() {
        let base = WeatherTick::new(0, 20.0, 0.5, 0.0, 0.0, 0.0, 1.0);
        let cases: [(&str, f64, &str); 8] = [
            ("dry bulb", -60.1, "outdoor_drybulb_c"),
            ("rh", 1.01, "outdoor_rh_frac"),
            ("ghi", -1.0, "ghi_w_m2"),
            ("dni", 1100.1, "dni_w_m2"),
            ("dhi", 800.1, "dhi_w_m2"),
            ("wind", 60.1, "wind_speed_m_s"),
            ("nan", f64::NAN, "wind_speed_m_s"),
            ("inf", f64::INFINITY, "wind_speed_m_s"),
        ];
        for (name, value, field) in cases {
            let mut tick = base;
            match field {
                "outdoor_drybulb_c" => tick.outdoor_drybulb_c = value,
                "outdoor_rh_frac" => tick.outdoor_rh_frac = value,
                "ghi_w_m2" => tick.ghi_w_m2 = value,
                "dni_w_m2" => tick.dni_w_m2 = value,
                "dhi_w_m2" => tick.dhi_w_m2 = value,
                "wind_speed_m_s" => tick.wind_speed_m_s = value,
                _ => unreachable!("case table names tick fields"),
            }
            let err = tick.validate().expect_err(name);
            assert!(
                err.to_string().contains(field),
                "{name}: the error names the field: {err}"
            );
        }
        for (tick, field) in [
            (base.with_pressure_kpa(59.9), "pressure_kpa"),
            (base.with_sky_temp_c(f64::NAN), "sky_temp_c"),
            (base.with_opaque_sky_cover(10.1), "opaque_sky_cover"),
        ] {
            let err = tick.validate().expect_err(field);
            assert!(err.to_string().contains(field));
        }
    }

    #[test]
    fn validate_accepts_dew_point_rounding_and_independently_rounded_pairs() {
        let cases = [
            (
                "resstock rounding-scale overshoot",
                WeatherTick::new(0, 10.0, 0.5, 0.0, 0.0, 0.0, 1.0)
                    .with_dew_point_c(10.0 + 7.105e-15),
            ),
            (
                "constructed 1e-14 overshoot",
                WeatherTick::new(0, 20.0, 0.5, 0.0, 0.0, 0.0, 1.0).with_dew_point_c(20.0 + 1e-14),
            ),
            (
                "lower bound -100 C",
                WeatherTick::new(0, 20.0, 0.5, 0.0, 0.0, 0.0, 1.0).with_dew_point_c(-100.0),
            ),
            (
                "dry-bulb tolerance edge",
                WeatherTick::new(0, 20.0, 0.5, 0.0, 0.0, 0.0, 1.0).with_dew_point_c(20.0 + 1e-9),
            ),
            (
                "absolute ceiling edge",
                WeatherTick::new(0, 55.0, 0.5, 0.0, 0.0, 0.0, 1.0).with_dew_point_c(55.0 + 1e-9),
            ),
            (
                "independently rounded RH and dew point",
                WeatherTick::new(0, -18.0, 0.85, 0.0, 0.0, 0.0, 1.0).with_dew_point_c(-19.7),
            ),
        ];
        for (name, tick) in cases {
            tick.validate()
                .unwrap_or_else(|err| panic!("{name} should validate: {err}"));
        }
    }

    #[test]
    fn validate_rejects_invalid_dew_point_fields() {
        let base = WeatherTick::new(0, 20.0, 0.5, 0.0, 0.0, 0.0, 1.0);
        let ceiling = WeatherTick::new(0, 55.0, 0.5, 0.0, 0.0, 0.0, 1.0);
        for (name, tick) in [
            ("nan", base.with_dew_point_c(f64::NAN)),
            ("inf", base.with_dew_point_c(f64::INFINITY)),
            ("neg inf", base.with_dew_point_c(f64::NEG_INFINITY)),
            ("below -100", base.with_dew_point_c(-100.1)),
            ("gross supersaturation", base.with_dew_point_c(25.0)),
            (
                "more than tolerance over dry bulb",
                base.with_dew_point_c(20.0 + 1e-6),
            ),
            (
                "above absolute ceiling",
                ceiling.with_dew_point_c(55.0 + 2e-9),
            ),
        ] {
            let err = tick.validate().expect_err(name);
            assert!(
                err.to_string().contains("dew_point_c"),
                "{name}: the error names dew_point_c: {err}"
            );
        }
    }

    #[test]
    fn external_weather_config_and_tick_round_trip_through_serde() {
        let config = ExternalWeatherConfig::new(
            site(),
            AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.42),
        )
        .with_initial_weather(WeatherTick::new(42, -3.0, 0.75, 0.0, 0.0, 0.0, 2.5));
        let json = serde_json::to_string(&config).expect("external weather serializes");
        let decoded: ExternalWeatherConfig =
            serde_json::from_str(&json).expect("external weather deserializes");
        assert_eq!(decoded, config);
        let minimal = WeatherTick::new(1, 5.0, 0.5, 100.0, 50.0, 20.0, 1.0);
        let json = serde_json::to_string(&minimal).expect("tick serializes");
        let decoded: WeatherTick = serde_json::from_str(&json).expect("tick deserializes");
        assert_eq!(decoded, minimal);
        assert_eq!(decoded.pressure_kpa, None);
        assert_eq!(decoded.dew_point_c, None);
        assert_eq!(decoded.sky_temp_c, None);
        assert_eq!(decoded.opaque_sky_cover, None);

        let old_json = r#"{
            "timestamp_unix_s": 1,
            "outdoor_drybulb_c": 5.0,
            "outdoor_rh_frac": 0.5,
            "ghi_w_m2": 100.0,
            "dni_w_m2": 50.0,
            "dhi_w_m2": 20.0,
            "wind_speed_m_s": 1.0
        }"#;
        let old_decoded: WeatherTick =
            serde_json::from_str(old_json).expect("old JSON without dew_point_c decodes");
        assert_eq!(old_decoded.pressure_kpa, None);
        assert_eq!(old_decoded.dew_point_c, None);
        assert_eq!(old_decoded.sky_temp_c, None);
        assert_eq!(old_decoded.opaque_sky_cover, None);

        let with_dew_point = minimal.with_dew_point_c(3.25);
        let json = serde_json::to_string(&with_dew_point).expect("tick serializes");
        let decoded: WeatherTick = serde_json::from_str(&json).expect("tick deserializes");
        assert_eq!(decoded, with_dew_point);
        assert_eq!(
            decoded.dew_point_c.map(f64::to_bits),
            Some(3.25_f64.to_bits())
        );
    }

    #[test]
    fn config_validates_and_initial_weather_requires_the_start_epoch() {
        let config = ExternalWeatherConfig::new(site(), AnnualClimateSummary::new(10.0, 12.0, 3.0));
        let resolved = config
            .resolve_initial_weather(42)
            .expect("the baseline initial weather resolves");
        assert_eq!(resolved.dry_bulb_c, 10.0);
        assert_eq!(resolved.rel_humidity_pct, 50.0);
        assert_eq!(resolved.wind_speed_m_s, 3.0);
        assert_eq!(resolved.ghi_w_m2, 0.0);

        let wrong = WeatherTick::new(41, 5.0, 0.4, 0.0, 0.0, 0.0, 2.0);
        let err = config
            .clone()
            .with_initial_weather(wrong)
            .resolve_initial_weather(42)
            .expect_err("a stale initial tick is rejected");
        assert!(
            err.to_string()
                .contains("does not match the run start epoch")
        );
        let right = WeatherTick::new(42, 5.0, 0.4, 0.0, 0.0, 0.0, 2.0);
        let resolved = config
            .with_initial_weather(right)
            .resolve_initial_weather(42)
            .expect("a matching initial tick resolves");
        assert_eq!(resolved.dry_bulb_c, 5.0);
        assert_eq!(resolved.rel_humidity_pct, 40.0);
    }

    #[test]
    fn april_monthly_dry_bulb_uses_canonical_mid_month_anchor_for_ceiling_fan_mask() {
        let summary = AnnualClimateSummary::new(22.0, 11.0, 3.0);
        let latitude_deg = 40.0;
        let months = summary.monthly_avg_dry_bulb_c(latitude_deg);
        let phase = summary.ground_phase_day_for(latitude_deg);
        let expected_april_c =
            22.0 - 11.0 * libm::cos(2.0 * std::f64::consts::PI * (105.0 - phase) / 365.0);
        assert!(
            (months[3] - expected_april_c).abs() < 1e-12,
            "April must evaluate at canonical non-leap mid-month day 105 (expected {expected_april_c:.6} C, got {:.6} C)",
            months[3]
        );
        let mask = crate::weather::ceiling_fan_months_from_monthly_dry_bulb(&months);
        assert_eq!(
            mask[3], 1.0,
            "April mean ({:.2} C) exceeds the 63 F (17.22 C) ceiling-fan threshold at day 105",
            months[3]
        );
    }
}
