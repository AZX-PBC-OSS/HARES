//! The RL batch-step boundary benchmark: legacy `batch_step` against the
//! precompiled `ActionPlan` + `batch_step_with_plan` at the RL workload's
//! environment counts (16, 64, 256), with and without the per-step dict,
//! plus the assembled 598-home mixed-roster `SteppableFleet` batch step
//! comparing the engine-only path with the Python buffer path.
//!
//! Both entrypoints are the extension's own `pub fn`s, driven in-process
//! through the crate's `bench_api` facade: the entrypoints' Rust bodies over
//! real initialized `Dwelling`s and real float64 buffers, not a mock. The two
//! arms of one configuration run back-to-back in the same Criterion
//! invocation (the group runs adjacent arms per configuration), so a sitting's
//! drift lands on both sides of its own pair instead of charging one side.
//!
//! Each measured call steps every environment once, advancing the episode.
//! Every dwelling shares one parsed-weather handle, so the forcing table is
//! built once, and each Criterion sample restores the fleet from its
//! initialized snapshot outside the timed region: the fleet never reaches
//! the run-end failure path, whatever the host's speed, without paying a
//! restore per measured call.

use std::collections::HashMap;
use std::hint::black_box;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use _hares::bench_api::{
    PyActionPlan, PyDwelling, PyFleetObservationPlan, PyObservationPlan, PyParsedWeather,
    PySimulationConfig, PySteppableFleet, PyWarmupArg, WholeSeconds, batch_step_py,
    batch_step_with_plan_py,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use numpy::{PyArray1, PyArray2, PyArrayMethods};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyBytes, PyDict, PyList, PyString, PyTuple};

/// The release benchmark reports the calling thread's steady-state
/// allocations per step on both arms, so the bench binary installs the
/// workspace's shared per-thread counting allocator.
#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

const ENV_COUNTS: [usize; 3] = [16, 64, 256];
const OBS_FIELDS: [&str; 1] = ["total_power_w"];
const MIXED_FLEET_HOMES: usize = 598;
const MIXED_TIME_RES_SECONDS: i64 = 60;
const MIXED_EPISODE_SECONDS: i64 = 20_000 * MIXED_TIME_RES_SECONDS;
const MIXED_METER_FIELDS: [&str; 4] = [
    "total_power_w",
    "reactive_power_var",
    "gas_power_w",
    "clock_step",
];
const MIXED_DIAGNOSTIC_FIELDS: [&str; 5] = [
    "battery_soc",
    "equipment_power[Battery]",
    "end_use_electric_w[pv]",
    "zone_temp[Indoor]",
    "equipment_power[Gas Furnace]",
];
const ACTION_VALUE: f64 = 21.0;
const ACTION_BOUNDS: (f64, f64) = (-50.0, 80.0);
/// The measured episode: 20,000 minute steps. A Criterion sample restores
/// the fleet before its timed run and targets half a second, so the episode
/// is far past any single sample's iteration count on any host.
const EPISODE_SECONDS: i64 = 20_000 * 60;
const TIME_RES_SECONDS: i64 = 60;

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// One n-environment fleet: the initialized dwellings, their frozen
/// observation plans, the float64 action matrix and observation buffer the
/// entrypoints read and fill, and each dwelling's initialized snapshot.
struct BatchFleet {
    dwellings: Vec<Py<PyDwelling>>,
    plans: Vec<Py<PyObservationPlan>>,
    snapshots: Vec<Vec<u8>>,
    actions: Py<PyAny>,
    obs: Py<PyAny>,
}

