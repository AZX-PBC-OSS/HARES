//! Python bindings for file-free external weather: the canonical
//! `WeatherTick`, the `WeatherBatch` buffer view whose channels are copied
//! allocation-free per step, the annual
//! climate summary, the external site, and the `ExternalWeatherConfig` the
//! dwelling and fleet constructors accept in place of a weather file.

use hares_input::{
    AnnualClimateSummary, ExternalWeatherConfig, FieldSource, SiteLocation, SkyTempModel,
    WeatherTick, is_valid_elevation_m, is_valid_latitude_deg, is_valid_longitude_deg,
    is_valid_utc_offset_h,
};
use pyo3::exceptions::{PyKeyError, PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyAny, PyBool, PyDict, PyString};

use crate::buffer::{F64Buffer, buffers_overlap};
use crate::utils::optional_finite_f64;

/// Extract a Python integer across the boundary, rejecting `bool` (a
/// subclass of `int` that pyo3 would silently extract as 1/0) with a
/// field-named `TypeError` and keeping pyo3's `OverflowError` for an
/// out-of-range integer.
fn strict_i64(value: &Bound<'_, PyAny>, name: &str) -> PyResult<i64> {
    if value.is_instance_of::<PyBool>() {
        return Err(PyTypeError::new_err(format!(
            "{name} must be an integer, not bool"
        )));
    }
    value.extract::<i64>().map_err(|err| {
        if err.is_instance_of::<PyOverflowError>(value.py()) {
            return err;
        }
        let type_name = value
            .get_type()
            .name()
            .map(|name| name.to_string())
            .unwrap_or_else(|_| "?".to_string());
        PyTypeError::new_err(format!("{name} must be an integer, got {type_name}"))
    })
}

/// Extract one required finite float across the boundary.
fn required_f64(value: &Bound<'_, PyAny>, name: &str) -> PyResult<f64> {
    optional_finite_f64(Some(value), name)?.ok_or_else(|| {
        PyValueError::new_err(format!("{name} is required and must be a finite number"))
    })
}

fn sky_model_name(model: SkyTempModel) -> &'static str {
    match model {
        SkyTempModel::ClarkAllen => "clark_allen",
        SkyTempModel::BerdahlMartin => "berdahl_martin",
        SkyTempModel::Brunt => "brunt",
        SkyTempModel::Idso => "idso",
    }
}

