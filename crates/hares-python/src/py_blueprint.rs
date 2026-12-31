//! Python bindings for pre-build dwelling blueprint: the builder mutates
//! equipment, and `build()` freezes it and builds the dwelling from the
//! frozen, shared blueprint.

use std::sync::Arc;

use hares_core::{DwellingBlueprint, DwellingBlueprintBuilder, DwellingConfig};
use hares_input::{ParsedDefaults, ParsedHpxml, ParsedSchedule, ParsedWeather};
use hares_types::EndUse;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyType};

use crate::py_config::{PyNaturalVentilationConfig, apply_natural_ventilation_override};
use crate::py_dwelling::{PyDwelling, construct_detached, to_py_err};
use crate::py_enums::PyEndUse;
use crate::py_hvac::{hvac_stage_table_to_py, multi_head_stage_table_to_py};
use crate::py_inputs::{
    DefaultsArg, HpxmlArg, PyParsedDefaults, PyParsedHpxml, PyParsedSchedule, PyParsedWeather,
    ScheduleArg, WeatherArg, hpxml_arg, schedule_arg, weather_arg,
};
use crate::py_resolved::resolved_model_to_py;

#[pyclass(name = "DwellingBlueprint")]
#[doc = "A two-phase dwelling blueprint: first inspect and swap equipment, then build."]
pub struct PyDwellingBlueprint {
    builder: Option<DwellingBlueprintBuilder>,
    config: DwellingConfig,
    /// The custom-equipment hooks' original exceptions, shared with every
    /// adapter a factory builds and handed to the dwelling `build()`
    /// produces, so an exception raised during a factory or a hook is
    /// re-raised with its exact traceback.
    custom_equipment_errors: crate::py_bridge::PyErrorSlot,
}

