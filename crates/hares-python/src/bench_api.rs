//! The in-process benchmark entry points and the dwelling fixtures the
//! Python extension's compile-only benchmarks build.
//!
//! The extension's Rust types stay private to this crate, and a bench target
//! is a separate crate, so a bench reaches the same `pub fn`s the extension
//! registers through this `doc(hidden)` facade rather than an installed
//! extension module (whose build interpreter need not match the one the
//! bench links). The fixtures live here beside those entry points so the
//! suite can construct the same dwellings and fleets the benches measure.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use hares_input::PhysicsProfile;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

pub use crate::py_action_plan::PyActionPlan;
pub use crate::py_config::PySimulationConfig;
use crate::py_config::{PyWarmupArg, WholeSeconds};
pub use crate::py_dwelling::PyDwelling;
pub use crate::py_fleet::{PyFleetObservationPlan, PySteppableFleet};
pub use crate::py_gym::{PyObservationPlan, batch_step_py, batch_step_with_plan_py};
pub use crate::py_inputs::PyParsedWeather;

/// Registers the extension's classes into `module`, so a benchmark can
/// define a Python `CustomEquipment` subclass against the same classes
/// the linked extension registers instead of an installed copy.
pub fn register_hares_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
    crate::_hares(module)
}

/// The start instant every Python benchmark fixture uses.
const BENCH_START_TIME: &str = "2019-01-01T00:00:00";
/// The Python custom-equipment bench's run horizon: long enough that
/// Criterion's `iter_custom` steps never meet the run's end between
/// restores.
const PYTHON_EQUIPMENT_EPISODE_SECONDS: i64 = 60_000 * 60;
const PYTHON_EQUIPMENT_TIME_RES_SECONDS: i64 = 60;
/// The RL batch-step bench's measured episode and timestep.
const RL_BATCH_STEP_EPISODE_SECONDS: i64 = 20_000 * 60;
const RL_BATCH_STEP_TIME_RES_SECONDS: i64 = 60;
/// The assembled 598-home mixed-roster fleet's episode and timestep.
const MIXED_ROSTER_TIME_RES_SECONDS: i64 = 60;
const MIXED_ROSTER_EPISODE_SECONDS: i64 = 20_000 * MIXED_ROSTER_TIME_RES_SECONDS;

/// The repository-relative path under the crate's manifest directory, the
/// form every Python benchmark fixture resolves its committed inputs from.
pub fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// A committed fixture path as the Python string the constructors take.
fn repo_path_string<'py>(py: Python<'py>, relative: &str) -> Bound<'py, PyString> {
    let path = repo_path(relative);
    PyString::new(
        py,
        path.to_str().expect("the benchmark fixture path is UTF-8"),
    )
}

/// The explicit-profile simulation config every Python benchmark fixture
/// builds: the same defaults as a config built from its span keywords, with
/// its physics profile set by the typed `profile` argument rather than the
/// library default. Every unsuffixed dwelling benchmark ID is the Fast arm,
/// so the fixtures below pass [`PhysicsProfile::Fast`].
pub fn bench_simulation_config(
    profile: PhysicsProfile,
    start_time: &str,
    duration_seconds: i64,
    time_res_seconds: i64,
) -> PyResult<PySimulationConfig> {
    PySimulationConfig::new(
        start_time,
        WholeSeconds(duration_seconds),
        WholeSeconds(time_res_seconds),
        None,
        false,
        false,
        hares_input::DEFAULT_OUTPUT_CHUNK_SIZE,
        None,
        None,
        hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        0,
        None,
        "on",
        None,
        "hpxml",
        None,
        hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        None,
        PyWarmupArg::Absent,
        "hour24",
        "typical",
        None,
        false,
        profile.as_str(),
        None,
    )
}