fn parse_sky_model(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<SkyTempModel>> {
    let Some(obj) = obj else {
        return Ok(None);
    };
    if obj.is_none() {
        return Ok(None);
    }
    let name: String = obj
        .extract()
        .map_err(|_| PyTypeError::new_err("sky_model must be a string or None"))?;
    let model = match name.as_str() {
        "clark_allen" => SkyTempModel::ClarkAllen,
        "berdahl_martin" => SkyTempModel::BerdahlMartin,
        "brunt" => SkyTempModel::Brunt,
        "idso" => SkyTempModel::Idso,
        other => {
            return Err(PyValueError::new_err(format!(
                "unknown sky_model '{other}': expected one of 'clark_allen', \
                 'berdahl_martin', 'brunt', 'idso'"
            )));
        }
    };
    Ok(Some(model))
}

/// One validated weather tick: the seven required observations plus the
/// four optional authoritative fields (barometric pressure, dew point, sky
/// temperature, and opaque sky cover in tenths, `0..=10`; omitted means
/// clear sky (`0`)).
///
/// `dew_point_c` is the single authoritative moisture input when supplied:
/// humidity ratio derives from it through the exact ASHRAE saturation curve,
/// it is preserved verbatim, and `outdoor_rh_frac` remains observed without
/// reconciling against it. When omitted, humidity derives from
/// `outdoor_rh_frac`. Every field is validated at construction against the
/// weather parsers' physical bounds; a non-finite or out-of-range value, a
/// `dew_point_c` above dry bulb beyond the 1e-9 C rounding allowance, or a
/// `bool` timestamp raises `ValueError`/`TypeError`.
#[pyclass(name = "WeatherTick", frozen, from_py_object)]
#[derive(Debug, Clone, Copy)]
pub struct PyWeatherTick(pub WeatherTick);

#[pymethods]
impl PyWeatherTick {
    #[new]
    #[pyo3(signature = (
        timestamp_unix_s,
        outdoor_drybulb_c,
        outdoor_rh_frac,
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        wind_speed_m_s,
        *,
        pressure_kpa = None,
        dew_point_c = None,
        sky_temp_c = None,
        opaque_sky_cover = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        timestamp_unix_s: &Bound<'_, PyAny>,
        outdoor_drybulb_c: &Bound<'_, PyAny>,
        outdoor_rh_frac: &Bound<'_, PyAny>,
        ghi_w_m2: &Bound<'_, PyAny>,
        dni_w_m2: &Bound<'_, PyAny>,
        dhi_w_m2: &Bound<'_, PyAny>,
        wind_speed_m_s: &Bound<'_, PyAny>,
        pressure_kpa: Option<&Bound<'_, PyAny>>,
        dew_point_c: Option<&Bound<'_, PyAny>>,
        sky_temp_c: Option<&Bound<'_, PyAny>>,
        opaque_sky_cover: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let timestamp_unix_s = strict_i64(timestamp_unix_s, "timestamp_unix_s")?;
        let tick = WeatherTick::new(
            timestamp_unix_s,
            required_f64(outdoor_drybulb_c, "outdoor_drybulb_c")?,
            required_f64(outdoor_rh_frac, "outdoor_rh_frac")?,
            required_f64(ghi_w_m2, "ghi_w_m2")?,
            required_f64(dni_w_m2, "dni_w_m2")?,
            required_f64(dhi_w_m2, "dhi_w_m2")?,
            required_f64(wind_speed_m_s, "wind_speed_m_s")?,
        );
        let mut tick = tick;
        if let Some(value) = optional_finite_f64(pressure_kpa, "pressure_kpa")? {
            tick = tick.with_pressure_kpa(value);
        }
        if let Some(value) = optional_finite_f64(dew_point_c, "dew_point_c")? {
            tick = tick.with_dew_point_c(value);
        }
        if let Some(value) = optional_finite_f64(sky_temp_c, "sky_temp_c")? {
            tick = tick.with_sky_temp_c(value);
        }
        if let Some(value) = optional_finite_f64(opaque_sky_cover, "opaque_sky_cover")? {
            tick = tick.with_opaque_sky_cover(value);
        }
        tick.validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(tick))
    }

    #[getter]
    pub fn timestamp_unix_s(&self) -> i64 {
        self.0.timestamp_unix_s
    }

    #[getter]
    pub fn outdoor_drybulb_c(&self) -> f64 {
        self.0.outdoor_drybulb_c
    }

    #[getter]
    pub fn outdoor_rh_frac(&self) -> f64 {
        self.0.outdoor_rh_frac
    }

    #[getter]
    pub fn ghi_w_m2(&self) -> f64 {
        self.0.ghi_w_m2
    }

    #[getter]
    pub fn dni_w_m2(&self) -> f64 {
        self.0.dni_w_m2
    }

    #[getter]
    pub fn dhi_w_m2(&self) -> f64 {
        self.0.dhi_w_m2
    }

    #[getter]
    pub fn wind_speed_m_s(&self) -> f64 {
        self.0.wind_speed_m_s
    }

    #[getter]
    pub fn pressure_kpa(&self) -> Option<f64> {
        self.0.pressure_kpa
    }

    #[getter]
    pub fn dew_point_c(&self) -> Option<f64> {
        self.0.dew_point_c
    }

    #[getter]
    pub fn sky_temp_c(&self) -> Option<f64> {
        self.0.sky_temp_c
    }

    #[getter]
    pub fn opaque_sky_cover(&self) -> Option<f64> {
        self.0.opaque_sky_cover
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyRef<'_, PyWeatherTick>>()
            .is_ok_and(|other| self.0 == other.0)
    }

    fn __repr__(&self) -> String {
        format!(
            "WeatherTick(timestamp_unix_s={}, outdoor_drybulb_c={}, outdoor_rh_frac={}, \
             ghi_w_m2={}, dni_w_m2={}, dhi_w_m2={}, wind_speed_m_s={}, pressure_kpa={:?}, \
             dew_point_c={:?}, sky_temp_c={:?}, opaque_sky_cover={:?})",
            self.0.timestamp_unix_s,
            self.0.outdoor_drybulb_c,
            self.0.outdoor_rh_frac,
            self.0.ghi_w_m2,
            self.0.dni_w_m2,
            self.0.dhi_w_m2,
            self.0.wind_speed_m_s,
            self.0.pressure_kpa,
            self.0.dew_point_c,
            self.0.sky_temp_c,
            self.0.opaque_sky_cover,
        )
    }
}

