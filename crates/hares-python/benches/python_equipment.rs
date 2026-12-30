//! The Python custom-equipment step benchmark: the per-step cost of a
//! dwelling carrying a Python `CustomEquipment` against the same dwelling
//! without one, single and batched.
//!
//! Both fleets are real initialized `Dwelling`s driven in-process through
//! the crate's `bench_api` facade: the extension's own entrypoints over real
//! inputs and real observation buffers, not a mock. The Python equipment is
//! a real `CustomEquipment` subclass defined against the linked extension's
//! classes, so every measured Python step crosses the same GIL boundary the
//! production path does.
//!
//! Each measured call steps every environment once, advancing the episode.
//! Every dwelling shares one parsed-weather handle, so the forcing table is
//! built once. Criterion's `iter_custom` decides how many steps fill the
//! measurement target, which can exceed the run's horizon, so the benchmark
//! restores the fleet every [`RESTORE_INTERVAL`] steps outside the measured
//! interval: the run never reaches its end whatever the host's speed, and
//! the restore cost never lands in the measured time.

use std::collections::HashMap;
use std::ffi::CString;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use _hares::bench_api::{
    PyDwelling, PyObservationPlan, PyParsedWeather, PySimulationConfig, PyWarmupArg, WholeSeconds,
    batch_step_py, register_hares_module,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use numpy::PyArray2;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule, PyString};

const ENV_COUNTS: [usize; 2] = [16, 64];
const OBS_FIELDS: [&str; 1] = ["total_power_w"];
/// The run horizon in minute steps. It bounds how far a sample advances
/// between restores, so it must exceed [`RESTORE_INTERVAL`]; it never
/// affects the per-step cost, only the end check and the shared forcing
/// table's size.
const EPISODE_SECONDS: i64 = 60_000 * 60;
const TIME_RES_SECONDS: i64 = 60;
/// The steps run between restores inside one measured call. Criterion's
/// `iter_custom` may ask for more iterations than the run horizon, so the
/// benchmark restores every interval, outside the measured time; the
/// interval keeps the per-iteration measurement overhead negligible.
const RESTORE_INTERVAL: u64 = 50_000;