impl BatchFleet {
    fn new(py: Python<'_>, n_envs: usize, weather: &Bound<'_, PyAny>) -> PyResult<Self> {
        let hpxml = repo_path("tests/fixtures/hpxml/ochre_samples/base.xml");
        let schedule = repo_path("data/examples/BEopt_example_schedule.csv");
        let defaults = repo_path("python/hares/defaults");
        let hpxml = PyString::new(py, hpxml.to_str().expect("the HPXML path is UTF-8"));
        let schedule = PyString::new(py, schedule.to_str().expect("the schedule path is UTF-8"));
        let defaults = PyString::new(py, defaults.to_str().expect("the defaults path is UTF-8"));
        let fields: Vec<String> = OBS_FIELDS
            .iter()
            .map(|field| (*field).to_string())
            .collect();

        let mut dwellings = Vec::with_capacity(n_envs);
        let mut plans = Vec::with_capacity(n_envs);
        let mut snapshots = Vec::with_capacity(n_envs);
        for _ in 0..n_envs {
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
            let dwelling = Py::new(py, dwelling)?;
            let plan = dwelling
                .bind(py)
                .borrow()
                .observation_plan(fields.clone())?;
            let snapshot = dwelling.bind(py).borrow().snapshot_state(py)?;
            dwellings.push(dwelling);
            plans.push(Py::new(py, plan)?);
            snapshots.push(snapshot.as_bytes().to_vec());
        }

        let flat = vec![ACTION_VALUE; n_envs];
        let actions = PyArray1::<f64>::from_slice(py, &flat)
            .reshape([n_envs, 1])
            .expect("the action matrix is rectangular")
            .into_any()
            .unbind();
        let obs = PyArray2::<f64>::zeros(py, (n_envs, OBS_FIELDS.len()), false)
            .into_any()
            .unbind();

        Ok(Self {
            dwellings,
            plans,
            snapshots,
            actions,
            obs,
        })
    }