/// A pre-validated fleet-wide batch of weather ticks: one scalar UTC epoch
/// shared by all premises plus six required and four optional 1-D `float64`
/// buffer channels.
///
/// Channel order matches `WeatherTick`; pressure, dew point, sky temperature,
/// and opaque sky cover (tenths, `0..=10`; omitted means clear sky (`0`)) are
/// optional and default to deriving from the site and required fields. Every
/// channel must expose a native aligned
/// C-contiguous `float64` buffer of the same 1-D shape `[N]` (and the
/// supplied channels must not overlap each other). The current values are
/// validated against the weather parsers' physical bounds at construction
/// and again every time a step consumes the batch.
///
/// A batch is bound to its one scalar UTC epoch: the `timestamp_unix_s`
/// field is immutable. Build a fresh batch carrying the next step's epoch
/// for each successive step (the same backing arrays may be reused or
/// mutated to fill it); reusing the same batch object with mutated arrays
/// is valid only for a same-epoch retry or restore. Each step copies the
/// current values into a reusable Rust `Vec<WeatherTick>` while the GIL is
/// held, so no raw buffer pointer is ever dereferenced with the GIL
/// released.
#[pyclass(name = "WeatherBatch", frozen)]
pub struct PyWeatherBatch {
    timestamp_unix_s: i64,
    len: usize,
    dry_bulb: F64Buffer,
    rel_humidity: F64Buffer,
    ghi: F64Buffer,
    dni: F64Buffer,
    dhi: F64Buffer,
    wind: F64Buffer,
    pressure: Option<F64Buffer>,
    dew_point: Option<F64Buffer>,
    sky_temp: Option<F64Buffer>,
    opaque_sky_cover: Option<F64Buffer>,
}

impl PyWeatherBatch {
    /// The number of ticks the batch's channels hold.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    fn all_buffers(&self) -> [(&'static str, Option<&F64Buffer>); 10] {
        [
            ("outdoor_drybulb_c", Some(&self.dry_bulb)),
            ("outdoor_rh_frac", Some(&self.rel_humidity)),
            ("ghi_w_m2", Some(&self.ghi)),
            ("dni_w_m2", Some(&self.dni)),
            ("dhi_w_m2", Some(&self.dhi)),
            ("wind_speed_m_s", Some(&self.wind)),
            ("pressure_kpa", self.pressure.as_ref()),
            ("dew_point_c", self.dew_point.as_ref()),
            ("sky_temp_c", self.sky_temp.as_ref()),
            ("opaque_sky_cover", self.opaque_sky_cover.as_ref()),
        ]
    }

    /// The name of the first supplied channel that shares a byte with
    /// `other`, if any.
    pub(crate) fn overlapping_channel(&self, other: &F64Buffer) -> Option<&'static str> {
        self.all_buffers()
            .into_iter()
            .filter_map(|(name, buffer)| buffer.map(|buffer| (name, buffer)))
            .find_map(|(name, buffer)| buffers_overlap(buffer, other).then_some(name))
    }

    /// Copies the current channel values into `out`, validating every tick.
    fn fill_ticks(&self, out: &mut Vec<WeatherTick>) -> PyResult<()> {
        let dry_bulb = self.dry_bulb.as_slice();
        let rel_humidity = self.rel_humidity.as_slice();
        let ghi = self.ghi.as_slice();
        let dni = self.dni.as_slice();
        let dhi = self.dhi.as_slice();
        let wind = self.wind.as_slice();
        let pressure = self.pressure.as_ref().map(F64Buffer::as_slice);
        let dew_point = self.dew_point.as_ref().map(F64Buffer::as_slice);
        let sky_temp = self.sky_temp.as_ref().map(F64Buffer::as_slice);
        let opaque_sky_cover = self.opaque_sky_cover.as_ref().map(F64Buffer::as_slice);

        for index in 0..self.len {
            let mut tick = WeatherTick::new(
                self.timestamp_unix_s,
                dry_bulb[index],
                rel_humidity[index],
                ghi[index],
                dni[index],
                dhi[index],
                wind[index],
            );
            if let Some(values) = pressure {
                tick = tick.with_pressure_kpa(values[index]);
            }
            if let Some(values) = dew_point {
                tick = tick.with_dew_point_c(values[index]);
            }
            if let Some(values) = sky_temp {
                tick = tick.with_sky_temp_c(values[index]);
            }
            if let Some(values) = opaque_sky_cover {
                tick = tick.with_opaque_sky_cover(values[index]);
            }
            tick.validate().map_err(|err| {
                PyValueError::new_err(format!("WeatherBatch tick at index {index}: {err}"))
            })?;
            out.push(tick);
        }
        Ok(())
    }

    /// Copies the current channel values into the caller's reusable scratch
    /// buffer, validating every tick. Runs with the GIL held, so no raw
    /// buffer pointer outlives the copy.
    pub(crate) fn copy_ticks_into(&self, out: &mut Vec<WeatherTick>) -> PyResult<()> {
        out.clear();
        self.fill_ticks(out)
    }
}

fn batch_channel(obj: &Bound<'_, PyAny>, name: &str) -> PyResult<F64Buffer> {
    F64Buffer::get(
        obj,
        &format!("the WeatherBatch {name} channel must expose a float64 buffer protocol view"),
        &format!("the WeatherBatch {name} channel must be aligned for float64"),
        &format!("the WeatherBatch {name} channel must be C-contiguous"),
    )
}

