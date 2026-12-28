//! The parsed-input handles: parse once, share the handle across every
//! dwelling built from it. A handle built from a deleted file still
//! builds dwellings: construction reads the handle, never the file.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyAnyMethods, PyDict, PyType};

use hares_input::{
    DefaultsSource, InputSource, ParsedDefaults, ParsedHpxml, ParsedSchedule, ParsedWeather,
    WeatherFormat, WeatherInput, ZipOverride,
};

use crate::py_dwelling::{construct_detached, to_py_err};
use crate::utils::python_to_json_value;

/// The weather format a text or bytes weather input parses as: the path
/// form detects it from the file, content cannot be re-detected.
fn weather_format_from_str(name: &str) -> PyResult<WeatherFormat> {
    match name {
        "epw" => Ok(WeatherFormat::Epw),
        "psm3" => Ok(WeatherFormat::Psm3),
        "res_stock_csv" => Ok(WeatherFormat::ResStockCsv),
        "tmy3" => Ok(WeatherFormat::Tmy3),
        other => Err(PyValueError::new_err(format!(
            "unknown weather format '{other}': expected one of \
             'epw', 'psm3', 'res_stock_csv', 'tmy3'"
        ))),
    }
}

/// One parsed HPXML document, shared by reference.
#[pyclass(frozen, name = "ParsedHpxml")]
#[doc = "One parsed HPXML document: parse once, build many dwellings."]
pub struct PyParsedHpxml {
    pub(crate) inner: Arc<ParsedHpxml>,
}

