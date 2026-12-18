//! The Python handle over the pure-Rust [`hares_core::ActionPlan`].
//!
//! The plan itself lives in `hares-core` (zero PyO3 dependency, shared by
//! the gym and the future fleet stepping); this module only exposes the
//! compile-once constructor and the read-only accessors Python needs.

use std::collections::HashMap;
use std::sync::Arc;

use hares_core::ActionPlan;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// The frozen action plan the RL batch step precompiles once per episode.
#[pyclass(name = "ActionPlan", frozen)]
pub struct PyActionPlan {
    pub(crate) plan: Arc<ActionPlan>,
}

#[pymethods]
impl PyActionPlan {
    /// The action value that releases a stored mode override, the only
    /// negative value a `ModeOverride` column accepts.
    #[classattr]
    const MODE_RELEASE: f64 = hares_core::action_plan::MODE_RELEASE;

    /// Compile `action_layout`, `signal_type_by_equipment` and
    /// `action_bounds` once, validating everything decidable without a
    /// dwelling. A duplicate field (including a case-variant duplicate), a
    /// removed action key, an unknown signal type, a `deadband_c` column with
    /// no setpoint, an unknown `ReactiveSetpoint` field, a `ReactiveSetpoint`
    /// without its `var` column, a missing required discrete column, or a
    /// malformed bounds pair raises `ValueError`.
    #[new]
    pub fn new(
        action_layout: Vec<(String, String)>,
        signal_type_by_equipment: HashMap<String, String>,
        action_bounds: Vec<(f64, f64)>,
    ) -> PyResult<Self> {
        let plan = ActionPlan::compile(&action_layout, &signal_type_by_equipment, &action_bounds)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        Ok(Self {
            plan: Arc::new(plan),
        })
    }

    /// The number of action dimensions the plan holds.
    #[getter]
    fn n_actions(&self) -> usize {
        self.plan.n_columns()
    }

    /// The `(equipment, field)` columns, in layout order.
    #[getter]
    fn layout(&self) -> Vec<(String, String)> {
        self.plan.layout().to_vec()
    }

    fn __repr__(&self) -> String {
        format!("ActionPlan(n_actions={})", self.plan.n_columns())
    }
}