fn validate_batch_shape(
    buffer: &F64Buffer,
    name: &str,
    expected_len: Option<usize>,
) -> PyResult<usize> {
    let shape = buffer.shape();
    let len = match shape {
        [len] if buffer.dimensions() == 1 && buffer.item_count() == *len => *len,
        _ => {
            return Err(PyValueError::new_err(format!(
                "the WeatherBatch {name} channel must be a 1-D float64 buffer of shape [N], \
                 got shape {shape:?}"
            )));
        }
    };
    if let Some(expected) = expected_len
        && len != expected
    {
        return Err(PyValueError::new_err(format!(
            "the WeatherBatch {name} channel has {len} values; expected {expected} matching \
             the outdoor_drybulb_c channel"
        )));
    }
    if len == 0 {
        return Err(PyValueError::new_err(format!(
            "the WeatherBatch {name} channel must hold at least one tick"
        )));
    }
    Ok(len)
}

#[pymethods]
impl PyWeatherBatch {
    #[new]
    #[pyo3(signature = (
        timestamp_unix_s,
        outdoor_drybulb_c,
        outdoor_rh_frac,
        ghi_w_m2,
        dni_w_m2,
        dhi_w_m2,
        wind_speed_m_s,
        *,
        pressure_kpa = None,
        dew_point_c = None,
        sky_temp_c = None,
        opaque_sky_cover = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        timestamp_unix_s: &Bound<'_, PyAny>,
        outdoor_drybulb_c: &Bound<'_, PyAny>,
        outdoor_rh_frac: &Bound<'_, PyAny>,
        ghi_w_m2: &Bound<'_, PyAny>,
        dni_w_m2: &Bound<'_, PyAny>,
        dhi_w_m2: &Bound<'_, PyAny>,
        wind_speed_m_s: &Bound<'_, PyAny>,
        pressure_kpa: Option<&Bound<'_, PyAny>>,
        dew_point_c: Option<&Bound<'_, PyAny>>,
        sky_temp_c: Option<&Bound<'_, PyAny>>,
        opaque_sky_cover: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let timestamp_unix_s = strict_i64(timestamp_unix_s, "timestamp_unix_s")?;
        let dry_bulb = batch_channel(outdoor_drybulb_c, "outdoor_drybulb_c")?;
        let len = validate_batch_shape(&dry_bulb, "outdoor_drybulb_c", None)?;
        let rel_humidity = batch_channel(outdoor_rh_frac, "outdoor_rh_frac")?;
        validate_batch_shape(&rel_humidity, "outdoor_rh_frac", Some(len))?;
        let ghi = batch_channel(ghi_w_m2, "ghi_w_m2")?;
        validate_batch_shape(&ghi, "ghi_w_m2", Some(len))?;
        let dni = batch_channel(dni_w_m2, "dni_w_m2")?;
        validate_batch_shape(&dni, "dni_w_m2", Some(len))?;
        let dhi = batch_channel(dhi_w_m2, "dhi_w_m2")?;
        validate_batch_shape(&dhi, "dhi_w_m2", Some(len))?;
        let wind = batch_channel(wind_speed_m_s, "wind_speed_m_s")?;
        validate_batch_shape(&wind, "wind_speed_m_s", Some(len))?;
        let pressure = match pressure_kpa {
            Some(obj) if !obj.is_none() => {
                let buffer = batch_channel(obj, "pressure_kpa")?;
                validate_batch_shape(&buffer, "pressure_kpa", Some(len))?;
                Some(buffer)
            }
            _ => None,
        };
        let dew_point = match dew_point_c {
            Some(obj) if !obj.is_none() => {
                let buffer = batch_channel(obj, "dew_point_c")?;
                validate_batch_shape(&buffer, "dew_point_c", Some(len))?;
                Some(buffer)
            }
            _ => None,
        };
        let sky_temp = match sky_temp_c {
            Some(obj) if !obj.is_none() => {
                let buffer = batch_channel(obj, "sky_temp_c")?;
                validate_batch_shape(&buffer, "sky_temp_c", Some(len))?;
                Some(buffer)
            }
            _ => None,
        };
        let opaque_sky_cover = match opaque_sky_cover {
            Some(obj) if !obj.is_none() => {
                let buffer = batch_channel(obj, "opaque_sky_cover")?;
                validate_batch_shape(&buffer, "opaque_sky_cover", Some(len))?;
                Some(buffer)
            }
            _ => None,
        };