#[pymethods]
impl PyParsedHpxml {
    /// Parse the document at `path`, with the GIL released.
    #[classmethod]
    pub fn from_path(_cls: &Bound<'_, PyType>, py: Python<'_>, path: &str) -> PyResult<Self> {
        let source = InputSource::Path(path.into());
        let inner =
            construct_detached(py, move || ParsedHpxml::parse(&source)).map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Parse the document from `text`, with the GIL released.
    #[classmethod]
    pub fn from_text(_cls: &Bound<'_, PyType>, py: Python<'_>, text: &str) -> PyResult<Self> {
        let source = InputSource::Text(text.into());
        let inner =
            construct_detached(py, move || ParsedHpxml::parse(&source)).map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

/// One parsed weather input, shared by reference; a file-backed handle
/// computes each step resolution's resampled series once and shares it.
#[pyclass(frozen, name = "ParsedWeather")]
#[doc = "One parsed weather input: parse once, build many dwellings."]
pub struct PyParsedWeather {
    pub(crate) inner: Arc<ParsedWeather>,
}

#[pymethods]
impl PyParsedWeather {
    /// Parse the weather file at `path` (the format detected from the
    /// file), with the GIL released.
    #[classmethod]
    pub fn from_path(_cls: &Bound<'_, PyType>, py: Python<'_>, path: &str) -> PyResult<Self> {
        let input = WeatherInput::Path(path.into());
        let inner =
            construct_detached(py, move || ParsedWeather::parse(&input)).map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Parse the weather `text` as `format` (`'epw'`, `'psm3'`,
    /// `'res_stock_csv'` or `'tmy3'`; content cannot be re-detected), with
    /// the GIL released.
    #[classmethod]
    pub fn from_text(
        _cls: &Bound<'_, PyType>,
        py: Python<'_>,
        text: &str,
        format: &str,
    ) -> PyResult<Self> {
        let format = weather_format_from_str(format)?;
        let input = WeatherInput::Text {
            content: text.into(),
            format,
        };
        let inner =
            construct_detached(py, move || ParsedWeather::parse(&input)).map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Build an external-weather handle from a validated
    /// `ExternalWeatherConfig`: the handle carries no weather file and is
    /// stepped with `WeatherTick` values.
    #[classmethod]
    pub fn from_external(
        _cls: &Bound<'_, PyType>,
        py: Python<'_>,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let config = config
            .extract::<PyRef<'_, crate::py_external_weather::PyExternalWeatherConfig>>()
            .map_err(|_| PyValueError::new_err("config must be an ExternalWeatherConfig"))?
            .0
            .clone();
        let input = WeatherInput::External(config);
        let inner =
            construct_detached(py, move || ParsedWeather::parse(&input)).map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Whether this handle is the file-free external weather form (it has no
    /// weather series to resample).
    #[getter]
    fn is_external(&self) -> bool {
        self.inner.is_external()
    }

    /// The file header's elevation, metres (the site resolution's
    /// fallback when the HPXML's site declares none).
    #[getter]
    fn elevation_m(&self) -> f64 {
        self.inner.meta().elevation_m
    }

    /// The file header's latitude, degrees.
    #[getter]
    fn latitude(&self) -> f64 {
        self.inner.meta().latitude
    }

    /// The file header's longitude, degrees.
    #[getter]
    fn longitude(&self) -> f64 {
        self.inner.meta().longitude
    }

    /// The file header's UTC offset, hours.
    #[getter]
    fn timezone_offset_h(&self) -> f64 {
        self.inner.meta().timezone_offset_h
    }
}

/// One parsed schedule (a CSV or the generated schedule), shared by
/// reference.
#[pyclass(frozen, name = "ParsedSchedule")]
#[doc = "One parsed schedule: parse once, build many dwellings."]
pub struct PyParsedSchedule {
    pub(crate) inner: Arc<ParsedSchedule>,
}

#[pymethods]
impl PyParsedSchedule {
    /// Parse the schedule CSV at `path`, with the GIL released.
    /// `weather_meta` is the parsed weather whose meta a schedule's
    /// offset-less timestamps resolve against, the same fallback the
    /// config path passes.
    #[classmethod]
    #[pyo3(signature = (path, weather_meta = None))]
    pub fn from_path(
        _cls: &Bound<'_, PyType>,
        py: Python<'_>,
        path: &str,
        weather_meta: Option<&PyParsedWeather>,
    ) -> PyResult<Self> {
        let meta = weather_meta.map(|weather| weather.inner.meta().clone());
        let source = InputSource::Path(path.into());
        let inner = construct_detached(py, move || ParsedSchedule::parse(&source, meta.as_ref()))
            .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Parse the schedule CSV from `text`, with the GIL released.
    /// `weather_meta` is the parsed weather whose meta a schedule's
    /// offset-less timestamps resolve against, the same fallback the
    /// config path passes.
    #[classmethod]
    #[pyo3(signature = (text, weather_meta = None))]
    pub fn from_text(
        _cls: &Bound<'_, PyType>,
        py: Python<'_>,
        text: &str,
        weather_meta: Option<&PyParsedWeather>,
    ) -> PyResult<Self> {
        let meta = weather_meta.map(|weather| weather.inner.meta().clone());
        let source = InputSource::Text(text.into());
        let inner = construct_detached(py, move || ParsedSchedule::parse(&source, meta.as_ref()))
            .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

/// Deserialize one class override after the Python-to-JSON conversion.
/// JSON null must not become an absent `Option` field: the caller supplied
/// a non-numeric coefficient, which the Python boundary rejects.
fn zip_override_from_json(class_name: &str, json: serde_json::Value) -> PyResult<ZipOverride> {
    if let serde_json::Value::Object(fields) = &json
        && let Some((field, _)) = fields.iter().find(|(_, value)| value.is_null())
    {
        return Err(PyValueError::new_err(format!(
            "invalid ZIP override for class '{class_name}': field '{field}' must be numeric, \
             not null"
        )));
    }
    serde_json::from_value(json).map_err(|err| {
        PyValueError::new_err(format!(
            "invalid ZIP override for class '{class_name}': {err}"
        ))
    })
}

/// The ZIP class overrides a Python mapping names: each key is an
/// equipment class name, each value a `ZipOverride` mapping (a subset of
/// `zp`/`ip`/`pp`/`zq`/`iq`/`pq`/`pf`/`v0`). An unknown field, a
/// non-finite float, or a non-numeric value raises `ValueError` here, at
/// the Python boundary, before any Rust call sees it.
fn zip_overrides_from_py(
    dict: Option<&Bound<'_, PyDict>>,
) -> PyResult<BTreeMap<String, ZipOverride>> {
    let Some(dict) = dict else {
        return Ok(BTreeMap::new());
    };
    let mut overrides = BTreeMap::new();
    for (key, value) in dict.iter() {
        let class_name: String = key.extract().map_err(|_| {
            PyValueError::new_err("ZIP class override keys must be equipment class name strings")
        })?;
        let json = python_to_json_value(&value)?;
        let override_zip = zip_override_from_json(&class_name, json)?;
        overrides.insert(class_name, override_zip);
    }
    Ok(overrides)
}

/// The parsed defaults tree: the base directory plus per-file
/// replacements, loaded once and shared.
#[pyclass(frozen, name = "ParsedDefaults")]
#[doc = "The parsed defaults tree: load once, build many dwellings."]
pub struct PyParsedDefaults {
    pub(crate) inner: Arc<ParsedDefaults>,
}

#[pymethods]
impl PyParsedDefaults {
    #[new]
    #[pyo3(signature = (base, files = None, zip_class_overrides = None))]
    pub fn new(
        py: Python<'_>,
        base: &str,
        files: Option<&Bound<'_, PyDict>>,
        zip_class_overrides: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let mut replacements = BTreeMap::new();
        if let Some(files) = files {
            for (key, value) in files.iter() {
                let relative: String = key.extract()?;
                let content: String = value.extract()?;
                replacements.insert(relative, InputSource::Text(content.into()));
            }
        }
        let zip_overrides = zip_overrides_from_py(zip_class_overrides)?;
        let source = DefaultsSource {
            base: std::path::PathBuf::from(base),
            files: replacements,
        };
        let inner = construct_detached(py, move || {
            let parsed = ParsedDefaults::parse(&source)?;
            if zip_overrides.is_empty() {
                Ok(parsed)
            } else {
                parsed.with_zip_overrides(&zip_overrides)
            }
        })
        .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// The defaults files the load read, in load order: the relative
    /// paths of the store's input log, the read list the input schema's
    /// `defaults_files` publishes.
    #[pyo3(name = "read_files")]
    pub fn read_files(&self) -> Vec<String> {
        self.inner.read_files()
    }

    /// The tree with one file replaced: that file re-parsed, every other
    /// table shared with this handle.
    pub fn with_file(&self, py: Python<'_>, relative_path: &str, content: &str) -> PyResult<Self> {
        let inner = construct_detached(py, {
            let inner = Arc::clone(&self.inner);
            let source = InputSource::Text(content.into());
            let relative = relative_path.to_string();
            move || inner.with_file(&relative, source)
        })
        .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// The tree with class-level ZIP rows overridden: each named class's
    /// effective row (including any earlier replacement) has the override's
    /// present fields merged onto it, the merged table is validated, and the
    /// result travels the same `zip_parameters.toml` replacement path
    /// `with_file` uses (full provenance and replay). An unknown class name
    /// raises `ValueError` naming the valid class keys.
    pub fn with_zip_overrides(
        &self,
        py: Python<'_>,
        overrides: &Bound<'_, PyDict>,
    ) -> PyResult<Self> {
        let overrides = zip_overrides_from_py(Some(overrides))?;
        let inner = construct_detached(py, {
            let inner = Arc::clone(&self.inner);
            move || inner.with_zip_overrides(&overrides)
        })
        .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// The tree with one class's ZIP row overridden: the thin wrapper over
    /// [`Self::with_zip_overrides`]. The coefficients are keyword arguments
    /// (`zp`, `ip`, `pp`, `zq`, `iq`, `pq`, `pf`, `v0`); an unknown
    /// coefficient or a non-finite value raises `ValueError`.
    #[pyo3(signature = (class_name, **coefficients))]
    pub fn with_zip_for_class(
        &self,
        py: Python<'_>,
        class_name: &str,
        coefficients: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let coefficients = coefficients
            .filter(|dict| !dict.is_empty())
            .ok_or_else(|| {
                PyValueError::new_err("with_zip_for_class requires at least one ZIP coefficient")
            })?;
        let json = python_to_json_value(coefficients.as_any())?;
        let override_zip = zip_override_from_json(class_name, json)?;
        let class_name = class_name.to_string();
        let inner = construct_detached(py, {
            let inner = Arc::clone(&self.inner);
            move || inner.with_zip_for_class(&class_name, override_zip)
        })
        .map_err(to_py_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

/// One Python constructor argument that is either a path/content or an
/// already-parsed handle: the source form parses through the handle seam,
/// the handle form shares its parse.
#[derive(Clone)]
pub(crate) enum HpxmlArg {
    Source(InputSource),
    Parsed(Arc<ParsedHpxml>),
}

#[derive(Clone)]
pub(crate) enum ScheduleArg {
    Source(InputSource),
    Parsed(Arc<ParsedSchedule>),
}

#[derive(Clone)]
pub(crate) enum WeatherArg {
    Source(Box<WeatherInput>),
    Parsed(Arc<ParsedWeather>),
}

#[derive(Clone)]
pub(crate) enum DefaultsArg {
    Source(DefaultsSource),
    Parsed(Arc<ParsedDefaults>),
}

impl HpxmlArg {
    /// The record the dwelling config stores: an already-parsed handle
    /// contributes its own record, so construction parses the document
    /// through the same source path a fresh config does.
    pub(crate) fn into_record(self) -> InputSource {
        match self {
            Self::Source(source) => source,
            Self::Parsed(handle) => handle.record().clone(),
        }
    }
}

impl ScheduleArg {
    /// The record a `DwellingConfig` stores. A handle over a *generated*
    /// schedule carries no file, so it records no source: a record-based
    /// surface refuses such a handle up front, while the dwelling and
    /// blueprint constructors keep the handle itself and use its series.
    pub(crate) fn into_record(self) -> Option<InputSource> {
        match self {
            Self::Source(source) => Some(source),
            Self::Parsed(handle) => handle.record().cloned(),
        }
    }
}

impl WeatherArg {
    /// The weather record the dwelling config stores.
    pub(crate) fn into_record(self) -> WeatherInput {
        match self {
            Self::Source(source) => *source,
            Self::Parsed(handle) => handle.record().clone(),
        }
    }
}

impl DefaultsArg {
    /// The defaults record the dwelling config stores.
    pub(crate) fn into_record(self) -> DefaultsSource {
        match self {
            Self::Source(source) => source,
            Self::Parsed(handle) => handle.record().clone(),
        }
    }
}

/// The `zone_manifest` argument: a file path, inline TOML/JSON content, a
/// mapping normalized to JSON, or `None`.
///
/// A mapping crosses as canonical JSON text through the same `ZoneManifest`
/// serde schema the Rust config path parses, so unknown keys and malformed
/// values fail closed with the parser's own error. A plain string is a file
/// path unless it is not an existing file and reads as inline content
/// (leading JSON object/array, a newline, or a TOML `key = value`).
pub(crate) fn zone_manifest_arg(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<InputSource>> {
    let Some(obj) = obj else {
        return Ok(None);
    };
    if obj.is_none() {
        return Ok(None);
    }
    if obj.cast::<PyDict>().is_ok() {
        let value = python_to_json_value(obj)?;
        let text = serde_json::to_string(&value).map_err(|err| {
            PyValueError::new_err(format!("zone_manifest could not be serialized: {err}"))
        })?;
        return validated_zone_manifest_text(text).map(Some);
    }
    let text: String = obj.extract().map_err(|_| {
        PyValueError::new_err(
            "zone_manifest must be a path, inline TOML/JSON string, dict, or None",
        )
    })?;
    let trimmed = text.trim_start();
    let is_inline = trimmed.starts_with('{')
        || trimmed.starts_with('[')
        || text.contains('\n')
        || trimmed.contains('=');
    if is_inline && !std::path::Path::new(&text).is_file() {
        validated_zone_manifest_text(text).map(Some)
    } else {
        Ok(Some(InputSource::Path(text.into())))
    }
}

/// Validate an in-memory manifest text through the canonical `ZoneManifest`
/// schema before it is recorded, so a malformed mapping or inline string
/// fails immediately with the parser's typed error rather than surfacing
/// later during construction.
fn validated_zone_manifest_text(text: String) -> PyResult<InputSource> {
    hares_input::parse_zone_manifest_str(&text, "the zone manifest").map_err(to_py_err)?;
    Ok(InputSource::Text(text.into()))
}

/// The `hpxml` argument: a path string or a `ParsedHpxml`.
pub(crate) fn hpxml_arg(obj: &Bound<'_, PyAny>) -> PyResult<HpxmlArg> {
    if let Ok(handle) = obj.extract::<PyRef<'_, PyParsedHpxml>>() {
        return Ok(HpxmlArg::Parsed(Arc::clone(&handle.inner)));
    }
    let path: String = obj
        .extract()
        .map_err(|_| PyValueError::new_err("hpxml must be a path or a ParsedHpxml"))?;
    Ok(HpxmlArg::Source(InputSource::Path(path.into())))
}

/// The `schedule` argument: a path string, a `ParsedSchedule`, or `None`.
pub(crate) fn schedule_arg(obj: &Bound<'_, PyAny>) -> PyResult<Option<ScheduleArg>> {
    if obj.is_none() {
        return Ok(None);
    }
    if let Ok(handle) = obj.extract::<PyRef<'_, PyParsedSchedule>>() {
        return Ok(Some(ScheduleArg::Parsed(Arc::clone(&handle.inner))));
    }
    let path: String = obj
        .extract()
        .map_err(|_| PyValueError::new_err("schedule must be a path, a ParsedSchedule, or None"))?;
    Ok(Some(ScheduleArg::Source(InputSource::Path(path.into()))))
}

/// The `weather` argument: a path string, a `ParsedWeather`, or an
/// `ExternalWeatherConfig`.
pub(crate) fn weather_arg(obj: &Bound<'_, PyAny>) -> PyResult<WeatherArg> {
    if let Ok(handle) = obj.extract::<PyRef<'_, PyParsedWeather>>() {
        return Ok(WeatherArg::Parsed(Arc::clone(&handle.inner)));
    }
    if let Ok(config) =
        obj.extract::<PyRef<'_, crate::py_external_weather::PyExternalWeatherConfig>>()
    {
        return Ok(WeatherArg::Source(Box::new(WeatherInput::External(
            config.0.clone(),
        ))));
    }
    let path: String = obj.extract().map_err(|_| {
        PyValueError::new_err(
            "weather must be a path, a ParsedWeather, or an ExternalWeatherConfig",
        )
    })?;
    Ok(WeatherArg::Source(Box::new(WeatherInput::Path(
        path.into(),
    ))))
}

/// The `defaults` argument: a path string or a `ParsedDefaults`. `None`
/// (the constructor's signature default, resolved by the callers before
/// this helper runs) is the packaged tree: the binding's own resolution
/// here covers an explicit `None` reaching the helper.
pub(crate) fn defaults_arg(obj: &Bound<'_, PyAny>) -> PyResult<DefaultsArg> {
    if obj.is_none() {
        return Ok(DefaultsArg::Source(DefaultsSource::directory(
            packaged_defaults_dir(obj.py())?,
        )));
    }
    if let Ok(handle) = obj.extract::<PyRef<'_, PyParsedDefaults>>() {
        return Ok(DefaultsArg::Parsed(Arc::clone(&handle.inner)));
    }
    let path: PathBuf = obj
        .extract()
        .map_err(|_| PyValueError::new_err("defaults must be a path or a ParsedDefaults"))?;
    Ok(DefaultsArg::Source(DefaultsSource::directory(path)))
}

/// The `defaults` argument: a path string or a `ParsedDefaults`. An absent
/// argument is the packaged tree, resolved from the extension module's own
/// location, never a working-directory guess and never a silent empty
/// store.
pub(crate) fn defaults_arg_or_packaged(
    py: Python<'_>,
    obj: Option<&Bound<'_, PyAny>>,
) -> PyResult<DefaultsArg> {
    match obj {
        Some(obj) => defaults_arg(obj),
        None => Ok(DefaultsArg::Source(DefaultsSource::directory(
            packaged_defaults_dir(py)?,
        ))),
    }
}

/// The packaged defaults directory: the `defaults` tree the installed
/// `hares` package carries, resolved from the extension module's own
/// location. The default defaults source: a caller without an explicit
/// `defaults` path gets the packaged tree, never a working-directory
/// guess and never a silent empty store.
pub(crate) fn packaged_defaults_dir(py: Python<'_>) -> PyResult<PathBuf> {
    let module = py.import("hares._hares")?;
    let file: PathBuf = module
        .getattr("__file__")?
        .extract()
        .map_err(|_| PyValueError::new_err("the extension module's __file__ is not a path"))?;
    let dir = file
        .parent()
        .map(|parent| parent.join("defaults"))
        .ok_or_else(|| {
            PyValueError::new_err("the extension module has no parent directory to resolve the packaged defaults under")
        })?;
    tracing::debug!(
        path = %dir.display(),
        "the packaged defaults directory resolved"
    );
    Ok(dir)
}

/// The packaged defaults directory as a `pathlib.Path`: the resolution a
/// dwelling built with no `defaults` keyword reads, exposed for callers
/// that want the path itself.
#[pyfunction]
pub fn defaults_dir(py: Python<'_>) -> PyResult<Py<PyAny>> {
    let dir = packaged_defaults_dir(py)?;
    let path = py
        .import("pathlib")?
        .getattr("Path")?
        .call1((dir.display().to_string(),))?;
    Ok(path.into_any().unbind())
}