#[pymethods]
impl PyDwellingBlueprint {
    /// Create a DwellingBlueprint from HPXML, schedule, and weather file paths
    /// or parsed handles. A handle is shared: its parse is used as is, a
    /// path is parsed here.
    #[classmethod]
    #[pyo3(signature = (hpxml, schedule, weather, config, *, bldg_id = 0, defaults = None, overrides = None, zone_manifest = None, natural_ventilation = None, **unexpected))]
    // PyO3 #[classmethod] constructor must match the Python API parameter list.
    #[allow(clippy::too_many_arguments)]
    pub fn from_hpxml(
        _cls: &Bound<'_, PyType>,
        hpxml: &Bound<'_, PyAny>,
        schedule: Option<&Bound<'_, PyAny>>,
        weather: &Bound<'_, PyAny>,
        config: crate::py_config::PySimulationConfig,
        bldg_id: i64,
        defaults: Option<&Bound<'_, PyAny>>,
        overrides: Option<&Bound<'_, PyDict>>,
        zone_manifest: Option<&Bound<'_, PyAny>>,
        natural_ventilation: Option<PyNaturalVentilationConfig>,
        unexpected: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        // The dwelling-level keywords are the config's own; every simulation
        // setting rides on the one SimulationConfig object. Every handle
        // argument is shared: its parse is used as is. The sources' parses
        // and the assembly run in the detached section, the GIL released.
        let (mut config, inputs) =
            crate::py_config::resolve_args(crate::py_config::DwellingConfigArgs {
                hpxml: hpxml_arg(hpxml)?,
                schedule: schedule_arg_maybe(schedule)?,
                weather: weather_arg(weather)?,
                defaults: crate::py_inputs::defaults_arg_or_packaged(_cls.py(), defaults)?,
                config,
                bldg_id,
                overrides,
                zone_manifest: crate::py_inputs::zone_manifest_arg(zone_manifest)?,
                unexpected,
            })?;
        apply_natural_ventilation_override(&mut config, natural_ventilation.as_ref())?;
        let settings = config.settings.clone();
        let builder = construct_detached(_cls.py(), move || {
            let inputs = builder_inputs(&inputs)?;
            DwellingBlueprintBuilder::new(inputs, settings)
        })
        .map_err(to_py_err)?;
        Ok(Self {
            builder: Some(builder),
            config,
            custom_equipment_errors: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Registers a factory that produces a fresh `CustomEquipment` instance
    /// on every assembly (`validate`, `catalogue`, `build`, a seeded rebuild
    /// and every `SimulationPlan` segment), so no two dwellings alias one
    /// mutable host object. A non-callable is rejected eagerly with
    /// `TypeError`. `equipment_names()` stays side-effect free: it never
    /// invokes a factory.
    pub fn add_custom_equipment(&mut self, factory: &Bound<'_, PyAny>) -> PyResult<()> {
        if !factory.is_callable() {
            let repr = factory
                .repr()
                .map(|r| r.to_string())
                .unwrap_or_else(|_| "unprintable".to_string());
            return Err(PyTypeError::new_err(format!(
                "add_custom_equipment expects a callable factory returning a \
                 CustomEquipment, got {repr}"
            )));
        }
        let callable = factory.clone().unbind();
        let slot = Arc::clone(&self.custom_equipment_errors);
        let bp = self
            .builder
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        bp.add_custom_equipment_factory(Arc::new(move || {
            crate::py_custom_equipment::adapter_from_factory(&callable, &slot)
        }));
        Ok(())
    }

    /// Return the list of equipment names currently in the blueprint.
    pub fn equipment_names(&self) -> PyResult<Vec<String>> {
        let bp = self
            .builder
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        Ok(bp.equipment_names().into_iter().map(String::from).collect())
    }

    /// The composition-resolved stage table of the named DX equipment, or
    /// `None` when no matching DX equipment exists. `stage_capacities_w` is
    /// `None` while the capacity is deferred to autosizing; the capacity
    /// ratios, EIRs, SHRs, curves, speed-control mode, PLF coefficient, and
    /// rating are populated immediately.
    pub fn hvac_stage_table(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        let bp = self
            .builder
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        match bp.hvac_stage_table(name) {
            Some(table) => hvac_stage_table_to_py(py, &table),
            None => Ok(py.None()),
        }
    }

    /// The composition-resolved multi-head stage summary of the `Multi Head
    /// Mini Split` equipment named `name`, or `None` for any other class. An
    /// outdoor capacity still pending autosize reports empty stage capacities
    /// and `autosize = True`; head-only autosizing retains explicit outdoor stages.
    pub fn multi_head_stage_table(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        let bp = self
            .builder
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        match bp.multi_head_stage_table(name) {
            Some(table) => multi_head_stage_table_to_py(py, &table),
            None => Ok(py.None()),
        }
    }

    /// Remove equipment by its instance name.
    pub fn remove_equipment(&mut self, name: &str) -> PyResult<()> {
        let bp = self
            .builder
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        let _removed = bp.remove_equipment(name).map_err(to_py_err)?;
        Ok(())
    }

    /// Remove all equipment serving the given end-use(s).
    /// Accepts a single EndUse or a list[EndUse].
    pub fn remove_equipment_by_end_use(&mut self, end_uses: &Bound<'_, PyAny>) -> PyResult<usize> {
        let bp = self
            .builder
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        let rust_uses: Vec<EndUse> = if let Ok(single) = end_uses.extract::<PyEndUse>() {
            vec![EndUse::from(single)]
        } else if let Ok(list) = end_uses.extract::<Vec<PyEndUse>>() {
            list.into_iter().map(EndUse::from).collect()
        } else {
            return Err(PyValueError::new_err(
                "end_uses must be an EndUse or list[EndUse]",
            ));
        };
        Ok(bp.remove_equipment_by_end_use(&rust_uses))
    }

    /// Set (or clear, with `None`) the dwelling's operable-window
    /// natural-ventilation policy, before `build()`. The override travels in
    /// `overrides.json`, so unlike the equipment mutators this does not mark
    /// the blueprint edited and a replay reproduces it cleanly.
    pub fn set_natural_ventilation(
        &mut self,
        config: Option<PyNaturalVentilationConfig>,
    ) -> PyResult<()> {
        let bp = self
            .builder
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        bp.set_natural_ventilation(config.as_ref().map(|config| &config.0))
            .map_err(to_py_err)
    }

    /// Add a typed equipment config object (GasFurnace, ASHPHeater, etc.).
    pub fn add_equipment(&mut self, obj: &Bound<'_, PyAny>) -> PyResult<()> {
        let bp = self
            .builder
            .as_mut()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        let spec = crate::py_spec::blueprint_equipment_spec_from_py(obj, bp.building())?;
        bp.add_equipment_spec(spec).map_err(to_py_err)?;
        Ok(())
    }

    /// Finalise the blueprint and return a PyDwelling ready for simulation.
    /// Consumes the blueprint; calling build() a second time will error.
    pub fn build(&mut self, py: Python<'_>) -> PyResult<PyDwelling> {
        let builder = self
            .builder
            .take()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        let blueprint = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            construct_detached(py, move || builder.freeze())
        }))
        .map_err(|_| PyValueError::new_err("DwellingBlueprint::build() panicked"))?
        .map_err(|err| self.map_blueprint_error(err))?;
        let dwelling = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            construct_detached(py, {
                let blueprint = Arc::clone(&blueprint);
                move || blueprint.build()
            })
        }))
        .map_err(|_| PyValueError::new_err("DwellingBlueprint::build() panicked"))?
        .map_err(|err| self.map_blueprint_error(err))?;
        // The Python-side config's settings are read back from the frozen
        // blueprint, the single source of truth: a `set_natural_ventilation`
        // mutation (or any other settings change) reaches the built
        // dwelling's config, and so its replay export and pickle, without a
        // second copy to keep in sync.
        let mut config = self.config.clone();
        config.settings = blueprint.settings().clone();
        Ok(PyDwelling::from_blueprint_build(
            dwelling,
            config,
            blueprint,
            Arc::clone(&self.custom_equipment_errors),
        ))
    }

    /// Run the assembly alone and read the resolved model back as a dict:
    /// every construction-time check `build` runs, with no warm-up and no
    /// step. The dict is the same read-back `Dwelling.resolved_model()`
    /// returns, including each equipment's live DER metadata
    /// (`inverter_capacity_va` and `der_1547`) and the built solver's
    /// effective ``physics`` profile and interior-exchange models. The
    /// blueprint is not consumed: the builder is cloned, the frozen blueprint
    /// the clone freezes is validated and dropped.
    pub fn validate(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let blueprint = self.frozen_for_readback(py, "validate")?;
        let model = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            construct_detached(py, move || blueprint.validate())
        }))
        .map_err(|_| PyValueError::new_err("DwellingBlueprint::validate() panicked"))?
        .map_err(|err| self.map_blueprint_error(err))?;
        resolved_model_to_py(py, &model)
    }

    /// Run the assembly alone and return the output variable catalogue:
    /// the equipment and the auto-registered actors, with no warm-up and
    /// no step. Equals the built dwelling's `catalogue()`; variables of
    /// actors a caller registers after build are not in it.
    pub fn catalogue(&self, py: Python<'_>) -> PyResult<crate::py_catalogue::PyCatalogue> {
        let blueprint = self.frozen_for_readback(py, "catalogue")?;
        let catalogue = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            construct_detached(py, move || blueprint.catalogue())
        }))
        .map_err(|_| PyValueError::new_err("DwellingBlueprint::catalogue() panicked"))?
        .map_err(|err| self.map_blueprint_error(err))?;
        Ok(crate::py_catalogue::PyCatalogue { inner: catalogue })
    }
}