        let batch = Self {
            timestamp_unix_s,
            len,
            dry_bulb,
            rel_humidity,
            ghi,
            dni,
            dhi,
            wind,
            pressure,
            dew_point,
            sky_temp,
            opaque_sky_cover,
        };
        let buffers = batch.all_buffers();
        for i in 0..buffers.len() {
            let (left_name, Some(left)) = buffers[i] else {
                continue;
            };
            for (right_name, right) in buffers.iter().skip(i + 1) {
                let Some(right) = right else {
                    continue;
                };
                if buffers_overlap(left, right) {
                    return Err(PyValueError::new_err(format!(
                        "the WeatherBatch {left_name} and {right_name} channels must not \
                         overlap"
                    )));
                }
            }
        }
        let mut scratch = Vec::with_capacity(len);
        batch.copy_ticks_into(&mut scratch)?;
        Ok(batch)
    }

    #[getter]
    pub fn timestamp_unix_s(&self) -> i64 {
        self.timestamp_unix_s
    }

    fn __len__(&self) -> usize {
        self.len
    }

    fn __repr__(&self) -> String {
        format!(
            "WeatherBatch(timestamp_unix_s={}, len={})",
            self.timestamp_unix_s, self.len
        )
    }
}

/// The explicit site location an external-weather site evaluates at: the
/// latitude, longitude, elevation, and standard-time UTC offset, all
/// required and validated at construction.
#[pyclass(name = "SiteLocation", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PySiteLocation(pub SiteLocation);

fn site_location_from_parts(
    latitude_deg: f64,
    longitude_deg: f64,
    elevation_m: f64,
    utc_offset_h: f64,
) -> PyResult<SiteLocation> {
    if !is_valid_latitude_deg(latitude_deg) {
        return Err(PyValueError::new_err(format!(
            "site latitude must be finite and within [{}, {}] degrees, got {latitude_deg}",
            hares_input::LATITUDE_MIN_DEG,
            hares_input::LATITUDE_MAX_DEG
        )));
    }
    if !is_valid_longitude_deg(longitude_deg) {
        return Err(PyValueError::new_err(format!(
            "site longitude must be finite and within [{}, {}] degrees, got {longitude_deg}",
            hares_input::LONGITUDE_MIN_DEG,
            hares_input::LONGITUDE_MAX_DEG
        )));
    }
    if !is_valid_elevation_m(elevation_m) {
        return Err(PyValueError::new_err(format!(
            "site elevation must be finite and within [{}, {}] m, got {elevation_m}",
            hares_input::ELEVATION_MIN_M,
            hares_input::ELEVATION_MAX_M
        )));
    }
    if !is_valid_utc_offset_h(utc_offset_h) {
        return Err(PyValueError::new_err(format!(
            "site UTC offset must be finite and within [{}, {}] hours, got {utc_offset_h}",
            hares_input::UTC_OFFSET_MIN_H,
            hares_input::UTC_OFFSET_MAX_H
        )));
    }
    let source = FieldSource::CallerOverride;
    Ok(SiteLocation {
        latitude_deg,
        longitude_deg,
        elevation_m,
        utc_offset_h,
        latitude_source: source,
        longitude_source: source,
        elevation_source: source,
        utc_offset_source: source,
    })
}

#[pymethods]
impl PySiteLocation {
    #[new]
    #[pyo3(signature = (latitude_deg, longitude_deg, elevation_m, utc_offset_h))]
    pub fn new(
        latitude_deg: &Bound<'_, PyAny>,
        longitude_deg: &Bound<'_, PyAny>,
        elevation_m: &Bound<'_, PyAny>,
        utc_offset_h: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let inner = site_location_from_parts(
            required_f64(latitude_deg, "latitude_deg")?,
            required_f64(longitude_deg, "longitude_deg")?,
            required_f64(elevation_m, "elevation_m")?,
            required_f64(utc_offset_h, "utc_offset_h")?,
        )?;
        Ok(Self(inner))
    }

    #[getter]
    pub fn latitude_deg(&self) -> f64 {
        self.0.latitude_deg
    }

    #[getter]
    pub fn longitude_deg(&self) -> f64 {
        self.0.longitude_deg
    }

    #[getter]
    pub fn elevation_m(&self) -> f64 {
        self.0.elevation_m
    }

    #[getter]
    pub fn utc_offset_h(&self) -> f64 {
        self.0.utc_offset_h
    }

    fn __repr__(&self) -> String {
        format!(
            "SiteLocation(latitude_deg={}, longitude_deg={}, elevation_m={}, utc_offset_h={})",
            self.0.latitude_deg, self.0.longitude_deg, self.0.elevation_m, self.0.utc_offset_h
        )
    }
}