/// The Python equipment the benchmark steps: a 250 W resistive heater that
/// writes an electrical and a thermal port and publishes one telemetry
/// channel, the smallest model that exercises the whole Python hook surface
/// (`descriptor`, `ports`, `init`, `step`, telemetry publication).
const PYTHON_EQUIPMENT_SOURCE: &str = "\
class BenchHeater(CustomEquipment):
    def descriptor(self):
        return EquipmentDescriptor(
            name=\"PyBenchHeater\",
            end_use=EndUse.OTHER,
            equipment_type=\"PyBenchHeater\",
            fuel_type=FuelType.Electric,
            core_capabilities=CoreCapabilities.ELECTRIC,
            telemetry_fields=[TelemetryField(\"power\", \"W\", \"power\")],
        )

    def ports(self):
        return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

    def init(self, context):
        return CoreOutput(electric_w=0.0, electric_convention=\"consumption\")

    def step(self, env, dt_s, ports):
        ports.add_electrical(active_power_w=250.0)
        ports.add_thermal(zone=1, sensible_w=250.0, category=ThermalCategory.InternalGain)
        self.set_output(\"power\", 250.0)
        return CoreOutput(electric_w=250.0, electric_convention=\"consumption\")
";

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// The Python `BenchHeater` class, defined against the linked extension's
/// classes so its instances are the same `CustomEquipment` type the
/// extension registers.
fn python_equipment_class(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    let module = PyModule::new(py, "hares_python_equipment_bench")?;
    register_hares_module(&module)?;
    let globals = PyDict::new(py);
    for name in [
        "CustomEquipment",
        "CoreOutput",
        "EndUse",
        "CoreCapabilities",
        "EquipmentDescriptor",
        "PortDeclaration",
        "TelemetryField",
        "ThermalCategory",
        "FuelType",
    ] {
        globals.set_item(name, module.getattr(name)?)?;
    }
    let source = CString::new(PYTHON_EQUIPMENT_SOURCE).expect("the source has no interior NUL");
    py.run(source.as_c_str(), Some(&globals), None)?;
    Ok(globals
        .get_item("BenchHeater")?
        .expect("the source defines the class"))
}

/// Builds one initialized dwelling from the committed BEopt inputs, adding
/// one fresh Python equipment instance when a class is given.
fn build_dwelling(
    py: Python<'_>,
    weather: &Bound<'_, PyAny>,
    equipment_class: Option<&Bound<'_, PyAny>>,
) -> PyResult<Py<PyDwelling>> {
    let hpxml = repo_path("tests/fixtures/hpxml/ochre_samples/base.xml");
    let schedule = repo_path("data/examples/BEopt_example_schedule.csv");
    let defaults = repo_path("python/hares/defaults");
    let hpxml = PyString::new(py, hpxml.to_str().expect("the HPXML path is UTF-8"));
    let schedule = PyString::new(py, schedule.to_str().expect("the schedule path is UTF-8"));
    let defaults = PyString::new(py, defaults.to_str().expect("the defaults path is UTF-8"));

    let config = PySimulationConfig::new(
        "2019-01-01T00:00:00",
        WholeSeconds(EPISODE_SECONDS),
        WholeSeconds(TIME_RES_SECONDS),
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
        hares_input::PhysicsProfile::DEFAULT_LABEL,
        None,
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

fn snapshot(py: Python<'_>, dwelling: &Py<PyDwelling>) -> Vec<u8> {
    dwelling
        .bind(py)
        .borrow()
        .snapshot_state(py)
        .expect("the initialized snapshot saves")
        .as_bytes()
        .to_vec()
}

fn restore(py: Python<'_>, dwelling: &Py<PyDwelling>, snapshot: &[u8]) {
    dwelling
        .bind(py)
        .borrow_mut()
        .restore_state(snapshot, None)
        .expect("the initialized snapshot restores");
}

/// Runs `iters` iterations, restoring every [`RESTORE_INTERVAL`] steps
/// outside the measured interval, and returns the total time spent inside
/// the measured intervals.
fn measure_steps(iters: u64, mut restore: impl FnMut(), mut step: impl FnMut()) -> Duration {
    let mut measured = Duration::ZERO;
    let mut remaining = iters;
    while remaining > 0 {
        let batch = remaining.min(RESTORE_INTERVAL);
        restore();
        let start = Instant::now();
        for _ in 0..batch {
            step();
        }
        measured += start.elapsed();
        remaining -= batch;
    }
    measured
}

/// One n-environment fleet: the initialized dwellings, their frozen
/// observation plans, the observation buffer the entrypoint fills, and each
/// dwelling's initialized snapshot.
struct BatchFleet {
    dwellings: Vec<Py<PyDwelling>>,
    plans: Vec<Py<PyObservationPlan>>,
    snapshots: Vec<Vec<u8>>,
    obs: Py<PyAny>,
}

impl BatchFleet {
    fn new(
        py: Python<'_>,
        weather: &Bound<'_, PyAny>,
        equipment_class: Option<&Bound<'_, PyAny>>,
        n_envs: usize,
    ) -> PyResult<Self> {
        let fields: Vec<String> = OBS_FIELDS
            .iter()
            .map(|field| (*field).to_string())
            .collect();
        let mut dwellings = Vec::with_capacity(n_envs);
        let mut plans = Vec::with_capacity(n_envs);
        let mut snapshots = Vec::with_capacity(n_envs);
        for _ in 0..n_envs {
            let dwelling = build_dwelling(py, weather, equipment_class)?;
            let plan = dwelling
                .bind(py)
                .borrow()
                .observation_plan(fields.clone())?;
            let snapshot = snapshot(py, &dwelling);
            plans.push(Py::new(py, plan)?);
            snapshots.push(snapshot);
            dwellings.push(dwelling);
        }
        let obs = PyArray2::<f64>::zeros(py, (n_envs, OBS_FIELDS.len()), false)
            .into_any()
            .unbind();
        Ok(Self {
            dwellings,
            plans,
            snapshots,
            obs,
        })
    }

    /// Returns every dwelling to its initialized snapshot. Takes `&self`:
    /// the mutable state lives behind each dwelling handle, so the restore
    /// closure and the step closure can share one fleet.
    fn restore(&self, py: Python<'_>) {
        for (dwelling, snapshot) in self.dwellings.iter().zip(&self.snapshots) {
            restore(py, dwelling, snapshot);
        }
    }

    fn handles(&self, py: Python<'_>) -> Vec<Py<PyDwelling>> {
        self.dwellings
            .iter()
            .map(|dwelling| dwelling.clone_ref(py))
            .collect()
    }

    fn plans(&self, py: Python<'_>) -> Vec<Py<PyObservationPlan>> {
        self.plans.iter().map(|plan| plan.clone_ref(py)).collect()
    }

    /// Steps every dwelling once with no actions: the measured call.
    fn step(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
        batch_step_py(
            py,
            self.handles(py),
            None,
            self.plans(py),
            Vec::new(),
            HashMap::new(),
            Vec::new(),
            self.obs.bind(py),
            false,
        )
        .expect("the checked batch step runs")
    }
}

/// Refuses a misconfigured fleet before it is measured: without this the
/// benchmark would silently time the failure path.
fn assert_stepped_cleanly(py: Python<'_>, rows: &[Py<PyAny>]) {
    for row in rows {
        let terminated: bool = row
            .bind(py)
            .get_item("terminated")
            .and_then(|value| value.extract())
            .unwrap_or(false);
        assert!(
            !terminated,
            "the benchmark fleet must step cleanly, not into the run-end or failure path"
        );
    }
}

fn bench_python_equipment(c: &mut Criterion) {
    Python::attach(|py| {
        let weather_path = repo_path("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
        let weather = py
            .get_type::<PyParsedWeather>()
            .call_method1(
                "from_path",
                (weather_path.to_str().expect("the weather path is UTF-8"),),
            )
            .expect("the shared weather parses");
        let equipment_class =
            python_equipment_class(py).expect("the Python equipment class defines");

        // Single environment: the direct `Dwelling.step()` path.
        let rust = build_dwelling(py, &weather, None).expect("the Rust dwelling builds");
        let python = build_dwelling(py, &weather, Some(&equipment_class))
            .expect("the Python dwelling builds");
        let rust_snapshot = snapshot(py, &rust);
        let python_snapshot = snapshot(py, &python);
        black_box(
            rust.bind(py)
                .borrow_mut()
                .step(py, None)
                .expect("the Rust step runs"),
        );
        black_box(
            python
                .bind(py)
                .borrow_mut()
                .step(py, None)
                .expect("the Python step runs"),
        );

        let mut group = c.benchmark_group("python_equipment_step_single");
        group.sample_size(10);
        group.warm_up_time(Duration::from_secs(2));
        group.measurement_time(Duration::from_secs(5));
        for (label, dwelling, snapshot) in [
            ("rust", &rust, &rust_snapshot),
            ("python", &python, &python_snapshot),
        ] {
            group.bench_function(BenchmarkId::new("step", label), |b| {
                b.iter_custom(|iters| {
                    measure_steps(
                        iters,
                        || restore(py, dwelling, snapshot),
                        || {
                            let step = dwelling
                                .bind(py)
                                .borrow_mut()
                                .step(py, None)
                                .expect("the single dwelling steps");
                            black_box(step);
                        },
                    )
                });
            });
        }
        group.finish();

        // Batched: the extension's own batch entrypoint, no actions.
        for &n_envs in &ENV_COUNTS {
            let rust_fleet =
                BatchFleet::new(py, &weather, None, n_envs).expect("the Rust fleet builds");
            let python_fleet = BatchFleet::new(py, &weather, Some(&equipment_class), n_envs)
                .expect("the Python fleet builds");
            assert_stepped_cleanly(py, &rust_fleet.step(py));
            assert_stepped_cleanly(py, &python_fleet.step(py));

            let mut group = c.benchmark_group("python_equipment_step_batch");
            group.sample_size(10);
            group.warm_up_time(Duration::from_secs(2));
            group.measurement_time(Duration::from_secs(5));
            group.throughput(Throughput::Elements(n_envs as u64));

            for (label, fleet) in [("rust", &rust_fleet), ("python", &python_fleet)] {
                group.bench_function(
                    BenchmarkId::new("step", format!("{n_envs}envs_{label}")),
                    |b| {
                        b.iter_custom(|iters| {
                            measure_steps(
                                iters,
                                || fleet.restore(py),
                                || {
                                    let rows = fleet.step(py);
                                    black_box(rows);
                                },
                            )
                        });
                    },
                );
            }
            group.finish();
        }
    });
}

criterion_group!(benches, bench_python_equipment);
criterion_main!(benches);