/// Builds one initialized dwelling for the Python custom-equipment bench,
/// adding one fresh Python equipment instance when a class is given. The
/// fixture runs the explicit Fast profile the unsuffixed bench IDs measure.
pub fn python_equipment_dwelling(
    py: Python<'_>,
    weather: &Bound<'_, PyAny>,
    equipment_class: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyDwelling>> {
    let hpxml = repo_path_string(py, "tests/fixtures/hpxml/ochre_samples/base.xml");
    let schedule = repo_path_string(py, "data/examples/BEopt_example_schedule.csv");
    let defaults = repo_path_string(py, "python/hares/defaults");

    let config = bench_simulation_config(
        PhysicsProfile::Fast,
        BENCH_START_TIME,
        PYTHON_EQUIPMENT_EPISODE_SECONDS,
        PYTHON_EQUIPMENT_TIME_RES_SECONDS,
    )?;
    let mut dwelling = PyDwelling::from_hpxml(
        &py.get_type::<PyDwelling>(),
        hpxml.as_any(),
        Some(schedule.as_any()),
        weather,
        config,
        0,
        Some(defaults.as_any()),
        None,
        None,
        None,
        None,
        None,
    )?;
    dwelling.initialize()?;
    if let Some(class) = equipment_class {
        let instance = class.call0()?;
        dwelling.add_custom_equipment(&instance)?;
    }
    Py::new(py, dwelling)
}

/// Builds one initialized dwelling for the RL batch-step bench. The fixture
/// runs the explicit Fast profile the unsuffixed bench IDs measure.
pub fn rl_batch_step_dwelling(
    py: Python<'_>,
    weather: &Bound<'_, PyAny>,
) -> PyResult<Py<PyDwelling>> {
    let hpxml = repo_path_string(py, "tests/fixtures/hpxml/ochre_samples/base.xml");
    let schedule = repo_path_string(py, "data/examples/BEopt_example_schedule.csv");
    let defaults = repo_path_string(py, "python/hares/defaults");

    let config = bench_simulation_config(
        PhysicsProfile::Fast,
        BENCH_START_TIME,
        RL_BATCH_STEP_EPISODE_SECONDS,
        RL_BATCH_STEP_TIME_RES_SECONDS,
    )?;
    let mut dwelling = PyDwelling::from_hpxml(
        &py.get_type::<PyDwelling>(),
        hpxml.as_any(),
        Some(schedule.as_any()),
        weather,
        config,
        0,
        Some(defaults.as_any()),
        None,
        None,
        None,
        None,
        None,
    )?;
    dwelling.initialize()?;
    Py::new(py, dwelling)
}

/// Builds the mixed-roster steppable fleet the RL batch-step bench steps:
/// alternating plain and PV+battery HPXML homes share one weather file and
/// schedule, with the battery's manual BMS mode overridden per battery home.
/// The fleet runs the explicit Fast profile the unsuffixed bench IDs measure.
pub fn mixed_roster_fleet(
    py: Python<'_>,
    n_homes: usize,
    weather: &Bound<'_, PyAny>,
) -> PyResult<PySteppableFleet> {
    mixed_roster_fleet_with_profile(py, n_homes, weather, PhysicsProfile::Fast)
}

/// The mixed-roster fixture at an explicit profile, used to construct a
/// matching cross-profile restore reference in the construction suite.
pub fn mixed_roster_fleet_with_profile(
    py: Python<'_>,
    n_homes: usize,
    weather: &Bound<'_, PyAny>,
    profile: PhysicsProfile,
) -> PyResult<PySteppableFleet> {
    let base = repo_path_string(py, "tests/fixtures/hpxml/ochre_samples/base.xml");
    let battery = repo_path_string(py, "data/examples/pv_battery_example.xml");
    let schedule = repo_path_string(py, "data/examples/BEopt_example_schedule.csv");
    let defaults = repo_path_string(py, "python/hares/defaults");
    let battery_mode = PyDict::new(py);
    battery_mode.set_item("bms_mode", "Manual")?;
    let battery_override = PyDict::new(py);
    battery_override.set_item("Battery", &battery_mode)?;
    let hpxml_paths = PyList::empty(py);
    let overrides = PyList::empty(py);
    for index in 0..n_homes {
        if index % 2 == 0 {
            hpxml_paths.append(&base)?;
            overrides.append(py.None())?;
        } else {
            hpxml_paths.append(&battery)?;
            overrides.append(&battery_override)?;
        }
    }
    let n_threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let n_threads = isize::try_from(n_threads).expect("the host core count fits in isize");
    let config = bench_simulation_config(
        profile,
        BENCH_START_TIME,
        MIXED_ROSTER_EPISODE_SECONDS,
        MIXED_ROSTER_TIME_RES_SECONDS,
    )?;
    PySteppableFleet::from_hpxml_batch(
        &py.get_type::<PySteppableFleet>(),
        hpxml_paths.as_any(),
        weather,
        None,
        None,
        None,
        Some(config),
        true,
        n_threads,
        Some(schedule.as_any()),
        Some(defaults.as_any()),
        None,
        Some(overrides.as_any()),
        None,
        None,
        0,
    )
}