impl PyDwellingBlueprint {
    /// Maps an assembly error to a Python exception, re-raising the exact
    /// exception a custom-equipment factory or hook raised when one did.
    fn map_blueprint_error(&self, err: hares_types::HaresError) -> PyErr {
        if let Some(original) = crate::py_bridge::take_py_error(&self.custom_equipment_errors) {
            return original;
        }
        to_py_err(err)
    }

    /// The frozen blueprint the read-only calls run on: the builder
    /// cloned and frozen (the builder itself is untouched, so `build()`
    /// still works after a `validate()` or `catalogue()`).
    fn frozen_for_readback(
        &self,
        py: Python<'_>,
        context: &str,
    ) -> PyResult<std::sync::Arc<hares_core::DwellingBlueprint>> {
        let builder = self
            .builder
            .as_ref()
            .ok_or_else(|| PyValueError::new_err("DwellingBlueprint has already been built"))?;
        let message = format!("DwellingBlueprint::{context}() panicked");
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            construct_detached(py, move || builder.clone().freeze())
        }))
        .map_err(|_| PyValueError::new_err(message))?
        .map_err(to_py_err)
    }
}

/// The shared-parse assembly every Python-facing dwelling constructor
/// runs in its detached section: handles used as is, sources parsed
/// there, the schedule generated from the defaults handle's profiles when
/// the schedule argument is absent, and the effective climate zone
/// resolved once from the HPXML building and the weather header.
pub(crate) fn builder_inputs(
    inputs: &crate::py_config::ConstructorInputs,
) -> Result<hares_input::ParsedInputs, hares_types::HaresError> {
    let defaults_handle: Arc<ParsedDefaults> = match &inputs.defaults {
        DefaultsArg::Parsed(handle) => Arc::clone(handle),
        DefaultsArg::Source(source) => Arc::new(ParsedDefaults::parse(source)?),
    };
    let weather_handle: Arc<ParsedWeather> = match &inputs.weather {
        WeatherArg::Parsed(handle) => Arc::clone(handle),
        WeatherArg::Source(source) => Arc::new(ParsedWeather::parse(source)?),
    };
    let hpxml_handle: Arc<ParsedHpxml> = match &inputs.hpxml {
        HpxmlArg::Parsed(handle) => Arc::clone(handle),
        HpxmlArg::Source(source) => Arc::new(ParsedHpxml::parse(source)?),
    };
    let schedule_handle: Option<Arc<ParsedSchedule>> = match &inputs.schedule {
        Some(ScheduleArg::Parsed(handle)) => Some(Arc::clone(handle)),
        Some(ScheduleArg::Source(source)) => Some(Arc::new(ParsedSchedule::parse(
            source,
            Some(weather_handle.meta()),
        )?)),
        None => None,
    };
    let mut parsed = hares_input::ParsedInputs::from_handles(
        hpxml_handle,
        schedule_handle,
        weather_handle,
        defaults_handle,
        inputs.generation,
    )?;
    if let Some(source) = &inputs.zone_manifest {
        let manifest = hares_input::parse_zone_manifest(source, "the zone manifest")?;
        parsed = parsed.with_zone_manifest(&manifest)?;
    }
    // The HPXML and schedule handles re-read their sources for the record
    // digests, so records are computed only when those are sources (a
    // handle there may outlive its file). The weather handle carries the
    // parse's own in-memory record, and the defaults handle its read log
    // and profiles bytes, so both record whether passed as a source or a
    // handle; the weather source stays in the gate so the recorded set is
    // unchanged.
    let sources_recordable = matches!(inputs.hpxml, crate::py_inputs::HpxmlArg::Source(_))
        && matches!(inputs.weather, crate::py_inputs::WeatherArg::Source(_))
        && inputs
            .schedule
            .as_ref()
            .is_none_or(|schedule| matches!(schedule, ScheduleArg::Source(_)));
    if sources_recordable {
        parsed.compute_records()?;
    }
    Ok(parsed)
}