    /// Returns every dwelling to its initialized snapshot. Called outside a
    /// sample's timed region, so the fleet never reaches the run-end failure
    /// path no matter how many steps the sample runs.
    fn restore(&mut self, py: Python<'_>) {
        for (dwelling, snapshot) in self.dwellings.iter().zip(&self.snapshots) {
            dwelling
                .bind(py)
                .borrow_mut()
                .restore_state(snapshot, None)
                .expect("the initialized snapshot restores");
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
}

fn bench_rl_batch_step(c: &mut Criterion) {
    Python::attach(|py| {
        let weather_path = repo_path("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
        let weather = py
            .get_type::<PyParsedWeather>()
            .call_method1(
                "from_path",
                (weather_path.to_str().expect("the weather path is UTF-8"),),
            )
            .expect("the shared weather parses");

        let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
        let signal_types =
            HashMap::from([("Gas Furnace".to_string(), "ThermalSetpoint".to_string())]);
        let bounds = vec![ACTION_BOUNDS];
        let plan = Py::new(
            py,
            PyActionPlan::new(layout.clone(), signal_types.clone(), bounds.clone())
                .expect("the action plan compiles"),
        )
        .expect("the plan wraps");

        for &n_envs in &ENV_COUNTS {
            let mut fleet = BatchFleet::new(py, n_envs, &weather).expect("the fleet builds");
            // One checked step refuses a misconfigured fleet (an
            // uninitialized dwelling, a rejected action): without it the
            // benchmark would silently measure the failure path.
            let legacy_rows = batch_step_py(
                py,
                fleet.handles(py),
                Some(fleet.actions.bind(py)),
                fleet.plans(py),
                layout.clone(),
                signal_types.clone(),
                bounds.clone(),
                fleet.obs.bind(py),
                false,
            )
            .expect("the checked legacy batch step runs");
            let planned_rows = batch_step_with_plan_py(
                py,
                fleet.handles(py),
                Some(fleet.actions.bind(py)),
                fleet.plans(py),
                plan.bind(py).borrow(),
                fleet.obs.bind(py),
                false,
            )
            .expect("the checked planned batch step runs");
            for row in legacy_rows.iter().chain(&planned_rows) {
                let terminated: bool = row
                    .bind(py)
                    .get_item("terminated")
                    .and_then(|value| value.extract())
                    .unwrap_or(false);
                assert!(
                    !terminated,
                    "the benchmark fleet must step cleanly, not into the run-end or \
                     failure path"
                );
            }
            let mut group = c.benchmark_group("rl_batch_step");
            group.sample_size(10);
            group.warm_up_time(Duration::from_secs(2));
            group.measurement_time(Duration::from_secs(5));
            group.throughput(Throughput::Elements(n_envs as u64));

            for include_step_dict in [false, true] {
                let label = format!("{n_envs}envs_dict{include_step_dict}");

                group.bench_function(BenchmarkId::new("legacy", &label), |b| {
                    b.iter_custom(|iters| {
                        fleet.restore(py);
                        let start = Instant::now();
                        for _ in 0..iters {
                            let rows = batch_step_py(
                                py,
                                fleet.handles(py),
                                Some(fleet.actions.bind(py)),
                                fleet.plans(py),
                                layout.clone(),
                                signal_types.clone(),
                                bounds.clone(),
                                fleet.obs.bind(py),
                                include_step_dict,
                            )
                            .expect("the legacy batch step runs");
                            black_box(rows);
                        }
                        start.elapsed()
                    });
                });

                group.bench_function(BenchmarkId::new("planned", &label), |b| {
                    b.iter_custom(|iters| {
                        fleet.restore(py);
                        let start = Instant::now();
                        for _ in 0..iters {
                            let rows = batch_step_with_plan_py(
                                py,
                                fleet.handles(py),
                                Some(fleet.actions.bind(py)),
                                fleet.plans(py),
                                plan.bind(py).borrow(),
                                fleet.obs.bind(py),
                                include_step_dict,
                            )
                            .expect("the planned batch step runs");
                            black_box(rows);
                        }
                        start.elapsed()
                    });
                });
            }
            group.finish();
        }
    });
}

/// One steppable-fleet benchmark's action columns and per-home rows.
struct SteppableActionSpec {
    layout: Vec<(String, String)>,
    signal_types: HashMap<String, String>,
    bounds: Vec<(f64, f64)>,
    rows: Vec<Vec<f64>>,
}

impl SteppableActionSpec {
    fn setpoint(n_homes: usize) -> Self {
        Self {
            layout: vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())],
            signal_types: HashMap::from([(
                "Gas Furnace".to_string(),
                "ThermalSetpoint".to_string(),
            )]),
            bounds: vec![ACTION_BOUNDS],
            rows: (0..n_homes)
                .map(|index| vec![if index % 2 == 0 { 21.0 } else { 20.0 }])
                .collect(),
        }
    }

    /// The five-column reserved-target matrix: equipment groups, occupancy
    /// multiplier, and the release-enabled operable-window override.
    fn runtime_multipliers(n_homes: usize) -> Self {
        let layout = [
            ("@plug_loads", "multiplier", "UsageMultiplier"),
            ("@appliances", "multiplier", "UsageMultiplier"),
            ("@water_heaters", "multiplier", "UsageMultiplier"),
            ("@occupancy", "occupancy_multiplier", "OccupancyMultiplier"),
            (
                "@natural_ventilation",
                "open_fraction",
                "NaturalVentilationOpenFraction",
            ),
        ];
        let rows = (0..n_homes)
            .map(|index| {
                if index % 2 == 0 {
                    vec![1.25, 0.8, 1.1, 1.5, 0.6]
                } else {
                    vec![0.95, 1.2, 0.9, 0.8, -1.0]
                }
            })
            .collect();
        Self {
            layout: layout
                .iter()
                .map(|(target, field, _)| ((*target).to_string(), (*field).to_string()))
                .collect(),
            signal_types: layout
                .iter()
                .map(|(target, _, signal_type)| ((*target).to_string(), (*signal_type).to_string()))
                .collect(),
            bounds: vec![(0.0, 3.0), (0.0, 3.0), (0.0, 3.0), (0.0, 3.0), (-1.0, 1.0)],
            rows,
        }
    }

    fn columns(&self) -> usize {
        self.layout.len()
    }

    fn flat_actions(&self) -> Vec<f64> {
        self.rows
            .iter()
            .flat_map(|row| row.iter().copied())
            .collect()
    }
}

/// The 598-home mixed-roster fleet benchmark: alternating plain and
/// PV+battery HPXML homes share one weather file and schedule, with per-home
/// action rows and grid voltages filling dual meter and diagnostic output
/// buffers. The Python buffer path runs the extension's `step_into_buffers`;
/// the engine-only path runs the compiled plans over caller-owned slices
/// through the same `step_batch_into` call.
struct SteppableFleetBench {
    fleet: PySteppableFleet,
    meter_plan: Py<PyFleetObservationPlan>,
    diagnostic_plan: Py<PyFleetObservationPlan>,
    outputs: Py<PyList>,
    actions: Py<PyAny>,
    voltages: Py<PyAny>,
    action_plan: Py<PyActionPlan>,
    engine_meter_out: Vec<f64>,
    engine_diagnostic_out: Vec<f64>,
    engine_actions: Vec<f64>,
    engine_voltages: Vec<f64>,
}

impl SteppableFleetBench {
    fn new(
        py: Python<'_>,
        n_homes: usize,
        weather: &Bound<'_, PyAny>,
        spec: SteppableActionSpec,
    ) -> PyResult<Self> {
        let base_path = repo_path("tests/fixtures/hpxml/ochre_samples/base.xml");
        let battery_path = repo_path("data/examples/pv_battery_example.xml");
        let schedule_path = repo_path("data/examples/BEopt_example_schedule.csv");
        let defaults_path = repo_path("python/hares/defaults");
        let base = PyString::new(py, base_path.to_str().expect("the HPXML path is UTF-8"));
        let battery = PyString::new(py, battery_path.to_str().expect("the HPXML path is UTF-8"));
        let schedule = PyString::new(
            py,
            schedule_path.to_str().expect("the schedule path is UTF-8"),
        );
        let defaults = PyString::new(
            py,
            defaults_path.to_str().expect("the defaults path is UTF-8"),
        );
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
        let fleet = PySteppableFleet::from_hpxml_batch(
            &py.get_type::<PySteppableFleet>(),
            hpxml_paths.as_any(),
            weather,
            Some("2019-01-01T00:00:00"),
            Some(WholeSeconds(MIXED_EPISODE_SECONDS)),
            Some(MIXED_TIME_RES_SECONDS as f64),
            None,
            true,
            n_threads,
            Some(schedule.as_any()),
            Some(defaults.as_any()),
            None,
            Some(overrides.as_any()),
        )?;
        let meter_fields = PyList::new(py, MIXED_METER_FIELDS)?;
        let diagnostic_fields = PyList::new(py, MIXED_DIAGNOSTIC_FIELDS)?;
        let meter_plan = Py::new(py, fleet.observation_plan(meter_fields.as_any())?)?;
        let diagnostic_plan = Py::new(py, fleet.observation_plan(diagnostic_fields.as_any())?)?;
        let columns = spec.columns();
        let actions_data = spec.flat_actions();
        let voltages_data: Vec<f64> = (0..n_homes)
            .map(|index| if index % 2 == 0 { 0.98 } else { 1.02 })
            .collect();
        let actions = PyArray1::from_slice(py, &actions_data)
            .reshape([n_homes, columns])?
            .into_any()
            .unbind();
        let voltages = PyArray1::from_slice(py, &voltages_data).into_any().unbind();
        let meter_buffer = PyArray2::<f64>::zeros(py, (n_homes, MIXED_METER_FIELDS.len()), false)
            .into_any()
            .unbind();
        let diagnostic_buffer =
            PyArray2::<f64>::zeros(py, (n_homes, MIXED_DIAGNOSTIC_FIELDS.len()), false)
                .into_any()
                .unbind();
        let meter_pair = PyTuple::new(
            py,
            [
                meter_plan.bind(py).clone().into_any(),
                meter_buffer.bind(py).clone(),
            ],
        )?;
        let diagnostic_pair = PyTuple::new(
            py,
            [
                diagnostic_plan.bind(py).clone().into_any(),
                diagnostic_buffer.bind(py).clone(),
            ],
        )?;
        let outputs = PyList::new(py, [meter_pair, diagnostic_pair])?.unbind();
        let action_plan = Py::new(
            py,
            PyActionPlan::new(spec.layout, spec.signal_types, spec.bounds)?,
        )?;
        Ok(Self {
            fleet,
            meter_plan,
            diagnostic_plan,
            outputs,
            actions,
            voltages,
            action_plan,
            engine_meter_out: vec![0.0; n_homes * MIXED_METER_FIELDS.len()],
            engine_diagnostic_out: vec![0.0; n_homes * MIXED_DIAGNOSTIC_FIELDS.len()],
            engine_actions: actions_data,
            engine_voltages: voltages_data,
        })
    }