/// The site argument: a `SiteLocation`, a fully populated
/// `SiteLocationOverride`, or a mapping with the four resolved site keys
/// (`latitude_deg`, `longitude_deg`, `elevation_m`, `utc_offset_h`).
fn site_location_arg(obj: &Bound<'_, PyAny>) -> PyResult<SiteLocation> {
    if let Ok(site) = obj.extract::<PyRef<'_, PySiteLocation>>() {
        return Ok(site.0);
    }
    if let Ok(over) = obj.extract::<PyRef<'_, crate::py_config::PySiteLocationOverride>>() {
        let over = &over.0;
        let missing = [
            ("latitude_deg", over.latitude_deg.is_none()),
            ("longitude_deg", over.longitude_deg.is_none()),
            ("elevation_m", over.elevation_m.is_none()),
            ("utc_offset_h", over.utc_offset_h.is_none()),
        ]
        .into_iter()
        .find_map(|(name, missing)| missing.then_some(name));
        if let Some(name) = missing {
            return Err(PyValueError::new_err(format!(
                "site_location override must set {name}: external weather needs the full \
                 site (latitude_deg, longitude_deg, elevation_m, utc_offset_h)"
            )));
        }
        return site_location_from_parts(
            over.latitude_deg.unwrap_or_default(),
            over.longitude_deg.unwrap_or_default(),
            over.elevation_m.unwrap_or_default(),
            over.utc_offset_h.unwrap_or_default(),
        );
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let field = |name: &str| -> PyResult<f64> {
            match dict.get_item(name)? {
                Some(value) => required_f64(&value, name),
                None => Err(PyKeyError::new_err(format!(
                    "site_location is missing the resolved coordinate '{name}'"
                ))),
            }
        };
        return site_location_from_parts(
            field("latitude_deg")?,
            field("longitude_deg")?,
            field("elevation_m")?,
            field("utc_offset_h")?,
        );
    }
    Err(PyTypeError::new_err(
        "site_location must be a SiteLocation, a fully populated SiteLocationOverride, or a \
         dict with latitude_deg, longitude_deg, elevation_m and utc_offset_h",
    ))
}

/// The annual climate summary a file-free site supplies: the ground, mains,
/// infiltration, and sky-model constants a weather file's annual series
/// otherwise derives. `annual_mean_wind_speed_m_s` is required; there is no
/// invented default. `ashrae_622_wsf` is required only when the building's
/// ventilation needs it, `ground_phase_day` defaults by hemisphere, and
/// `sky_model` selects the clear-sky emissivity model (`clark_allen`,
/// `berdahl_martin`, `brunt`, or `idso`).
#[pyclass(name = "AnnualClimateSummary", frozen, from_py_object)]
#[derive(Debug, Clone, Copy)]
pub struct PyAnnualClimateSummary(pub AnnualClimateSummary);

#[pymethods]
impl PyAnnualClimateSummary {
    #[new]
    #[pyo3(signature = (
        annual_mean_temp_c,
        annual_temp_amplitude_c,
        annual_mean_wind_speed_m_s,
        *,
        ashrae_622_wsf = None,
        ground_phase_day = None,
        sky_model = None,
    ))]
    pub fn new(
        annual_mean_temp_c: &Bound<'_, PyAny>,
        annual_temp_amplitude_c: &Bound<'_, PyAny>,
        annual_mean_wind_speed_m_s: &Bound<'_, PyAny>,
        ashrae_622_wsf: Option<&Bound<'_, PyAny>>,
        ground_phase_day: Option<&Bound<'_, PyAny>>,
        sky_model: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let mut summary = AnnualClimateSummary::new(
            required_f64(annual_mean_temp_c, "annual_mean_temp_c")?,
            required_f64(annual_temp_amplitude_c, "annual_temp_amplitude_c")?,
            required_f64(annual_mean_wind_speed_m_s, "annual_mean_wind_speed_m_s")?,
        );
        if let Some(value) = optional_finite_f64(ashrae_622_wsf, "ashrae_622_wsf")? {
            summary = summary.with_ashrae_622_wsf(value);
        }
        if let Some(value) = optional_finite_f64(ground_phase_day, "ground_phase_day")? {
            summary = summary.with_ground_phase_day(value);
        }
        if let Some(model) = parse_sky_model(sky_model)? {
            summary = summary.with_sky_model(model);
        }
        summary
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(summary))
    }

    #[getter]
    pub fn annual_mean_temp_c(&self) -> f64 {
        self.0.annual_mean_temp_c
    }

    #[getter]
    pub fn annual_temp_amplitude_c(&self) -> f64 {
        self.0.annual_temp_amplitude_c
    }

    #[getter]
    pub fn annual_mean_wind_speed_m_s(&self) -> f64 {
        self.0.annual_mean_wind_speed_m_s
    }

    #[getter]
    pub fn ashrae_622_wsf(&self) -> Option<f64> {
        self.0.ashrae_622_wsf
    }

    #[getter]
    pub fn ground_phase_day(&self) -> Option<f64> {
        self.0.ground_phase_day
    }

    #[getter]
    pub fn sky_model(&self) -> Option<&'static str> {
        self.0.sky_model.map(sky_model_name)
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyRef<'_, PyAnnualClimateSummary>>()
            .is_ok_and(|other| self.0 == other.0)
    }

    fn __repr__(&self) -> String {
        format!(
            "AnnualClimateSummary(annual_mean_temp_c={}, annual_temp_amplitude_c={}, \
             annual_mean_wind_speed_m_s={}, ashrae_622_wsf={:?}, ground_phase_day={:?}, \
             sky_model={:?})",
            self.0.annual_mean_temp_c,
            self.0.annual_temp_amplitude_c,
            self.0.annual_mean_wind_speed_m_s,
            self.0.ashrae_622_wsf,
            self.0.ground_phase_day,
            self.0.sky_model.map(sky_model_name),
        )
    }
}

