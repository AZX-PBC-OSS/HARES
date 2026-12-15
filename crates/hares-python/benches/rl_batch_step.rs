//! The RL batch-step boundary benchmark: legacy `batch_step` against the
//! precompiled `ActionPlan` + `batch_step_with_plan` at the RL workload's
//! environment counts (16, 64, 256), with and without the per-step dict.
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
use std::path::PathBuf;
use std::time::{Duration, Instant};

use _hares::bench_api::{
    PyActionPlan, PyDwelling, PyObservationPlan, PyParsedWeather, PySimulationConfig, PyWarmupArg,
    WholeSeconds, batch_step_py, batch_step_with_plan_py,
};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use numpy::{PyArray1, PyArray2, PyArrayMethods};
use pyo3::prelude::*;
use pyo3::types::PyString;

const ENV_COUNTS: [usize; 3] = [16, 64, 256];
const OBS_FIELDS: [&str; 1] = ["total_power_w"];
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

criterion_group!(benches, bench_rl_batch_step);
criterion_main!(benches);