    fn python_step(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        let action_plan = self.action_plan.bind(py).borrow();
        self.fleet.step_into_buffers(
            py,
            self.outputs.bind(py).as_any(),
            Some(self.actions.bind(py)),
            Some(action_plan),
            Some(self.voltages.bind(py)),
            None,
        )
    }

    fn engine_step(&mut self, py: Python<'_>) -> PyResult<()> {
        let meter_plan = self.meter_plan.bind(py).borrow();
        let diagnostic_plan = self.diagnostic_plan.bind(py).borrow();
        let action_plan = self.action_plan.bind(py).borrow();
        let meter_ref: &PyFleetObservationPlan = &meter_plan;
        let diagnostic_ref: &PyFleetObservationPlan = &diagnostic_plan;
        let action_ref: &PyActionPlan = &action_plan;
        self.fleet.bench_step_dual_outputs(
            (meter_ref, self.engine_meter_out.as_mut_slice()),
            (diagnostic_ref, self.engine_diagnostic_out.as_mut_slice()),
            Some(self.engine_voltages.as_slice()),
            Some((action_ref, self.engine_actions.as_slice())),
        )
    }

    fn restore(&self, py: Python<'_>, snapshot: &Py<PyBytes>) -> PyResult<()> {
        let state: PyBackedBytes = snapshot.bind(py).extract()?;
        self.fleet.restore_state(py, state, None)
    }