/// File-free external weather construction: the explicit site, its annual
/// climate summary, and an optional assembly-only initial weather tick.
///
/// `initial_weather` seeds the zones and assembly environment state and is
/// validated against the run's start epoch; it is never reused as step 0's
/// runtime tick. Omitted, the assembly baseline is the annual mean
/// temperature, 50 percent relative humidity, annual mean wind, zero solar
/// irradiance, and the site's ISA pressure.
#[pyclass(name = "ExternalWeatherConfig", frozen, from_py_object)]
#[derive(Debug, Clone)]
pub struct PyExternalWeatherConfig(pub ExternalWeatherConfig);

#[pymethods]
impl PyExternalWeatherConfig {
    #[new]
    #[pyo3(signature = (site_location, climate, *, initial_weather = None))]
    pub fn new(
        site_location: &Bound<'_, PyAny>,
        climate: &Bound<'_, PyAny>,
        initial_weather: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let site_location = site_location_arg(site_location)?;
        let climate = climate
            .extract::<PyRef<'_, PyAnnualClimateSummary>>()
            .map_err(|_| PyTypeError::new_err("climate must be an AnnualClimateSummary"))?
            .0;
        let initial_weather = match initial_weather {
            None => None,
            Some(obj) if obj.is_none() => None,
            Some(obj) => Some(
                obj.extract::<PyRef<'_, PyWeatherTick>>()
                    .map_err(|_| {
                        PyTypeError::new_err("initial_weather must be a WeatherTick or None")
                    })?
                    .0,
            ),
        };
        let config = ExternalWeatherConfig {
            site_location,
            climate,
            initial_weather,
        };
        config
            .validate()
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self(config))
    }

    #[getter]
    pub fn site_location(&self) -> PySiteLocation {
        PySiteLocation(self.0.site_location)
    }

    #[getter]
    pub fn climate(&self) -> PyAnnualClimateSummary {
        PyAnnualClimateSummary(self.0.climate)
    }

    #[getter]
    pub fn initial_weather(&self) -> Option<PyWeatherTick> {
        self.0.initial_weather.map(PyWeatherTick)
    }

    fn __repr__(&self) -> String {
        format!(
            "ExternalWeatherConfig(site_location={:?}, climate={:?}, initial_weather={:?})",
            self.0.site_location,
            self.0.climate,
            self.0.initial_weather.is_some()
        )
    }
}

/// One resolved fleet weather argument: no tick, one broadcast tick, or one
/// tick per premise. A `WeatherBatch` stays as its Python handle until the
/// caller has checked its buffers against any writable batch outputs and
/// copied its channels into the reusable scratch buffer.
pub(crate) enum FleetWeatherArg {
    None,
    Broadcast(WeatherTick),
    PerPremise(Vec<WeatherTick>),
    Batch(Py<PyWeatherBatch>),
}

impl FleetWeatherArg {
    /// Validates a per-premise or batch argument against the fleet's fixed
    /// dwelling count before materializing its ticks, then copies a batch's
    /// current channel values into the caller's reusable scratch buffer while
    /// the GIL is held. A wrong-length batch or sequence is rejected before
    /// any copy or scratch return, so a rejected allocation never becomes
    /// the fleet's retained scratch. Non-batch arguments leave the scratch
    /// untouched.
    pub(crate) fn materialize(
        self,
        py: Python<'_>,
        expected_len: usize,
        scratch: &mut Vec<WeatherTick>,
    ) -> PyResult<MaterializedFleetWeather> {
        match self {
            Self::None => Ok(MaterializedFleetWeather {
                weather: OwnedFleetWeather::None,
            }),
            Self::Broadcast(tick) => Ok(MaterializedFleetWeather {
                weather: OwnedFleetWeather::Broadcast(tick),
            }),
            Self::PerPremise(ticks) => {
                if ticks.len() != expected_len {
                    return Err(PyValueError::new_err(format!(
                        "per-premise weather holds {} ticks for {expected_len} dwellings: \
                         one WeatherTick per premise",
                        ticks.len()
                    )));
                }
                Ok(MaterializedFleetWeather {
                    weather: OwnedFleetWeather::PerPremise(ticks),
                })
            }
            Self::Batch(batch) => {
                let batch = batch.bind(py).borrow();
                if batch.len() != expected_len {
                    return Err(PyValueError::new_err(format!(
                        "the WeatherBatch holds {} ticks for {expected_len} dwellings: \
                         one tick per premise",
                        batch.len()
                    )));
                }
                batch.copy_ticks_into(scratch)?;
                Ok(MaterializedFleetWeather {
                    weather: OwnedFleetWeather::PerPremise(std::mem::take(scratch)),
                })
            }
        }
    }
}