/// A read-only reference to the frozen blueprint a dwelling was built
/// from: the parsed-input handles it shares.
#[pyclass(name = "DwellingBlueprintRef")]
#[doc = "The frozen blueprint a dwelling was built from."]
pub struct PyDwellingBlueprintRef {
    pub(crate) inner: Arc<DwellingBlueprint>,
}

#[pymethods]
impl PyDwellingBlueprintRef {
    /// The blueprint's parsed-input handles, shared: the same `Arc`s every
    /// build of the blueprint holds.
    pub fn parsed_inputs(&self) -> ParsedInputsRef {
        ParsedInputsRef {
            hpxml: Arc::clone(&self.inner.inputs().hpxml),
            weather: Arc::clone(&self.inner.inputs().weather),
            schedule: Arc::clone(&self.inner.inputs().schedule),
            defaults: Arc::clone(&self.inner.inputs().defaults),
        }
    }

    /// The frozen blueprint's composition-resolved stage table of the named DX
    /// equipment, or `None` when no matching DX equipment exists.
    pub fn hvac_stage_table(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        match self.inner.hvac_stage_table(name) {
            Some(table) => hvac_stage_table_to_py(py, &table),
            None => Ok(py.None()),
        }
    }

    /// The frozen blueprint's composition-resolved multi-head stage summary of
    /// the named `Multi Head Mini Split`, or `None` for any other class.
    pub fn multi_head_stage_table(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        match self.inner.multi_head_stage_table(name) {
            Some(table) => multi_head_stage_table_to_py(py, &table),
            None => Ok(py.None()),
        }
    }
}

/// The parsed-input handles' read surface.
#[pyclass(frozen, name = "ParsedInputs")]
#[doc = "The parsed-input handles one blueprint is built from."]
pub struct ParsedInputsRef {
    hpxml: Arc<ParsedHpxml>,
    weather: Arc<ParsedWeather>,
    schedule: Arc<ParsedSchedule>,
    defaults: Arc<ParsedDefaults>,
}

#[pymethods]
impl ParsedInputsRef {
    /// The shared HPXML handle.
    #[getter]
    pub fn hpxml(&self) -> PyParsedHpxml {
        PyParsedHpxml {
            inner: Arc::clone(&self.hpxml),
        }
    }

    /// The shared weather handle.
    #[getter]
    pub fn weather(&self) -> PyParsedWeather {
        PyParsedWeather {
            inner: Arc::clone(&self.weather),
        }
    }

    /// The shared schedule handle.
    #[getter]
    pub fn schedule(&self) -> PyParsedSchedule {
        PyParsedSchedule {
            inner: Arc::clone(&self.schedule),
        }
    }

    /// The shared defaults handle.
    #[getter]
    pub fn defaults(&self) -> PyParsedDefaults {
        PyParsedDefaults {
            inner: Arc::clone(&self.defaults),
        }
    }
}

/// The `schedule` argument that may be absent entirely: `None` means no
/// schedule argument, `Some(arg)` the path/handle resolution.
pub(crate) fn schedule_arg_maybe(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<ScheduleArg>> {
    match obj {
        None => Ok(None),
        Some(obj) => schedule_arg(obj),
    }
}