    /// Runs one checked warmup step on each arm, asserting the Python buffer
    /// path returns no `FleetStepError` and the engine-only path reports no
    /// failed home, then captures the `HARESFS` snapshot restored outside
    /// every timed sample.
    fn checked_warmup(&mut self, py: Python<'_>) -> PyResult<Py<PyBytes>> {
        let errors = self.python_step(py)?;
        if !errors.bind(py).is_empty() {
            let detail = errors.bind(py).repr()?.to_string_lossy().into_owned();
            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "the checked python buffer warmup step reported failures: {detail}"
            )));
        }
        drop(errors);
        self.engine_step(py)?;
        let state = self.fleet.snapshot_state(py, None)?;
        assert!(
            state.as_bytes().starts_with(b"HARESFS\0"),
            "the benchmark restores from the fleet's HARESFS frame"
        );
        Ok(state.unbind())
    }

    /// Measures the calling thread's steady-state allocations for one healthy
    /// step on each arm, restoring the snapshot outside each measured call.
    fn measure_allocations(
        &mut self,
        py: Python<'_>,
        snapshot: &Py<PyBytes>,
    ) -> PyResult<(u64, u64)> {
        let read_allocations =
            || thread_allocations().expect("the bench installs the counting allocator");

        self.restore(py, snapshot)?;
        let before = read_allocations();
        let errors = self.python_step(py)?;
        let failure = if errors.bind(py).is_empty() {
            None
        } else {
            Some(errors.bind(py).repr()?.to_string_lossy().into_owned())
        };
        drop(errors);
        let python_allocations = read_allocations().saturating_sub(before);
        if let Some(detail) = failure {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(format!(
                "the python buffer allocation step reported failures: {detail}"
            )));
        }

        self.restore(py, snapshot)?;
        let before = read_allocations();
        self.engine_step(py)?;
        let engine_allocations = read_allocations().saturating_sub(before);
        assert_eq!(
            engine_allocations, 0,
            "the engine-only steady-state step must make zero calling-thread allocations, \
             got {engine_allocations}"
        );

        self.restore(py, snapshot)?;
        Ok((engine_allocations, python_allocations))
    }
}

