//! The Python extension's compile-only benchmark fixtures, constructed and
//! read back by the suite.
//!
//! `cargo bench --no-run` only compiles the Python benches, so a fixture that
//! silently inherits the default Accurate physics profile would fail the
//! unsuffixed Fast benchmark contract without failing any build. These tests
//! build the benches' own fixture dwellings and fleet through the same
//! `bench_api` helpers the bench targets call, then read the resolved profile
//! back from the constructed objects.

use _hares::bench_api::{
    PyDwelling, PyParsedWeather, mixed_roster_fleet, mixed_roster_fleet_with_profile,
    python_equipment_dwelling, repo_path, rl_batch_step_dwelling,
};
use hares_input::PhysicsProfile;
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyDict, PyDictMethods, PyList};

fn parsed_weather(py: Python<'_>) -> Bound<'_, PyAny> {
    let path = repo_path("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
    py.get_type::<PyParsedWeather>()
        .call_method1(
            "from_path",
            (path.to_str().expect("the weather path is UTF-8"),),
        )
        .expect("the shared bench weather parses")
}

/// The effective profile the built dwelling reports, read through the same
/// public resolved-model surface Python callers use.
fn resolved_profile(py: Python<'_>, dwelling: &Py<PyDwelling>) -> String {
    let model = dwelling
        .bind(py)
        .borrow()
        .resolved_model()
        .expect("the bench dwelling resolves its model");
    let model = model
        .bind(py)
        .cast::<PyDict>()
        .expect("the resolved model is a dict");
    let physics = model
        .get_item("physics")
        .expect("the physics lookup succeeds")
        .expect("the resolved model carries physics")
        .cast_into::<PyDict>()
        .expect("the physics read-back is a dict");
    physics
        .get_item("profile")
        .expect("the profile lookup succeeds")
        .expect("the physics read-back carries the profile")
        .extract()
        .expect("the profile is a string")
}

/// The Python custom-equipment bench constructs every dwelling from its
/// unsuffixed Fast fixture and reads back the Fast solver profile.
#[test]
fn python_equipment_bench_dwelling_resolves_fast_profile() {
    Python::attach(|py| {
        let weather = parsed_weather(py);
        let dwelling = python_equipment_dwelling(py, &weather, None)
            .expect("the python_equipment bench fixture dwelling builds");
        assert_eq!(
            resolved_profile(py, &dwelling),
            PhysicsProfile::Fast.as_str(),
            "the unsuffixed python_equipment bench ID is the Fast arm"
        );
    });
}

/// The RL batch-step bench's per-environment dwelling genuinely runs the
/// explicit Fast fixture profile, not the library's Accurate default.
#[test]
fn rl_batch_step_bench_dwelling_resolves_fast_profile() {
    Python::attach(|py| {
        let weather = parsed_weather(py);
        let dwelling = rl_batch_step_dwelling(py, &weather)
            .expect("the rl_batch_step bench fixture dwelling builds");
        assert_eq!(
            resolved_profile(py, &dwelling),
            PhysicsProfile::Fast.as_str(),
            "the unsuffixed rl_batch_step bench ID is the Fast arm"
        );
    });
}

/// The mixed-roster steppable fleet's fixture keeps the bench's span and
/// timestep and runs Fast: each per-home snapshot is refused by an otherwise
/// matching Accurate fleet with the cross-profile mismatch diagnostic, so
/// either roster slot silently reverting to Accurate fails its own assertion.
#[test]
fn rl_batch_step_mixed_roster_fleet_resolves_fast_profile() {
    Python::attach(|py| {
        let weather = parsed_weather(py);
        let fast = mixed_roster_fleet(py, 2, &weather)
            .expect("the mixed-roster bench fixture fleet builds");
        let errors = fast
            .build_errors(py)
            .expect("the fixture exposes its build errors");
        assert!(
            errors.bind(py).is_empty(),
            "every mixed-roster fixture home must build"
        );
        assert_eq!(
            fast.time_res_s()
                .expect("the fixture fleet reports its timestep"),
            60.0,
            "the mixed-roster fixture preserves its 60 s timestep"
        );
        assert_eq!(
            fast.total_steps()
                .expect("the fixture fleet reports its span"),
            20_000,
            "the mixed-roster fixture preserves its 20,000-step episode"
        );

        let accurate = mixed_roster_fleet_with_profile(py, 2, &weather, PhysicsProfile::Accurate)
            .expect("the matching Accurate reference fleet builds");

        for index in 0..2 {
            let selection = PyList::new(py, [index]).expect("one roster index");
            let state: PyBackedBytes = fast
                .snapshot_state(py, Some(selection.into_any()))
                .expect("each Fast fixture home snapshots")
                .extract()
                .expect("the snapshot bytes extract");
            let err = accurate
                .restore_state(py, state, None)
                .expect_err("an Accurate fleet must refuse each Fast fixture home");
            let message = err.to_string();
            assert!(
                message.contains("physics profile mismatch"),
                "home {index}: the refusal must name the cross-profile mismatch: {message}"
            );
            assert!(
                message.contains("'fast'") && message.contains("'accurate'"),
                "home {index}: the refusal must name both profiles: {message}"
            );
        }
    });
}