/// Owned fleet weather ready for a GIL-released step.
pub(crate) enum OwnedFleetWeather {
    None,
    Broadcast(WeatherTick),
    PerPremise(Vec<WeatherTick>),
}

impl OwnedFleetWeather {
    pub(crate) fn as_fleet_weather(&self) -> hares_fleet::FleetWeather<'_> {
        match self {
            Self::None => hares_fleet::FleetWeather::None,
            Self::Broadcast(tick) => hares_fleet::FleetWeather::Broadcast(*tick),
            Self::PerPremise(ticks) => hares_fleet::FleetWeather::PerPremise(ticks),
        }
    }
}

/// Owned fleet weather ready for a GIL-released step.
pub(crate) struct MaterializedFleetWeather {
    pub(crate) weather: OwnedFleetWeather,
}

impl MaterializedFleetWeather {
    /// Returns the step's owned tick buffer to the fleet's reusable weather
    /// scratch so its capacity survives for the next batch step.
    pub(crate) fn return_scratch(self, scratch: &mut Vec<WeatherTick>) {
        if let OwnedFleetWeather::PerPremise(ticks) = self.weather {
            *scratch = ticks;
        }
    }
}

/// Resolve the optional `weather` argument of a Python fleet step.
pub(crate) fn fleet_weather_arg(obj: Option<&Bound<'_, PyAny>>) -> PyResult<FleetWeatherArg> {
    let Some(obj) = obj else {
        return Ok(FleetWeatherArg::None);
    };
    if obj.is_none() {
        return Ok(FleetWeatherArg::None);
    }
    if let Ok(tick) = obj.extract::<PyRef<'_, PyWeatherTick>>() {
        return Ok(FleetWeatherArg::Broadcast(tick.0));
    }
    if let Ok(batch) = obj.extract::<Py<PyWeatherBatch>>() {
        return Ok(FleetWeatherArg::Batch(batch));
    }
    if obj.is_instance_of::<PyString>() {
        return Err(PyTypeError::new_err(
            "weather must be a WeatherTick, a sequence of WeatherTick, a WeatherBatch, or None",
        ));
    }
    let ticks = obj
        .extract::<Vec<PyRef<'_, PyWeatherTick>>>()
        .map_err(|_| {
            PyTypeError::new_err(
                "weather must be a WeatherTick, a sequence of WeatherTick, a WeatherBatch, \
                 or None",
            )
        })?;
    Ok(FleetWeatherArg::PerPremise(
        ticks.into_iter().map(|tick| tick.0).collect(),
    ))
}

/// Resolve the optional `weather` argument of a single dwelling step: a
/// `WeatherTick`, a one-tick `WeatherBatch` (its single tick consumed and
/// the batch scratch returned), or `None`.
pub(crate) fn dwelling_weather_arg(
    obj: Option<&Bound<'_, PyAny>>,
    scratch: &mut Vec<WeatherTick>,
) -> PyResult<Option<WeatherTick>> {
    let Some(obj) = obj else {
        return Ok(None);
    };
    if obj.is_none() {
        return Ok(None);
    }
    if let Ok(tick) = obj.extract::<PyRef<'_, PyWeatherTick>>() {
        return Ok(Some(tick.0));
    }
    if let Ok(batch) = obj.extract::<Py<PyWeatherBatch>>() {
        let batch = batch.bind(obj.py()).borrow();
        let len = batch.len();
        if len != 1 {
            return Err(PyValueError::new_err(format!(
                "a dwelling step accepts a WeatherBatch holding exactly one tick, got {len}"
            )));
        }
        batch.copy_ticks_into(scratch)?;
        return Ok(Some(scratch[0]));
    }
    Err(PyTypeError::new_err(
        "weather must be a WeatherTick, a WeatherBatch holding one tick, or None",
    ))
}

/// Register the external-weather Python classes on the extension module.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyWeatherTick>()?;
    module.add_class::<PyWeatherBatch>()?;
    module.add_class::<PySiteLocation>()?;
    module.add_class::<PyAnnualClimateSummary>()?;
    module.add_class::<PyExternalWeatherConfig>()?;
    Ok(())
}