fn run_steppable_fleet_bench(c: &mut Criterion, group_name: &str, spec: SteppableActionSpec) {
    Python::attach(|py| {
        let weather_path = repo_path("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
        let weather = py
            .get_type::<PyParsedWeather>()
            .call_method1(
                "from_path",
                (weather_path.to_str().expect("the weather path is UTF-8"),),
            )
            .expect("the shared weather parses");

        let mut fleet = SteppableFleetBench::new(py, MIXED_FLEET_HOMES, &weather, spec)
            .expect("the mixed-roster benchmark fleet builds");
        let snapshot = fleet
            .checked_warmup(py)
            .expect("the checked warmup batch step succeeds");
        let (engine_allocations, python_allocations) = fleet
            .measure_allocations(py, &snapshot)
            .expect("the steady-state allocation measurement steps succeed");
        let label = format!("{MIXED_FLEET_HOMES}_mixed_homes");
        eprintln!(
            "{group_name}/{label}: engine_only {engine_allocations} calling-thread \
             allocations/step, python_buffers {python_allocations} calling-thread allocations/step"
        );

        let mut group = c.benchmark_group(group_name);
        group.sample_size(10);
        group.warm_up_time(Duration::from_secs(2));
        group.measurement_time(Duration::from_secs(5));
        group.throughput(Throughput::Elements(MIXED_FLEET_HOMES as u64));

        group.bench_function(BenchmarkId::new("engine_only", &label), |b| {
            b.iter_custom(|iters| {
                fleet
                    .restore(py, &snapshot)
                    .expect("the HARESFS snapshot restores");
                let start = Instant::now();
                for _ in 0..iters {
                    fleet
                        .engine_step(py)
                        .expect("the engine-only batch step succeeds");
                    black_box(&fleet.engine_meter_out);
                    black_box(&fleet.engine_diagnostic_out);
                }
                start.elapsed()
            });
        });

        group.bench_function(BenchmarkId::new("python_buffers", &label), |b| {
            b.iter_custom(|iters| {
                fleet
                    .restore(py, &snapshot)
                    .expect("the HARESFS snapshot restores");
                let start = Instant::now();
                for _ in 0..iters {
                    let errors = fleet
                        .python_step(py)
                        .expect("the python buffer batch step runs");
                    assert!(
                        errors.bind(py).is_empty(),
                        "the python buffer batch step must stay healthy"
                    );
                    black_box(errors);
                }
                start.elapsed()
            });
        });
        group.finish();
    });
}

fn bench_steppable_fleet_step(c: &mut Criterion) {
    run_steppable_fleet_bench(
        c,
        "steppable_fleet_step",
        SteppableActionSpec::setpoint(MIXED_FLEET_HOMES),
    );
}

fn bench_runtime_multipliers(c: &mut Criterion) {
    run_steppable_fleet_bench(
        c,
        "runtime_multipliers",
        SteppableActionSpec::runtime_multipliers(MIXED_FLEET_HOMES),
    );
}

criterion_group!(
    benches,
    bench_rl_batch_step,
    bench_steppable_fleet_step,
    bench_runtime_multipliers
);

criterion_main!(benches);
