//! Python bindings for Gymnasium RL environment.

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
#[cfg(test)]
use std::sync::atomic::Ordering;

use hares_core::action_plan::{
    NAT_VENT_RELEASE, action_field_bounds, action_field_bounds_entries, build_control_signal,
    infer_signal_type, validate_discrete_action, validate_discrete_action_with_bounds,
};
use hares_core::{ActionPlan, ActionRowError, PreparedActionRow};

use hares_types::panic_hook::{self, PanicHookGuard};
use pyo3::Python;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyListMethods, PyMapping, PyMappingMethods};
use rayon::iter::Either;
use rayon::prelude::*;

use crate::buffer::{F64Buffer, buffers_overlap};
use crate::py_action_plan::PyActionPlan;
use crate::py_dwelling::{PyDwelling, StepFailure, step_result_to_py_dict, to_py_err};

/// The frozen observation plan, built once per episode against a built
/// dwelling and read every step: the Python handle over
/// [`hares_core::ObservationPlan`].
#[pyclass(name = "ObservationPlan")]
pub struct PyObservationPlan {
    pub(crate) plan: Arc<hares_core::ObservationPlan>,
}

#[pymethods]
impl PyObservationPlan {
    /// The number of fields the plan fills, in plan order.
    #[getter]
    pub fn n_fields(&self) -> usize {
        self.plan.len()
    }

    /// The field names the plan was built from, in plan order.
    #[getter]
    pub fn fields(&self) -> Vec<String> {
        self.plan.field_names()
    }

    /// The fields' SI unit symbols, in plan order: the same unit
    /// vocabulary the catalogue reports with, so a caller can label each
    /// observation column without re-deriving it from the field name.
    #[getter]
    pub fn field_units(&self) -> Vec<String> {
        self.plan
            .field_units()
            .into_iter()
            .map(|unit| unit.symbol().to_string())
            .collect()
    }

    fn __repr__(&self) -> String {
        format!("ObservationPlan(n_fields={})", self.plan.len())
    }
}

/// Test-only fault switch for the batch observation read: the environment
/// index whose observation read fails. `usize::MAX` faults nobody. Lives
/// in `hares-python` (the crate under test), never in `hares-core`'s
/// `observe_into`: `cfg(test)` is set only for the crate under test.
#[cfg(test)]
pub(crate) static TEST_OBSERVATION_FAULT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// One batched RL step result. The observation is not carried here: the
/// batch writes each environment's row into the caller's buffer, in
/// place, through its buffer protocol.
#[derive(Debug)]
struct StepResult {
    /// The step dict `PyDwelling.step()` returns, so the caller's
    /// `reward_fn` sees the same context on the batch path as on a single
    /// dwelling's step. `None` when the step failed: a failed step carries
    /// no step dict.
    step: Option<hares_core::StepResult>,
    /// The dwelling's shared zone label cache for the step's temperature
    /// keys, present exactly when the step dict is.
    zone_labels: Option<Arc<hares_core::ZoneLabelCache>>,
    terminated: bool,
    truncated: bool,
    /// The per-step info entries, `&'static str` keys so a step allocates
    /// no key strings; the dict is built only for the keys set in that
    /// step.
    info: Vec<(&'static str, f64)>,
    /// The step's warning count, its own dict entry (an int in Python,
    /// the flags beside it being floats).
    warning_count: usize,
    /// The step's failure, `None` when the step stepped: the message and
    /// the fatality flag cross as data.
    failure: Option<StepFailure>,
    /// Warnings drained from the dwelling after this step (e.g.
    /// control-dispatch rejections). Surfaced under `info["warnings"]` so RL
    /// loops see rejected control signals without polling `take_warnings()`.
    warnings: Vec<String>,
}

/// The batch path's failure/panic observation read: re-acquire the dwelling's
/// lock and read its last observation into the environment's row, which the
/// plan fills in place with no per-row list and no Python object per field.
/// A failed acquire or read crosses as a [`StepFailure`] and leaves the row
/// NaN, so the row ends that environment with `error_msg` and no
/// `dwelling_fatal`, whatever poisoned the acquire.
fn observe_environment_into(
    dwelling: &PyDwelling,
    plan: &hares_core::ObservationPlan,
    out: &mut [f64],
    env_index: usize,
) -> Result<(), StepFailure> {
    #[cfg(test)]
    {
        if TEST_OBSERVATION_FAULT.load(Ordering::Relaxed) == env_index {
            out.fill(f64::NAN);
            return Err(StepFailure::message(
                format!("injected observation fault for environment {env_index}"),
                false,
            ));
        }
    }
    let _ = env_index;
    let guard = dwelling.acquire_string().inspect_err(|_| {
        out.fill(f64::NAN);
    })?;
    guard.observe_into(plan, out).map_err(|err| {
        out.fill(f64::NAN);
        StepFailure::engine(err)
    })
}

/// A readable `f64` view of `obj`'s buffer. The batch's action buffer is
/// the vector environment's own `(n_envs, n_actions)` array, read in
/// place, one row per dwelling: the observation path's zero-copy channel
/// in reverse. A read-only view is accepted (the batch only reads).
fn readable_f64_buffer(obj: &Bound<'_, PyAny>) -> PyResult<F64Buffer> {
    F64Buffer::get(
        obj,
        "the action buffer must expose a float64 buffer protocol view",
        "the action buffer must be aligned for float64",
        "the action buffer must be C-contiguous",
    )
}

/// A writable `f64` view of `obj`'s buffer. The batch's observation
/// buffer is the vector environment's own `(n_envs, n_fields)` array,
/// filled in place through its buffer protocol.
fn writable_f64_buffer(obj: &Bound<'_, PyAny>) -> PyResult<F64Buffer> {
    let buffer = F64Buffer::get(
        obj,
        "the observation buffer must expose a writable float64 buffer protocol view",
        "the observation buffer must be aligned for float64",
        "the observation buffer must be C-contiguous",
    )?;
    if buffer.readonly() {
        return Err(PyValueError::new_err(
            "the observation buffer must be writable",
        ));
    }
    Ok(buffer)
}

/// Thin wrapper around a raw pointer to [`PyDwelling`] that is `Send + Sync`.
///
/// # Safety
///
/// The caller must ensure:
/// 1. The underlying `PyDwelling` outlives all uses of this wrapper (guaranteed
///    by the `Py<PyDwelling>` handles kept alive in the calling scope).
/// 2. All methods called through this pointer are internally synchronised
///    (the Phase 1 validator and the Phase 2 executor both lock
///    `Mutex<Dwelling>`).
struct SendDwellingPtr(*const PyDwelling);
#[expect(
    unsafe_code,
    reason = "the Py<PyDwelling> handles outlive every use, and the Phase 1 validator and Phase 2 executor lock the internal Mutex<Dwelling> so the pointer is never aliased mutably"
)]
unsafe impl Send for SendDwellingPtr {}
#[expect(
    unsafe_code,
    reason = "as for Send: the dwelling outlives the wrapper and its methods are internally synchronised"
)]
unsafe impl Sync for SendDwellingPtr {}

/// Clamp each action value to its column's bounds pair and count the clamped
/// values. The counting is unconditional: a run's health carries the clamp
/// count in every build profile.
fn clamp_action(action: &[f64], action_bounds: &[(f64, f64)]) -> (Vec<f64>, u64) {
    let mut clamped_count: u64 = 0;
    let values = action
        .iter()
        .zip(action_bounds)
        .map(|(&raw, &(low, high))| {
            let clipped = raw.clamp(low, high);
            if clipped != raw {
                clamped_count += 1;
            }
            clipped
        })
        .collect();
    (values, clamped_count)
}

/// The bounds of each layout column: a `deadband_c` column is held to the
/// band range of its target's thermostat class in `dwelling`, every other
/// column to the field's declared table bounds.
fn resolve_action_bounds(
    dwelling: &PyDwelling,
    action_layout: &[(String, String)],
) -> Result<Vec<(f64, f64)>, String> {
    action_layout
        .iter()
        .map(|(equipment, field)| {
            if field.eq_ignore_ascii_case("deadband_c") {
                dwelling.band_range_of(equipment)?.ok_or_else(|| {
                    format!(
                        "equipment {equipment:?} has no thermostat band for a deadband_c action"
                    )
                })
            } else if equipment == "@natural_ventilation"
                && matches!(
                    field.to_lowercase().as_str(),
                    "open_fraction" | "natural_ventilation_open_fraction"
                )
            {
                Ok((NAT_VENT_RELEASE, 1.0))
            } else {
                Ok(action_field_bounds(field))
            }
        })
        .collect()
}

/// The natural-ventilation columns' fail-closed negative screen: the exact
/// release sentinel is accepted, every other negative value is refused before
/// clamping.
fn check_natural_ventilation_negatives(
    action_layout: &[(String, String)],
    action: &[f64],
) -> Result<(), String> {
    for (idx, (equipment, field)) in action_layout.iter().enumerate() {
        if equipment == "@natural_ventilation"
            && matches!(
                field.to_lowercase().as_str(),
                "open_fraction" | "natural_ventilation_open_fraction"
            )
            && action[idx] < 0.0
            && action[idx] != NAT_VENT_RELEASE
        {
            return Err(format!(
                "natural ventilation value at index {idx} for {equipment}.{field} is \
                 negative ({}): the only accepted negative value is {NAT_VENT_RELEASE} (release)",
                action[idx]
            ));
        }
    }
    Ok(())
}

/// Every action value is finite: a NaN or infinite value survives
/// clipping, so the call is refused with a typed error naming the layout
/// column and the value, in every build profile. A refused call clamps
/// nothing and counts nothing.
fn check_actions_finite(action_layout: &[(String, String)], action: &[f64]) -> Result<(), String> {
    for (idx, (equipment, field)) in action_layout.iter().enumerate() {
        let raw_value = action[idx];
        if !raw_value.is_finite() {
            return Err(format!(
                "action value at index {idx} for {equipment}.{field} is not finite: {raw_value}",
            ));
        }
    }
    Ok(())
}

/// One environment's raw outcome from the shared detached step body.
struct BatchEnvOutcome {
    /// The step dict source, present only when the caller asked for the dict
    /// and the step stepped.
    step: Option<hares_core::StepResult>,
    /// The dwelling's shared zone label cache for the step's temperature keys.
    zone_labels: Option<Arc<hares_core::ZoneLabelCache>>,
    /// The step's failure, `None` when the step stepped. A failed step
    /// carries no step dict.
    step_failure: Option<StepFailure>,
    /// The observation read's error, `None` on success. Its row is NaN when
    /// set.
    observation_error: Option<StepFailure>,
    /// Warnings drained after the step (e.g. control-dispatch rejections).
    warnings: Vec<String>,
}

/// Which entrypoint is running. The precompiled action-plan path refuses the
/// preconditions it cannot honor; legacy keeps its compatibility contract.
#[derive(Clone, Copy)]
enum BatchEntry {
    /// Legacy `batch_step`: duplicate handles and a configured
    /// clamped-action limit stay supported, and the clamp record and signal
    /// apply happen attached, before the detached step.
    Legacy,
    /// `batch_step_with_plan`: unique handles and no clamped-action limit,
    /// with the clamp record and signal apply under the execution lock.
    Planned,
}

/// A `HaresError` as a detached `StepFailure`, non-fatal, carrying whether
/// the engine latched it so the row assembly knows the recorded Python
/// exception's lifetime.
fn as_step_failure(err: hares_types::HaresError, terminal: bool) -> StepFailure {
    let mut failure = StepFailure::engine(err);
    failure.terminal = terminal;
    failure
}

/// The detached step body shared by both batch paths: under the caller's
/// guard, step, drain warnings, and read the observation, classifying a step
/// failure as data. A panic unwinds through the caller's guard (poisoning
/// it) and is caught by the caller.
fn step_and_observe(
    dwelling: &PyDwelling,
    guard: &mut hares_core::Dwelling,
    plan: &hares_core::ObservationPlan,
    obs_out: &mut [f64],
    include_step_dict: bool,
    scratch: &mut Option<hares_core::StepResult>,
    env_index: usize,
) -> BatchEnvOutcome {
    let (step, step_failure, zone_labels) = {
        #[cfg(test)]
        {
            let injected = crate::py_dwelling::TEST_STEP_FAILURE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match injected {
                Some(msg) => (None, Some(StepFailure::message(msg, false)), None),
                None => step_once(dwelling, guard, include_step_dict, scratch),
            }
        }
        #[cfg(not(test))]
        {
            step_once(dwelling, guard, include_step_dict, scratch)
        }
    };
    // Drain warnings accumulated during this step so RL loops see them in
    // `info` without a separate `take_warnings()` poll.
    let warnings: Vec<String> = guard
        .take_warnings()
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let observation_error = observe_into_locked(guard, plan, obs_out, env_index);
    BatchEnvOutcome {
        step,
        zone_labels,
        step_failure,
        observation_error,
        warnings,
    }
}

/// The step itself under the caller's guard. `include_step_dict` chooses the
/// allocating by-value step or the scratch-reusing `step_into`.
fn step_once(
    dwelling: &PyDwelling,
    guard: &mut hares_core::Dwelling,
    include_step_dict: bool,
    scratch: &mut Option<hares_core::StepResult>,
) -> (
    Option<hares_core::StepResult>,
    Option<StepFailure>,
    Option<Arc<hares_core::ZoneLabelCache>>,
) {
    if !dwelling.is_initialized() {
        return (
            None,
            Some(StepFailure::message(
                "PyDwelling.step() called before initialize(). Call dwelling.initialize() \
                 first.",
                false,
            )),
            None,
        );
    }
    #[cfg(test)]
    if crate::py_dwelling::TEST_STEP_PANIC.load(Ordering::SeqCst) {
        // The guard is the dwelling's own MutexGuard: unwinding this panic
        // poisons the lock, the state the caller's panic branch reads.
        panic!("injected step panic while the dwelling's lock is held");
    }
    if include_step_dict {
        let zone_labels = guard.zone_labels();
        match guard.step() {
            Ok(step) => (Some(step), None, Some(zone_labels)),
            Err(err) => {
                let terminal = guard.has_terminal_error();
                (None, Some(as_step_failure(err, terminal)), None)
            }
        }
    } else {
        let scratch = scratch.get_or_insert_with(hares_core::StepResult::default);
        match guard.step_into(scratch) {
            Ok(()) => (None, None, None),
            Err(err) => {
                let terminal = guard.has_terminal_error();
                (None, Some(as_step_failure(err, terminal)), None)
            }
        }
    }
}

/// Read the environment's observation under the caller's guard. A failed
/// read leaves the row NaN and returns its failure: no substitute vector.
fn observe_into_locked(
    guard: &hares_core::Dwelling,
    plan: &hares_core::ObservationPlan,
    obs_out: &mut [f64],
    env_index: usize,
) -> Option<StepFailure> {
    #[cfg(test)]
    if TEST_OBSERVATION_FAULT.load(Ordering::Relaxed) == env_index {
        obs_out.fill(f64::NAN);
        return Some(StepFailure::message(
            format!("injected observation fault for environment {env_index}"),
            false,
        ));
    }
    let _ = env_index;
    match guard.observe_into(plan, obs_out) {
        Ok(()) => None,
        Err(err) => {
            obs_out.fill(f64::NAN);
            Some(StepFailure::engine(err))
        }
    }
}

/// Build one environment's batch result from its raw outcome, the single
/// classification both step paths share.
fn assemble_env_result(outcome: BatchEnvOutcome) -> StepResult {
    let warning_count = outcome.warnings.len();
    let mut info: Vec<(&'static str, f64)> = Vec::new();
    let (terminated, failure) = if let Some(step_failure) = outcome.step_failure {
        // The fatality flag crossed as data: a permanent failure is the
        // dwelling's own state, never its message's wording.
        info.push(("error", 1.0));
        if step_failure.fatal {
            info.push(("dwelling_fatal", 1.0));
        }
        if outcome.observation_error.is_some() {
            info.push(("observation_error", 1.0));
        }
        (true, Some(step_failure))
    } else if let Some(observation_error) = outcome.observation_error {
        // A step whose observation read fails ends that environment with
        // its error while keeping the step dict it stepped: the observation
        // failure is not classified here.
        info.push(("observation_error", 1.0));
        (true, Some(observation_error))
    } else {
        (false, None)
    };
    StepResult {
        step: outcome.step,
        zone_labels: outcome.zone_labels,
        terminated,
        truncated: false,
        info,
        warning_count,
        failure,
        warnings: outcome.warnings,
    }
}

/// The Python exception a failed row carries under `info["step_exception"]`,
/// built on the GIL-holding thread in environment index order. A host
/// equipment failure's original exception wins: the adapter recorded it in
/// the dwelling's slot with its `__traceback__`, so the row re-raises the
/// same object the single-dwelling path re-raises. A failure from the step
/// that latched the run also reads the slot, as does a later latched step,
/// whose engine error is the terminal `Simulation` wrapper rather than another
/// `HostEquipment`. A control failure after that latch instead carries its own
/// scoped recording on `StepFailure`. A nonterminal
/// native failure never reads the slot, so a stale recording cannot be
/// misattributed to it. Other native failures map their engine error to the
/// same Python exception `Dwelling.step()` raises; a message-only failure
/// (a panic or a poisoned acquire) carries a `RuntimeError` with that message.
fn row_step_exception(py: Python<'_>, dwelling: &PyDwelling, failure: &StepFailure) -> PyErr {
    if failure.terminal_preexisting {
        // The scoped control operation restored the earlier terminal
        // exception to the dwelling. Only this row's own recording belongs
        // here; with none, its engine error is the failure to map.
        if let Some(original) = &failure.recorded_exception {
            return original.clone_ref(py);
        }
    } else {
        let host_failure = matches!(
            failure.error(),
            Some(hares_types::HaresError::HostEquipment { .. })
        );
        if (host_failure || failure.terminal)
            && let Some(original) = crate::py_bridge::peek_py_error(py, &dwelling.equipment_errors)
        {
            if host_failure && !failure.terminal {
                // A planned pre-step control failure ends only this row; the
                // engine has not latched it. The row owns its clone, while the
                // dwelling must not misattribute it to a later failure.
                let _ = crate::py_bridge::take_py_error(&dwelling.equipment_errors);
            }
            return original;
        }
    }
    match failure.error() {
        Some(err) => to_py_err(err.clone()),
        None => PyRuntimeError::new_err(failure.msg()),
    }
}

/// The detached Phase 1 validation for one environment: the deadband band
/// range, the finite/discrete screen and continuous clamp into `prepared`,
/// and the equipment's queue-time acceptance, all under one read-only lock.
/// Returns the clamped-value count.
fn validate_plan_row(
    dwelling: &PyDwelling,
    plan: &ActionPlan,
    raw: &[f64],
    prepared: &mut PreparedActionRow,
) -> Result<u64, String> {
    let guard = dwelling.acquire_string().map_err(|failure| failure.msg())?;
    let mut target_cache = dwelling.lock_action_target_cache();
    plan.validate_row_with_check_cached(
        &guard,
        raw,
        prepared,
        &mut target_cache,
        |equipment, signal| {
            let (result, recorded) =
                dwelling.scope_equipment_error(|| guard.check_control(equipment, signal));
            debug_assert!(
                result.is_err() || recorded.is_none(),
                "queue-time control validation recorded an exception but returned success"
            );
            result
        },
    )
    .map_err(|err| err.to_string())
}

/// Run one environment's detached execution. For a non-empty action row, the
/// planned path records the clamp count and queues every compiled signal under
/// the same lock as the step; the legacy path steps alone (its apply already
/// ran attached).
#[allow(clippy::too_many_arguments)]
fn execute_env(
    dwelling: &PyDwelling,
    plan: &ActionPlan,
    row: Option<&[f64]>,
    prepared: &mut PreparedActionRow,
    clamped_count: u64,
    observation_plan: &hares_core::ObservationPlan,
    obs_out: &mut [f64],
    include_step_dict: bool,
    scratch: &mut Option<hares_core::StepResult>,
    env_index: usize,
    entry: BatchEntry,
) -> StepResult {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || -> Result<BatchEnvOutcome, StepFailure> {
            let mut guard = dwelling.acquire_string()?;
            if matches!(entry, BatchEntry::Planned)
                && let Some(row) = row.filter(|row| !row.is_empty())
            {
                // Phase 1 already validated this row; re-preparing reads the
                // same raw values into the worker's scratch, so the signals
                // are built from the plan's own validated output with no
                // matrix copy.
                plan.prepare_row(row, prepared)
                    .map_err(|err| StepFailure::message(err.to_string(), false))?;
                enum ApplyFailure {
                    TerminalPreexisting(Option<PyErr>),
                    Ordinary { terminal: bool },
                }
                let mut apply_failure: Option<ApplyFailure> = None;
                let applied = {
                    let mut target_cache = dwelling.lock_action_target_cache();
                    plan.apply_row_with_cached(
                        &mut guard,
                        prepared,
                        clamped_count,
                        &mut target_cache,
                        |inner, equipment, signal| {
                            let terminal_preexisting = inner.has_terminal_error();
                            if terminal_preexisting {
                                // A control hook may still run after an earlier
                                // terminal failure. Scope its recording so the row
                                // carries its own exception without consuming or
                                // replacing the exception the run already latched.
                                let (result, recorded) = dwelling.scope_equipment_error(|| {
                                    inner.apply_control_validated_arc(
                                        Arc::clone(equipment),
                                        signal,
                                        None,
                                    )
                                });
                                debug_assert!(
                                    result.is_err() || recorded.is_none(),
                                    "planned control apply recorded an exception but returned success"
                                );
                                if let Err(err) = result {
                                    apply_failure =
                                        Some(ApplyFailure::TerminalPreexisting(recorded));
                                    return Err(err);
                                }
                                Ok(())
                            } else {
                                let result = inner.apply_control_validated_arc(
                                    Arc::clone(equipment),
                                    signal,
                                    None,
                                );
                                let terminal = inner.has_terminal_error();
                                if let Err(err) = result {
                                    apply_failure = Some(ApplyFailure::Ordinary { terminal });
                                    return Err(err);
                                }
                                Ok(())
                            }
                        },
                    )
                };
                if let Err(error) = applied {
                    return Err(match error {
                        ActionRowError::Dwelling { source } => match apply_failure {
                            Some(ApplyFailure::TerminalPreexisting(recorded)) => {
                                let mut failure = as_step_failure(source, true);
                                failure.terminal_preexisting = true;
                                failure.recorded_exception = recorded;
                                failure
                            }
                            Some(ApplyFailure::Ordinary { terminal }) => {
                                as_step_failure(source, terminal)
                            }
                            None => as_step_failure(source, guard.has_terminal_error()),
                        },
                        other => StepFailure::message(other.to_string(), false),
                    });
                }
            }
            Ok(step_and_observe(
                dwelling,
                &mut guard,
                observation_plan,
                obs_out,
                include_step_dict,
                scratch,
                env_index,
            ))
        },
    ));
    match outcome {
        Ok(Ok(outcome)) => assemble_env_result(outcome),
        Ok(Err(step_failure)) => {
            // The lock was refused or a record/apply was refused: the row
            // ends the environment, carrying the last observation when it can
            // still be read.
            let observation_error =
                observe_environment_into(dwelling, observation_plan, obs_out, env_index).err();
            assemble_env_result(BatchEnvOutcome {
                step: None,
                zone_labels: None,
                step_failure: Some(step_failure),
                observation_error,
                warnings: Vec::new(),
            })
        }
        Err(payload) => {
            let poisoned = dwelling.dwelling.is_poisoned();
            if poisoned {
                dwelling.mark_poisoned();
            }
            let observation_error =
                observe_environment_into(dwelling, observation_plan, obs_out, env_index).err();
            assemble_env_result(BatchEnvOutcome {
                step: None,
                zone_labels: None,
                step_failure: Some(StepFailure::message(
                    format!(
                        "HARES internal panic: {}",
                        panic_hook::panic_payload_to_string(payload)
                    ),
                    poisoned,
                )),
                observation_error,
                warnings: Vec::new(),
            })
        }
    }
}

/// Check whether any two handles refer to the same `PyDwelling` instance.
/// Small fleets scan pairwise without heap allocation; larger fleets sort
/// raw pointer addresses without hashing.
fn has_duplicate_dwelling_handles(dwellings: &[Py<PyDwelling>]) -> bool {
    const INLINE_PAIRWISE_LIMIT: usize = 32;
    if dwellings.len() <= INLINE_PAIRWISE_LIMIT {
        for (i, dwelling) in dwellings.iter().enumerate() {
            let ptr = dwelling.as_ptr();
            if dwellings[i + 1..].iter().any(|other| other.as_ptr() == ptr) {
                return true;
            }
        }
        return false;
    }
    let mut ptrs: Vec<usize> = dwellings.iter().map(|d| d.as_ptr() as usize).collect();
    ptrs.sort_unstable();
    ptrs.windows(2).any(|pair| pair[0] == pair[1])
}

/// The legacy attached pre-pass: validate every environment, then record and
/// apply every environment's signals, both before any dwelling steps. A
/// queue-time validation refusal leaves every dwelling untouched; a later
/// apply-time or clamp-limit failure aborts the call before any dwelling
/// steps (with earlier rows' controls already queued).
fn run_legacy_attached(
    borrows: &[PyRef<'_, PyDwelling>],
    plan: &ActionPlan,
    raw: Option<&[f64]>,
    width: usize,
) -> PyResult<()> {
    let Some(raw) = raw.filter(|_| width > 0) else {
        return Ok(());
    };
    let mut prepared = PreparedActionRow::new();
    let mut clamped_counts = vec![0u64; borrows.len()];
    for (idx, dwelling) in borrows.iter().enumerate() {
        let row = &raw[idx * width..(idx + 1) * width];
        clamped_counts[idx] =
            validate_plan_row(dwelling, plan, row, &mut prepared).map_err(PyValueError::new_err)?;
    }
    for (idx, dwelling) in borrows.iter().enumerate() {
        let row = &raw[idx * width..(idx + 1) * width];
        // Phase 1 validated this row, so the re-prepare cannot fail; it reads
        // the same raw values into the reusable scratch without a matrix
        // copy.
        plan.prepare_row(row, &mut prepared)
            .map_err(|err| PyValueError::new_err(err.to_string()))?;
        // The clamp count is the acting dwelling's own, recorded on its run
        // health immediately before its signals apply; a refused call above
        // reached no dwelling and records nothing.
        let mut guard = dwelling.acquire()?;
        let mut closure_failed = false;
        let applied = {
            let mut target_cache = dwelling.lock_action_target_cache();
            plan.apply_row_with_cached(
                &mut guard,
                &prepared,
                clamped_counts[idx],
                &mut target_cache,
                |inner, equipment, signal| {
                    let (result, recorded) = dwelling.scope_equipment_error(|| {
                        inner.apply_control_validated_arc(Arc::clone(equipment), signal, None)
                    });
                    debug_assert!(
                        result.is_err() || recorded.is_none(),
                        "attached control apply recorded an exception but returned success"
                    );
                    if result.is_err() {
                        closure_failed = true;
                    }
                    result
                },
            )
        };
        if let Err(error) = applied {
            return Err(match error {
                ActionRowError::Dwelling { source } if closure_failed => {
                    PyValueError::new_err(source.to_string())
                }
                // The clamp record keeps the health-policy error mapping the
                // single-dwelling path uses (a `HealthPolicyViolation` carries
                // its fields as exception attributes).
                ActionRowError::Dwelling { source } => to_py_err(source),
                other => PyValueError::new_err(other.to_string()),
            });
        }
    }
    Ok(())
}

/// The shared batch engine: buffer and plan validation, the attached
/// preconditions, then the detached execution and the Python result assembly.
///
/// `action_width` is the layout's column count and `compile` builds the plan;
/// the compile runs only after every buffer and plan-list check, so a
/// malformed buffer is refused first regardless of mapping status.
#[allow(clippy::too_many_arguments)]
fn batch_step_impl(
    py: Python<'_>,
    dwellings: Vec<Py<PyDwelling>>,
    actions: Option<&Bound<'_, PyAny>>,
    plans: Vec<Py<PyObservationPlan>>,
    action_width: usize,
    compile: impl FnOnce() -> Result<Arc<ActionPlan>, String>,
    obs_out: &Bound<'_, PyAny>,
    include_step_dict: bool,
    entry: BatchEntry,
) -> PyResult<Vec<Py<PyAny>>> {
    // The action buffer's shape check first (a useful error regardless of
    // mapping status): one row of `action_width` floats per dwelling, read in
    // place.
    let action_buffer = match actions {
        None => None,
        Some(obj) => Some(readable_f64_buffer(obj)?),
    };
    if let Some(buffer) = &action_buffer {
        let n_envs = dwellings.len();
        if buffer.item_count() != n_envs * action_width {
            return Err(PyValueError::new_err(format!(
                "the action buffer holds {} floats for {} environments of {} action dimensions",
                buffer.item_count(),
                n_envs,
                action_width,
            )));
        }
        // The declared shape is the contract: one row per environment,
        // `action_width` floats per row. The buffer is read in flat row-major
        // order, so a multi-dimensional buffer whose own shape names anything
        // else (a transposed fleet, a reshaped view) would land its floats on
        // the wrong dwellings: refused here, naming the expected and the
        // received shape, no coercion. A 1-D buffer of the exact count is the
        // documented flat form (a stdlib `array.array('d')` carries no second
        // dimension to declare).
        if buffer.dimensions() > 1 && buffer.shape() != [n_envs, action_width] {
            return Err(PyValueError::new_err(format!(
                "the action buffer's shape is {:?} for {} environments of {} \
                 action dimensions: expected [{}, {}]",
                buffer.shape(),
                n_envs,
                action_width,
                n_envs,
                action_width,
            )));
        }
    }
    if plans.len() != dwellings.len() {
        return Err(PyValueError::new_err(format!(
            "plans length ({}) must match dwellings length ({})",
            plans.len(),
            dwellings.len(),
        )));
    }
    // An empty fleet's result is an empty list: nothing to step, nothing to
    // write. The action buffer's validation has already run by then, so an
    // empty fleet still refuses a malformed buffer; the no-actions form is
    // `None`.
    if dwellings.is_empty() {
        return Ok(Vec::new());
    }

    // The precompiled action-plan path refuses the preconditions it cannot honor, under
    // the GIL, before any lock or observation write.
    if matches!(entry, BatchEntry::Planned) && has_duplicate_dwelling_handles(&dwellings) {
        return Err(PyValueError::new_err(
            "batch_step_with_plan requires unique dwelling handles: a repeated handle \
             would be stepped twice; use batch_step for a batch that repeats a dwelling",
        ));
    }

    // Hold borrows alive for the duration of the parallel section. The
    // Py<PyDwelling> vec keeps every object alive for the entire function.
    let borrows: Vec<PyRef<'_, PyDwelling>> =
        dwellings.iter().map(|d| d.bind(py).borrow()).collect();

    if matches!(entry, BatchEntry::Planned)
        && borrows.iter().any(|dwelling| {
            dwelling
                .config
                .settings
                .sim_config
                .health_policy
                .max_clamped_actions
                .is_some()
        })
    {
        return Err(PyValueError::new_err(
            "batch_step_with_plan does not support a dwelling whose health policy sets \
             max_clamped_actions: the parallel execution cannot report the health-policy \
             violation atomically; use batch_step for such a dwelling",
        ));
    }

    // One plan per environment, all freezing the same field list: the
    // observation buffer's width is the plan's, one row per environment.
    let plan_handles: Vec<Arc<hares_core::ObservationPlan>> = plans
        .iter()
        .map(|plan| Arc::clone(&plan.bind(py).borrow().plan))
        .collect();
    let n_fields = plan_handles.first().map(|plan| plan.len()).unwrap_or(0);
    if let Some(first) = plan_handles.first()
        && plan_handles.iter().any(|plan| !plan.has_same_fields(first))
    {
        return Err(PyValueError::new_err(
            "the plans must freeze the same field list: one observation buffer serves the batch",
        ));
    }

    // The buffer is the vector environment's own: filled in place, row by
    // row, through its buffer protocol. The F64Buffer keeps the export alive
    // while the parallel section writes through the slice.
    let mut obs_buffer = writable_f64_buffer(obs_out)?;
    if obs_buffer.item_count() != dwellings.len() * n_fields {
        return Err(PyValueError::new_err(format!(
            "the observation buffer holds {} floats for {} environments of {} fields",
            obs_buffer.item_count(),
            dwellings.len(),
            n_fields,
        )));
    }
    if obs_buffer.dimensions() > 1 && obs_buffer.shape() != [dwellings.len(), n_fields] {
        return Err(PyValueError::new_err(format!(
            "the observation buffer's shape is {:?} for {} environments of {} fields: \
             expected [{}, {}]",
            obs_buffer.shape(),
            dwellings.len(),
            n_fields,
            dwellings.len(),
            n_fields,
        )));
    }

    // The action and observation buffers must be disjoint: the batch reads
    // the action row while writing the observation row, so an aliased pair
    // would race one against the other.
    if let Some(buffer) = &action_buffer
        && buffers_overlap(buffer, &obs_buffer)
    {
        return Err(PyValueError::new_err(
            "the action buffer and the observation buffer must not overlap: the batch \
             reads the actions while writing the observations",
        ));
    }

    // The plan compiles only after every buffer and plan-list check passed,
    // so a malformed buffer is refused before a mapping fault.
    let compiled = compile().map_err(PyValueError::new_err)?;

    let mut clamped_counts = match entry {
        BatchEntry::Legacy => {
            let action_view: Option<&[f64]> = action_buffer.as_ref().map(F64Buffer::as_slice);
            run_legacy_attached(&borrows, &compiled, action_view, action_width)?;
            Vec::new()
        }
        BatchEntry::Planned => {
            if action_buffer.is_some() && action_width > 0 {
                vec![0u64; borrows.len()]
            } else {
                Vec::new()
            }
        }
    };

    // Legacy consumed every action while attached, so its export is released
    // before detaching; the planned path keeps its export alive across the
    // detached reads.
    let action_buffer = match entry {
        BatchEntry::Legacy => {
            drop(action_buffer);
            None
        }
        BatchEntry::Planned => action_buffer,
    };
    let action_values: Option<&[f64]> = if action_width > 0 {
        action_buffer.as_ref().map(F64Buffer::as_slice)
    } else {
        None
    };
    let obs_values = obs_buffer.as_mut_slice("the observation buffer must be writable")?;
    let obs_rows = if n_fields > 0 {
        Either::Left(obs_values.par_chunks_exact_mut(n_fields))
    } else {
        Either::Right(
            (0..borrows.len())
                .into_par_iter()
                .map(|_| &mut [] as &mut [f64]),
        )
    };

    let ptrs: Vec<SendDwellingPtr> = borrows
        .iter()
        .map(|b| SendDwellingPtr(&**b as *const PyDwelling))
        .collect();
    // borrows live until end of function scope

    // Release GIL -- Rayon threads run step/observation without touching
    // Python. Both use only Mutex<Dwelling> internally.
    let _guard = PanicHookGuard::new();
    #[cfg(debug_assertions)]
    #[cfg(feature = "profiling")]
    {
        assert!(
            panic_hook::is_installed(),
            "custom panic hook must be installed before batch step"
        );
    }

    let (phase1_error, results) = py.detach(|| {
        // Detached Phase 1: serial read-only validation in 0..N order, skipped
        // when there are no actions or no columns. Each call does a few hundred
        // nanoseconds of read-only work, so running serially with early return
        // avoids a second Rayon barrier, cross-core Mutex bounce, and
        // per-environment Result allocation while keeping the GIL released and
        // preserving lowest-index error/panic precedence before any mutation or
        // observation write. One reusable scratch serves every row.
        if let Some(values) = action_values {
            let mut scratch = PreparedActionRow::new();
            for (idx, row) in values.chunks_exact(action_width).enumerate() {
                // SAFETY: the PyRef borrows in `borrows` and Py<PyDwelling>
                // handles keep the objects alive, and acquire_string locks
                // the internal Mutex<Dwelling>.
                #[expect(
                    unsafe_code,
                    reason = "the PyRef borrows and Py<PyDwelling> handles keep the objects alive, and acquire_string locks the internal Mutex<Dwelling>"
                )]
                let dwelling = unsafe { &*ptrs[idx].0 };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    validate_plan_row(dwelling, &compiled, row, &mut scratch)
                }))
                .map_err(Phase1Error::Panicked)
                .and_then(|result| result.map_err(Phase1Error::Rejected));
                match outcome {
                    Ok(count) => clamped_counts[idx] = count,
                    Err(error) => return (Some(error), Vec::new()),
                }
            }
        }

        // Detached Phase 2: one execution lock per environment on the Rayon
        // pool. The worker's scratch holds the lazy step result and the
        // reusable prepared row.
        let executed = ptrs
            .par_iter()
            .enumerate()
            .zip(obs_rows)
            .map_init(
                || (None, PreparedActionRow::new()),
                |(
                    scratch,
                    prepared,
                ): &mut (Option<hares_core::StepResult>, PreparedActionRow),
                 ((idx, SendDwellingPtr(ptr)), obs_row)| {
                    // SAFETY: the PyRef borrows in `borrows` and Py<PyDwelling>
                    // handles keep the objects alive, and execute_env locks the
                    // internal Mutex<Dwelling>.
                    #[expect(
                        unsafe_code,
                        reason = "the PyRef borrows and Py<PyDwelling> handles keep the objects alive, and execute_env locks the internal Mutex<Dwelling>"
                    )]
                    let dwelling = unsafe { &**ptr };
                    let row = action_values.map(|values| {
                        let start = idx * action_width;
                        &values[start..start + action_width]
                    });
                    let clamped_count = clamped_counts.get(idx).copied().unwrap_or(0);
                    execute_env(
                        dwelling,
                        &compiled,
                        row,
                        prepared,
                        clamped_count,
                        &plan_handles[idx],
                        obs_row,
                        include_step_dict,
                        scratch,
                        idx,
                        entry,
                    )
                },
            )
            .collect();
        (None, executed)
    });
    drop(obs_buffer);
    drop(action_buffer);

    if let Some(error) = phase1_error {
        return match error {
            Phase1Error::Rejected(message) => Err(PyValueError::new_err(message)),
            Phase1Error::Panicked(payload) => std::panic::resume_unwind(payload),
        };
    }

    // GIL re-acquired here -- convert results to Python dicts.
    let mut out = Vec::with_capacity(results.len());
    for (env_index, item) in results.into_iter().enumerate() {
        let d = PyDict::new(py);
        if include_step_dict {
            match item.step {
                Some(step) => {
                    // The row's zone keys come from the dwelling-owned label
                    // cache captured with this step, so the batch dict names
                    // zones exactly as the single-dwelling step does.
                    let zone_labels = item.zone_labels.as_deref().ok_or_else(|| {
                        PyRuntimeError::new_err(
                            "the step result is missing its dwelling's zone label cache",
                        )
                    })?;
                    d.set_item(
                        intern!(py, "step"),
                        step_result_to_py_dict(py, &step, zone_labels)?,
                    )?;
                }
                None => d.set_item(intern!(py, "step"), py.None())?,
            }
        }
        d.set_item(intern!(py, "terminated"), item.terminated)?;
        d.set_item(intern!(py, "truncated"), item.truncated)?;
        let info_dict = PyDict::new(py);
        info_dict.set_item(intern!(py, "warning_count"), item.warning_count)?;
        for (k, v) in &item.info {
            info_dict.set_item(*k, v)?;
        }
        if let Some(ref failure) = item.failure {
            info_dict.set_item(intern!(py, "error_msg"), failure.msg())?;
            let exception = row_step_exception(py, &borrows[env_index], failure);
            info_dict.set_item(intern!(py, "step_exception"), exception.into_value(py))?;
        }
        if !item.warnings.is_empty() {
            info_dict.set_item(intern!(py, "warnings"), &item.warnings)?;
        }
        d.set_item(intern!(py, "info"), info_dict)?;
        out.push(d.unbind().into());
    }

    Ok(out)
}

/// A Phase 1 validation failure: a refused row or a panicking one. The
/// lowest-index failure wins deterministically.
enum Phase1Error {
    Rejected(String),
    Panicked(Box<dyn std::any::Any + Send>),
}

/// Python-exposed batched step entrypoint.
///
/// Binds all dwelling handles while holding the GIL, maps actions to
/// `ControlSignal`s, applies them to each dwelling's equipment, then
/// releases the GIL so Rayon threads can step dwellings in true parallel.
/// The GIL is only re-acquired afterwards for Python dict construction.
///
/// `actions` is a C-contiguous `(n_envs, n_actions)` float64 buffer
/// protocol view (a numpy array among them), read in place, one row per
/// dwelling: the observation path's zero-copy channel in reverse. A
/// read-only view is accepted, and it must not overlap `obs_out`. `None`
/// steps every dwelling with no actions. A multi-dimensional buffer whose
/// declared shape is not `(n_envs, n_actions)` is a refused call naming
/// the expected and the received shape, no coercion: the buffer is read
/// in flat row-major order, so a transposed or reshaped view would land
/// its floats on the wrong dwellings. A 1-D buffer of the exact item
/// count is the flat form.
///
/// Each environment's observation is read through the environment's own
/// frozen plan (`plans`, built at the environment's `reset`) into `obs_out`,
/// the vector environment's `(n_envs, n_fields)` float64 buffer, filled in
/// place through its buffer protocol: no per-row lists and no Python object
/// per field. The buffer's row width is the plan's field count. No other
/// thread may access `obs_out` or an alias until the call returns.
///
/// When `include_step_dict` is true, each result dict carries `"step"`, the
/// same dict `Dwelling.step()` returns (both go through one conversion), so
/// the caller's `reward_fn` sees the same context on the batch path as on a
/// single dwelling's step. The default false builds no step dicts: the
/// observation buffer is the fast channel the RL consumers read, and the
/// batch pays for no dicts it does not need. With the dict asked for, a
/// failed step carries `"step": None` and keeps the batch rectangular:
/// its row of the buffer holds the dwelling's last observation (the failed
/// step changed nothing, so the telemetry on hand is that state). A step
/// whose observation read fails ends that environment with its error:
/// `terminated=True`, `info["error_msg"]` holding the error, and its row of
/// the buffer set to NaN; no substitute vector is produced. Its `info`
/// dict always carries `"warning_count"` (int), the
/// number of warnings the dwelling accumulated during the step (e.g. control
/// signals rejected at dispatch time). When non-zero, `"warnings"`
/// (list of str) holds the drained messages; they are consumed here, so a
/// subsequent `Dwelling.take_warnings()` will not return them again.
///
/// `action_bounds` holds one finite `(low, high)` with `low <= high` per
/// `action_layout` column, which the environment resolves once from the
/// action space (a deadband by its target's thermostat class); every action
/// is clipped to it. The bounds are per call, not per dwelling: a dwelling
/// whose deadband target holds a narrower band than its column's bounds is
/// refused. Any refusal (a bound, a mapping, or equipment that is missing
/// or would reject its signal) is a `ValueError` raised before a signal
/// reaches any dwelling.
///
/// The target order is `BTreeMap` order (the equipment names sorted), so the
/// dispatched order is deterministic and matches Python's
/// `sorted(action_values)`. Because `batch_step` compiles its layout via
/// [`PyActionPlan`], case-variant duplicate fields (for example `heat_c` and
/// `HEAT_C` on the same equipment) and malformed layouts with `actions=None`
/// are rejected with `ValueError`.
#[pyfunction(name = "batch_step")]
#[pyo3(signature = (dwellings, actions, plans, action_layout, signal_type_by_equipment, action_bounds, obs_out, include_step_dict = false))]
#[allow(clippy::too_many_arguments)]
pub fn batch_step_py(
    py: Python<'_>,
    dwellings: Vec<Py<PyDwelling>>,
    actions: Option<&Bound<'_, PyAny>>,
    plans: Vec<Py<PyObservationPlan>>,
    action_layout: Vec<(String, String)>,
    signal_type_by_equipment: HashMap<String, String>,
    action_bounds: Vec<(f64, f64)>,
    obs_out: &Bound<'_, PyAny>,
    include_step_dict: bool,
) -> PyResult<Vec<Py<PyAny>>> {
    let action_width = action_layout.len();
    batch_step_impl(
        py,
        dwellings,
        actions,
        plans,
        action_width,
        || {
            ActionPlan::compile(&action_layout, &signal_type_by_equipment, &action_bounds)
                .map(Arc::new)
                .map_err(|err| err.to_string())
        },
        obs_out,
        include_step_dict,
        BatchEntry::Legacy,
    )
}

/// Python-exposed batched step entrypoint taking a precompiled
/// [`PyActionPlan`].
///
/// Identical result contract to `batch_step` (the same rows, observations
/// and info), using a precompiled action plan: eliminates per-step Python
/// action-layout and bounds marshaling and plan compilation, reducing
/// calling-thread allocations 2-3x on eligible batches, while total wall-clock
/// latency remains governed by Rayon step execution on small single-column
/// layouts. Target order is deterministic, and the whole step runs detached
/// with two lock acquisitions per environment (a read-only validation pass,
/// then one execution lock per environment on the Rayon pool).
///
/// Precompiled action-plan preconditions:
///
/// - every dwelling handle is unique (a repeated handle would be stepped
///   twice);
/// - no dwelling configures `health_policy.max_clamped_actions` (the parallel
///   execution cannot report the health-policy violation atomically); and
/// - the caller guarantees no other thread mutates a dwelling for the
///   duration of the call, and no other thread accesses `actions` or an alias
///   until the call returns.
///
/// The first two preconditions are checked under the GIL and refused with
/// `ValueError`. Legacy `batch_step` is the compatibility path outside the
/// unique-handle, health-policy, and dwelling-mutation preconditions; both
/// paths require the buffer exclusivity documented above.
///
/// `actions`, `plans` and `obs_out` follow `batch_step` exactly. `plan` must
/// be an `ActionPlan` compiled from the same layout the caller steps.
#[pyfunction(name = "batch_step_with_plan")]
#[pyo3(signature = (dwellings, actions, plans, plan, obs_out, include_step_dict = false))]
pub fn batch_step_with_plan_py(
    py: Python<'_>,
    dwellings: Vec<Py<PyDwelling>>,
    actions: Option<&Bound<'_, PyAny>>,
    plans: Vec<Py<PyObservationPlan>>,
    plan: PyRef<'_, PyActionPlan>,
    obs_out: &Bound<'_, PyAny>,
    include_step_dict: bool,
) -> PyResult<Vec<Py<PyAny>>> {
    let compiled = Arc::clone(&plan.plan);
    let action_width = compiled.n_columns();
    batch_step_impl(
        py,
        dwellings,
        actions,
        plans,
        action_width,
        || Ok(compiled),
        obs_out,
        include_step_dict,
        BatchEntry::Planned,
    )
}
/// Clamp an action vector for one dwelling and record the clamped count on
/// its run health, in every build. The single-dwelling gym path clips
/// through here so its counts land in the same place the batch path's do,
/// and builds its signals from the returned values.
#[pyfunction(name = "clip_action")]
#[pyo3(signature = (dwelling, action, action_layout))]
pub fn clip_action_py(
    dwelling: &PyDwelling,
    action: Vec<f64>,
    action_layout: Vec<(String, String)>,
) -> PyResult<Vec<f64>> {
    if action.len() != action_layout.len() {
        return Err(PyValueError::new_err(format!(
            "action length ({}) must match action_layout length ({})",
            action.len(),
            action_layout.len(),
        )));
    }
    // No columns is no caller input, exactly as in the batch entrypoints:
    // recording a zero clamp would otherwise mark the run as externally driven.
    if action.is_empty() {
        return Ok(action);
    }
    let action_bounds =
        resolve_action_bounds(dwelling, &action_layout).map_err(PyValueError::new_err)?;
    // The same screen as the batch path: a non-finite action is a refused
    // call, not a clamp count.
    check_actions_finite(&action_layout, &action).map_err(PyValueError::new_err)?;
    check_natural_ventilation_negatives(&action_layout, &action).map_err(PyValueError::new_err)?;
    let (values, clamped_count) = clamp_action(&action, &action_bounds);
    dwelling.record_clamped_actions(clamped_count)?;
    Ok(values)
}

/// The declared bounds of one action field, the canonical core table's
/// lookup.
#[pyfunction(name = "field_bounds")]
#[pyo3(signature = (field))]
pub fn field_bounds_py(field: &str) -> (f64, f64) {
    action_field_bounds(field)
}

/// The engine's whole declared action-field bounds table, exposed to Python
/// callers from the same canonical table as [`field_bounds_py`].
#[pyfunction(name = "field_bounds_table")]
pub fn field_bounds_table_py() -> HashMap<String, (f64, f64)> {
    action_field_bounds_entries()
        .iter()
        .map(|(field, bounds)| (field.to_string(), *bounds))
        .collect()
}

/// Infer one signal kind from a layout's field set and validate its schema.
#[pyfunction(name = "infer_signal_type")]
#[pyo3(signature = (fields))]
pub fn infer_signal_type_py(fields: Vec<String>) -> PyResult<&'static str> {
    infer_signal_type(&fields).map_err(|err| PyValueError::new_err(err.to_string()))
}

/// Validate a raw discrete action column before any continuous clipping,
/// optionally against the declared bounds of its column.
#[pyfunction(name = "validate_discrete_action")]
#[pyo3(signature = (signal_type, field, value, *, low = None, high = None))]
pub fn validate_discrete_action_py(
    signal_type: &str,
    field: &str,
    value: f64,
    low: Option<f64>,
    high: Option<f64>,
) -> PyResult<()> {
    if low.is_some() != high.is_some() {
        return Err(PyValueError::new_err(
            "low and high must be supplied together",
        ));
    }
    match (low, high) {
        (Some(low), Some(high)) => {
            validate_discrete_action_with_bounds(signal_type, field, value, low, high)
        }
        (None, None) => validate_discrete_action(signal_type, field, value),
        _ => unreachable!("the optional bounds were checked for pairing"),
    }
    .map_err(|err| PyValueError::new_err(err.to_string()))
}

/// Build a typed `ControlSignal` from a signal type name and field values
/// through the same native builder the compiled action plan uses.
#[pyfunction(name = "build_control_signal")]
#[pyo3(signature = (signal_type, values))]
pub fn build_control_signal_py(
    signal_type: &str,
    values: &Bound<'_, PyMapping>,
) -> PyResult<crate::py_control::PyControlSignal> {
    let mut pairs = Vec::with_capacity(values.len()?);
    for item in values.items()?.iter() {
        pairs.push(item.extract::<(String, f64)>()?);
    }
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let signal = build_control_signal(signal_type, &pairs)
        .map_err(|err| PyValueError::new_err(err.to_string()))?;
    Ok(crate::py_control::PyControlSignal { signal })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::py_control::PyControlSignal;
    use hares_types::ControlSignal;
    use numpy::PyArrayMethods;
    use pyo3::types::PyString;
    use std::sync::{Mutex, PoisonError};

    /// The observation-fault injection sets a process-global flag for one
    /// batch step's window: a sibling test's observation call inside the
    /// window would see the fault and fail its own assertions. nextest's
    /// process isolation gives each test its own process, where the lock
    /// is uncontended; in-process runners (the coverage job's llvm-cov
    /// cargo test) execute the tests on shared threads, so every test
    /// here holds the lock for its whole body and the flag's window is
    /// the test's alone.
    static OBSERVATION_FAULT_EXCLUSIVITY: Mutex<()> = Mutex::new(());

    /// The content pin: when the batch builds a row's step dict, it is the
    /// single-step path's own dict. Both dwellings take the same action and
    /// step once from the same fixture state; the pin holds the keys, the
    /// values and the key order identical, which the one shared conversion
    /// (`step_result_to_py_dict`) gives both paths.
    #[test]
    fn batch_step_dict_content_matches_the_single_step_dict() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let single = base_dwelling(py);
            let batched = base_dwelling(py);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let plan = batched
                .bind(py)
                .borrow()
                .observation_plan(vec!["total_power_w".to_string()])
                .expect("the plan builds");
            let plan = Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);

            // The same action both paths step under: the single path clips
            // and queues it itself (the batch path does the same inside).
            let values = clip_action_py(&single.bind(py).borrow(), vec![21.0], layout.clone())
                .expect("the clip runs");
            let signal = ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(values[0]),
                cooling_setpoint_c: None,
                deadband_c: None,
            };
            single
                .bind(py)
                .borrow()
                .apply_control("Gas Furnace".to_string(), &PyControlSignal { signal }, None)
                .expect("the control applies");
            let single_dict = single
                .bind(py)
                .borrow_mut()
                .step(py, None)
                .expect("the single step runs");

            let rows = batch_step_py(
                py,
                vec![batched.clone_ref(py)],
                Some(actions_array(py, &[&[21.0]]).bind(py)),
                vec![plan],
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                true,
            )
            .expect("the batch step runs");
            let batch_dict = rows[0]
                .bind(py)
                .get_item("step")
                .expect("the row carries a step dict")
                .cast_into::<PyDict>()
                .expect("the step is a dict");

            let single_dict = single_dict
                .into_bound(py)
                .cast_into::<PyDict>()
                .expect("the step is a dict");
            let single_keys: Vec<String> = single_dict
                .iter()
                .map(|(k, _)| k.extract::<String>().expect("the keys are strings"))
                .collect();
            let batch_keys: Vec<String> = batch_dict
                .iter()
                .map(|(k, _)| k.extract::<String>().expect("the keys are strings"))
                .collect();
            assert_eq!(single_keys, batch_keys, "the same keys in the same order");
            assert_eq!(
                single_dict.repr().expect("repr").to_string_lossy(),
                batch_dict.repr().expect("repr").to_string_lossy(),
                "the step dicts are byte-identical: keys, values and order"
            );
        });
    }

    /// The batch's own stepable fixture set: `n_envs` base.xml dwellings,
    /// a heating and a cooling setpoint column on the furnace, bounds
    /// (-50, 80) on both columns, and a zeroed `(n_envs, 1)` observation
    /// buffer.
    struct SetpointBatch {
        dwellings: Vec<Py<PyDwelling>>,
        layout: Vec<(String, String)>,
        signal_types: HashMap<String, String>,
        plans: Vec<Py<PyObservationPlan>>,
        buffer: Py<PyAny>,
    }

    fn setpoint_batch(py: Python<'_>, n_envs: usize) -> SetpointBatch {
        let dwellings: Vec<Py<PyDwelling>> = (0..n_envs).map(|_| base_dwelling(py)).collect();
        let layout = vec![
            ("Gas Furnace".to_string(), "heating_setpoint_c".to_string()),
            ("Gas Furnace".to_string(), "cooling_setpoint_c".to_string()),
        ];
        let mut signal_types = HashMap::new();
        signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
        let plans: Vec<Py<PyObservationPlan>> = dwellings
            .iter()
            .map(|dwelling| {
                let plan = dwelling
                    .bind(py)
                    .borrow()
                    .observation_plan(vec!["total_power_w".to_string()])
                    .expect("the plan builds");
                Py::new(py, plan).expect("the plan wraps")
            })
            .collect();
        let buffer = numpy::PyArray2::<f64>::zeros(py, (n_envs, 1), false);
        SetpointBatch {
            dwellings,
            layout,
            signal_types,
            plans,
            buffer: buffer.into_any().unbind(),
        }
    }

    /// A buffer with the right item count and the wrong declared shape is
    /// refused at the boundary, naming the expected and the received
    /// shape. The batch reads the buffer in flat row-major order as
    /// `(n_envs, action_width)` rows, so four floats declared
    /// `(1, 4)` for a `(2, 2)` contract would apply both rows' setpoints
    /// to environment 0 and leave environment 1 uncontrolled, with no
    /// diagnostic. A refused call reaches no dwelling.
    #[test]
    fn an_action_buffer_with_the_wrong_declared_shape_is_refused() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let batch = setpoint_batch(py, 2);

            // Four floats for a (2, 2) contract, declared (1, 4): the
            // accepted-at-the-parent reshape.
            let actions = actions_array(py, &[&[21.0, 24.0, 20.0, 25.0]]);
            let err = batch_step_py(
                py,
                batch.dwellings,
                Some(actions.bind(py)),
                batch.plans,
                batch.layout,
                batch.signal_types,
                vec![(-50.0, 80.0), (-50.0, 80.0)],
                batch.buffer.bind(py),
                false,
            )
            .expect_err("a wrong-shaped buffer is refused, not read flat");
            assert!(err.is_instance_of::<PyValueError>(py));
            let message = err.value(py).to_string();
            assert!(
                message.contains("[2, 2]") && message.contains("[1, 4]"),
                "the error names the expected and the received shape: {message}"
            );
        });
    }

    /// The transposed batch is refused. A caller whose rows are the
    /// contract's columns hands over a contiguous buffer of the same six
    /// floats with the dimensions swapped; read in flat row-major order,
    /// every action lands on the wrong dwelling, interpreting
    /// a transposed two-column batch as inverted and narrow setpoint
    /// pairs that each dispatch with a warning while the call returns Ok. The error
    /// names the expected and the received shape. A square batch's
    /// transpose carries the expected declared shape, and no boundary
    /// check can refuse it: its wrongness is the values', not the
    /// buffer's. The shape contract pins every non-square transpose, a
    /// fleet's common shape.
    #[test]
    fn a_transposed_action_buffer_is_refused() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let batch = setpoint_batch(py, 3);

            // The intended matrix is (3, 2), rows (21, 24), (20, 25) and
            // (21, 24). The transposed buffer is (2, 3), the same six
            // floats column by column.
            let actions = actions_array(py, &[&[21.0, 20.0, 21.0], &[24.0, 25.0, 24.0]]);
            let err = batch_step_py(
                py,
                batch.dwellings,
                Some(actions.bind(py)),
                batch.plans,
                batch.layout,
                batch.signal_types,
                vec![(-50.0, 80.0), (-50.0, 80.0)],
                batch.buffer.bind(py),
                false,
            )
            .expect_err("a transposed buffer is refused, not read flat");
            assert!(err.is_instance_of::<PyValueError>(py));
            let message = err.value(py).to_string();
            assert!(
                message.contains("[3, 2]") && message.contains("[2, 3]"),
                "the error names the expected and the received shape: {message}"
            );
        });
    }

    /// The panic that poisons the lock is the fatal classification's own
    /// case: a step panic unwinds through the dwelling's MutexGuard, the
    /// batch's panic branch reads the poisoned lock, and the row ends the
    /// environment with `info["dwelling_fatal"]`. A regression that
    /// reported the poisoned lock non-fatal fails this pin.
    #[test]
    fn a_panic_that_poisons_the_lock_is_flagged_dwelling_fatal() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let plan = dwelling
                .bind(py)
                .borrow()
                .observation_plan(vec!["total_power_w".to_string()])
                .expect("the plan builds");
            let plan = Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);

            crate::py_dwelling::TEST_STEP_PANIC.store(true, Ordering::SeqCst);
            let actions = actions_array(py, &[&[21.0]]);
            let result = batch_step_py(
                py,
                vec![dwelling.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            );
            crate::py_dwelling::TEST_STEP_PANIC.store(false, Ordering::SeqCst);
            let rows = result.expect("the batch step itself runs");

            assert!(
                dwelling.bind(py).borrow().poisoned.load(Ordering::SeqCst),
                "the panic marked the dwelling poisoned"
            );
            let info = rows[0]
                .bind(py)
                .get_item("info")
                .expect("the row carries info")
                .cast_into::<PyDict>()
                .expect("info is a dict");
            assert!(
                info.get_item("dwelling_fatal")
                    .expect("info reads")
                    .is_some(),
                "a panic that poisoned the lock is a permanent failure: the row \
                 carries dwelling_fatal, a regression to fatal: false fails here"
            );
            let error_msg: String = info
                .get_item("error_msg")
                .expect("info reads")
                .expect("the failed step's info carries error_msg")
                .extract()
                .expect("the error message is a string");
            assert!(
                error_msg.starts_with("HARES internal panic: ")
                    && error_msg.contains("injected step panic while the dwelling's lock is held"),
                "the error is the panic's own, enriched: {error_msg}"
            );
            let exception = info
                .get_item("step_exception")
                .expect("info reads")
                .expect("the failed row carries step_exception");
            assert!(
                exception.is_instance_of::<PyRuntimeError>(),
                "a message-only panic failure carries a RuntimeError step_exception"
            );
            let terminated: bool = rows[0]
                .bind(py)
                .get_item("terminated")
                .and_then(|v| v.extract())
                .expect("terminated is a bool");
            assert!(terminated, "the poisoned dwelling ends the environment");
        });
    }

    /// Set the test-only step-failure injection (`None` clears it): the
    /// message the next detached batch step returns as a non-fatal failure.
    fn inject_step_failure(msg: Option<String>) {
        *crate::py_dwelling::TEST_STEP_FAILURE
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = msg;
    }

    /// The batch's action buffer: one C-contiguous row per environment,
    /// the `(n_envs, width)` float64 array the extension reads in place.
    fn actions_array(py: Python<'_>, rows: &[&[f64]]) -> Py<PyAny> {
        let width = rows.first().map_or(0, |row| row.len());
        let flat: Vec<f64> = rows.iter().flat_map(|row| row.iter().copied()).collect();
        let array = numpy::PyArray1::<f64>::from_slice(py, &flat)
            .reshape([rows.len(), width])
            .expect("the rows are rectangular");
        array.into_any().unbind()
    }

    /// A stepable base.xml dwelling for the batch health tests.
    fn base_dwelling(py: Python<'_>) -> Py<PyDwelling> {
        base_dwelling_with_duration(py, 600)
    }

    /// The same base.xml dwelling over a caller's episode length: the
    /// allocation measurement's longer episode keeps every hand-run call a
    /// real step rather than the run-end failure path.
    fn base_dwelling_with_duration(py: Python<'_>, duration_s: i64) -> Py<PyDwelling> {
        use std::path::PathBuf;

        let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        root.push("../..");
        let sim_config = crate::py_config::PySimulationConfig::new(
            "2019-01-01T00:00:00",
            crate::py_config::WholeSeconds(duration_s),
            crate::py_config::WholeSeconds(60),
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
            crate::py_config::PyWarmupArg::Absent,
            "hour24",
            "typical",
            None,
            false,
            hares_input::PhysicsProfile::DEFAULT_LABEL,
            None,
        )
        .expect("the sim config builds");
        let mut dwelling = PyDwelling::from_hpxml(
            &py.get_type::<PyDwelling>(),
            PyString::new(
                py,
                root.join("tests/fixtures/hpxml/ochre_samples/base.xml")
                    .to_str()
                    .expect("utf8"),
            )
            .as_any(),
            Some(
                PyString::new(
                    py,
                    root.join("data/examples/BEopt_example_schedule.csv")
                        .to_str()
                        .expect("utf8"),
                )
                .as_any(),
            ),
            PyString::new(
                py,
                root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
                    .to_str()
                    .expect("utf8"),
            )
            .as_any(),
            sim_config,
            0,
            Some(
                PyString::new(
                    py,
                    root.join("python/hares/defaults").to_str().expect("utf8"),
                )
                .as_any(),
            ),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("base.xml must load");
        dwelling.initialize().expect("initialize must succeed");
        Py::new(py, dwelling).expect("the dwelling wraps")
    }

    /// Each dwelling's run health records its own action's clamps: the first
    /// row's 100.0 is above the 80.0 bound and counts, the second row's 20.0
    /// is inside and does not. In every build.
    #[test]
    fn batch_step_records_clamped_actions() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let first = base_dwelling(py);
            let second = base_dwelling(py);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());

            let plans: Vec<Py<PyObservationPlan>> = [&first, &second]
                .into_iter()
                .map(|dwelling| {
                    let plan = dwelling
                        .bind(py)
                        .borrow()
                        .observation_plan(vec!["total_power_w".to_string()])
                        .expect("the plan builds");
                    Py::new(py, plan).expect("the plan wraps")
                })
                .collect();
            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);

            let actions = actions_array(py, &[&[100.0], &[20.0]]);
            batch_step_py(
                py,
                vec![first.clone_ref(py), second.clone_ref(py)],
                Some(actions.bind(py)),
                plans,
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            )
            .expect("the batch step must run");

            let first_clamped = first
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            let second_clamped = second
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            assert_eq!(first_clamped, 1, "the 100.0 action is one clamped value");
            assert_eq!(second_clamped, 0, "the in-bounds action clamps nothing");
        });
    }

    /// A step whose observation read fails ends that environment with its
    /// error: `terminated=True`, `info["error_msg"]` holding the error and
    /// its row of the buffer NaN, while the other environment steps
    /// normally. The fault is the test-only switch in the batch's one
    /// observation wrapper, naming the environment index to fail; no
    /// substitute vector is produced.
    #[test]
    fn observation_failure_terminates_the_environment() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let first = base_dwelling(py);
            let second = base_dwelling(py);
            let fields = vec!["total_power_w".to_string()];
            let plans: Vec<Py<PyObservationPlan>> =
                vec![first.bind(py).borrow(), second.bind(py).borrow()]
                    .into_iter()
                    .map(|dwelling| {
                        let plan = dwelling
                            .observation_plan(fields.clone())
                            .expect("the plan builds");
                        Py::new(py, plan).expect("the plan wraps")
                    })
                    .collect();

            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());

            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);

            TEST_OBSERVATION_FAULT.store(0, Ordering::Relaxed);
            let actions = actions_array(py, &[&[20.0], &[20.0]]);
            let result = batch_step_py(
                py,
                vec![first.clone_ref(py), second.clone_ref(py)],
                Some(actions.bind(py)),
                plans,
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            );
            TEST_OBSERVATION_FAULT.store(usize::MAX, Ordering::Relaxed);
            let rows = result.expect("the batch step itself runs");

            let terminated: Vec<bool> = rows
                .iter()
                .map(|row| {
                    row.bind(py)
                        .get_item("terminated")
                        .and_then(|v| v.extract())
                        .expect("terminated is a bool")
                })
                .collect();
            assert!(terminated[0], "the failed observation ends environment 0");
            assert!(!terminated[1], "environment 1 steps normally");

            let error_msg: String = rows[0]
                .bind(py)
                .get_item("info")
                .and_then(|info| info.get_item("error_msg"))
                .and_then(|v| v.extract())
                .expect("the failed environment's info carries its error");
            assert!(
                error_msg.contains("injected observation fault for environment 0"),
                "the error names the environment: {error_msg}"
            );
            let exception = rows[0]
                .bind(py)
                .get_item("info")
                .and_then(|info| info.get_item("step_exception"))
                .expect("the failed row carries step_exception");
            assert!(
                exception.is_instance_of::<PyRuntimeError>(),
                "the injected observation fault is message-only, so its \
                 step_exception is a RuntimeError"
            );

            let read = buffer.readonly();
            let view = read.as_array();
            assert!(
                view[[0, 0]].is_nan(),
                "the failed environment's row is NaN, got {}",
                view[[0, 0]]
            );
            assert!(
                view[[1, 0]].is_finite(),
                "the stepping environment's row is a real observation"
            );
        });
    }

    /// A native step failure's row carries the mapped Python exception the
    /// single-dwelling path raises under `info["step_exception"]`: stepping
    /// a dwelling past its configured end yields a `HaresSimulationError`,
    /// and the row's `error_msg` is that exception's own message. A native
    /// row whose `step_exception` is missing or a bare `RuntimeError` fails
    /// this pin.
    #[test]
    fn a_native_step_failure_carries_its_mapped_step_exception() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let short = base_dwelling_with_duration(py, 120);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let plan = short
                .bind(py)
                .borrow()
                .observation_plan(vec!["total_power_w".to_string()])
                .expect("the plan builds");
            let plan = Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
            let actions = actions_array(py, &[&[21.0]]);

            // Two 60 s steps fill the 120 s episode; the third is past its
            // end.
            for _ in 0..2 {
                batch_step_py(
                    py,
                    vec![short.clone_ref(py)],
                    Some(actions.bind(py)),
                    vec![plan.clone_ref(py)],
                    layout.clone(),
                    signal_types.clone(),
                    vec![(-50.0, 80.0)],
                    buffer.as_any(),
                    false,
                )
                .expect("the in-episode steps run");
            }
            let rows = batch_step_py(
                py,
                vec![short.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            )
            .expect("the batch step itself runs");

            let info = rows[0]
                .bind(py)
                .get_item("info")
                .expect("the row carries info")
                .cast_into::<PyDict>()
                .expect("info is a dict");
            let exception = info
                .get_item("step_exception")
                .expect("info reads")
                .expect("the failed row carries step_exception");
            assert!(
                exception.is_instance_of::<crate::py_dwelling::HaresSimulationError>(),
                "the native failure maps to the single-dwelling path's exception: {exception}"
            );
            let error_msg: String = info
                .get_item("error_msg")
                .expect("info reads")
                .expect("the failed row carries error_msg")
                .extract()
                .expect("error_msg is a string");
            assert_eq!(
                error_msg,
                exception.str().expect("str").to_string_lossy(),
                "the row's error_msg is the mapped exception's own message"
            );
        });
    }

    /// A nonterminal native failure's row does not adopt an unrelated host
    /// exception recorded on the dwelling: the row carries the mapped native
    /// exception, not the stale custom one. A regression that reads the slot
    /// unconditionally fails this pin.
    #[test]
    fn a_native_failure_does_not_adopt_a_stale_recorded_exception() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let short = base_dwelling_with_duration(py, 120);
            // Isolate the row mapping with an unrelated recording already
            // present; the behavioural batch tests drive the real refusal
            // sequences that must leave no such recording behind.
            crate::py_bridge::record_py_error(
                &short.bind(py).borrow().equipment_errors,
                pyo3::exceptions::PyKeyError::new_err("stale host failure"),
            );
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let plan = short
                .bind(py)
                .borrow()
                .observation_plan(vec!["total_power_w".to_string()])
                .expect("the plan builds");
            let plan = Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
            let actions = actions_array(py, &[&[21.0]]);

            for _ in 0..2 {
                batch_step_py(
                    py,
                    vec![short.clone_ref(py)],
                    Some(actions.bind(py)),
                    vec![plan.clone_ref(py)],
                    layout.clone(),
                    signal_types.clone(),
                    vec![(-50.0, 80.0)],
                    buffer.as_any(),
                    false,
                )
                .expect("the in-episode steps run");
            }
            let rows = batch_step_py(
                py,
                vec![short.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            )
            .expect("the batch step itself runs");

            let exception = rows[0]
                .bind(py)
                .get_item("info")
                .and_then(|info| info.get_item("step_exception"))
                .expect("the failed row carries step_exception");
            assert!(
                exception.is_instance_of::<crate::py_dwelling::HaresSimulationError>(),
                "a native failure maps its own error, not the stale recorded one: {exception}"
            );
        });
    }

    /// The prefix-collision witness: a step failure is classified by its
    /// typed flag, never by its message's text. The injected failure is a
    /// transient step failure whose message carries the fatal sentinel's own
    /// text; the batch must end the environment for the failure while
    /// reporting it non-fatal, because the dwelling is not poisoned. A
    /// classification that reads the message flags it fatal.
    #[test]
    fn a_transient_failure_whose_message_carries_the_fatal_sentinel_is_not_flagged_fatal() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let plan = dwelling
                .bind(py)
                .borrow()
                .observation_plan(vec!["total_power_w".to_string()])
                .expect("the plan builds");
            let plan = Py::new(py, plan).expect("the plan wraps");
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);

            // The message below is the fatal messages' own leading text
            // (py_dwelling's FATAL_DWELLING_PREFIX) followed by ordinary
            // transient-failure wording: the collision the string-sniffing
            // classification misread as a poisoned dwelling.
            let injected = "[FATAL_DWELLING] transient failure: the furnace \
                            refused the signal"
                .to_string();
            inject_step_failure(Some(injected.clone()));
            let actions = actions_array(py, &[&[21.0]]);
            let result = batch_step_py(
                py,
                vec![dwelling.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                false,
            );
            inject_step_failure(None);
            let rows = result.expect("the batch step itself runs");

            let info = rows[0]
                .bind(py)
                .get_item("info")
                .expect("the row carries info")
                .cast_into::<PyDict>()
                .expect("info is a dict");
            assert!(
                info.get_item("dwelling_fatal")
                    .expect("info reads")
                    .is_none(),
                "a transient failure whose message carries the fatal sentinel's \
                 text must not be flagged dwelling_fatal: the classification \
                 reads the failure's typed flag, never its message"
            );
            assert!(
                info.get_item("error").expect("info reads").is_some(),
                "the failure is still surfaced as a step error"
            );
            let error_msg: String = info
                .get_item("error_msg")
                .expect("info reads")
                .expect("the failed step's info carries error_msg")
                .extract()
                .expect("the error message is a string");
            assert_eq!(error_msg, injected);
            let exception = info
                .get_item("step_exception")
                .expect("info reads")
                .expect("the failed row carries step_exception");
            assert!(
                exception.is_instance_of::<PyRuntimeError>(),
                "the injected message-only failure carries a RuntimeError step_exception"
            );
            let terminated: bool = rows[0]
                .bind(py)
                .get_item("terminated")
                .and_then(|v| v.extract())
                .expect("terminated is a bool");
            assert!(terminated, "the failed step ends the environment");
        });
    }

    /// The single-dwelling clip path returns the clamped values and records
    /// the count on the dwelling's run health, in every build.
    #[test]
    fn clip_action_records_and_returns_clamped_values() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let bound_dwelling = base_dwelling(py);
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];

            let bound_ref = bound_dwelling.bind(py).borrow();
            let values =
                clip_action_py(&bound_ref, vec![100.0], layout.clone()).expect("the clip must run");
            assert_eq!(values, vec![80.0]);
            let clamped = bound_dwelling
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            assert_eq!(clamped, 1, "the clip records one clamped value");

            let dwelling_ref = dwelling.bind(py).borrow();
            let untouched =
                clip_action_py(&dwelling_ref, vec![20.0], layout).expect("the clip must run");
            assert_eq!(untouched, vec![20.0]);
            let untouched_clamped = dwelling
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            assert_eq!(untouched_clamped, 0, "an in-bounds action clamps nothing");
        });
    }

    /// A non-finite action on the single-dwelling clip path is a refused
    /// call, the batch path's semantics: the error is typed, and the
    /// dwelling's run health records nothing.
    #[test]
    fn clip_action_refuses_a_non_finite_action() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            for raw in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let dwelling = base_dwelling(py);
                let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
                let err = clip_action_py(&dwelling.bind(py).borrow(), vec![raw], layout)
                    .expect_err("a non-finite action is refused");
                assert!(err.is_instance_of::<PyValueError>(py));
                let message = err.value(py).to_string();
                assert!(message.contains("not finite"), "{raw}: {message}");

                let clamped = dwelling
                    .bind(py)
                    .borrow()
                    .acquire_string()
                    .expect("not poisoned")
                    .health()
                    .clamped_actions;
                assert_eq!(clamped, 0, "a refused call records nothing");
            }
        });
    }

    /// The exposed bounds table and the lookup agree: every named field
    /// returns its own entry's bounds, case-insensitively, and a field
    /// neither names falls through to the broad bounds.
    #[test]
    fn field_bounds_table_and_lookup_agree() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !action_field_bounds_entries().is_empty(),
            "the table is not empty"
        );
        for (field, bounds) in action_field_bounds_entries() {
            assert_eq!(action_field_bounds(field), *bounds, "{field}");
            assert_eq!(
                action_field_bounds(&field.to_uppercase()),
                *bounds,
                "{field}"
            );
        }
        assert_eq!(action_field_bounds("mystery_field"), (-1.0e6, 1.0e6));
    }

    /// The thin Python schema wrappers delegate to the canonical core:
    /// inference, discrete validation, and strict signal building all map
    /// core errors to `ValueError`.
    #[test]
    fn schema_helper_wrappers_delegate_to_the_core() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            assert_eq!(
                infer_signal_type_py(vec!["reactive_power_var".to_string()]).unwrap(),
                "ReactiveSetpoint"
            );
            let err =
                validate_discrete_action_py("ModeOverride", "mode", 2.5, None, None).unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py)
                    .to_string()
                    .contains("must be an exact integer"),
                "{}",
                err.value(py)
            );

            let values = PyDict::new(py);
            values.set_item("active_power_w", 100.0).unwrap();
            values.set_item("min_soc", 0.1).unwrap();
            let signal = build_control_signal_py(
                "PowerSetpoint",
                values.as_any().cast::<PyMapping>().unwrap(),
            )
            .unwrap();
            assert_eq!(
                signal.signal,
                ControlSignal::PowerSetpoint {
                    active_power_w: 100.0,
                    reactive_power_var: None,
                    min_soc: Some(0.1),
                    max_soc: None,
                }
            );
            let values = PyDict::new(py);
            values.set_item("reactive_power_var", 1.0).unwrap();
            let err = build_control_signal_py(
                "PowerSetpoint",
                values.as_any().cast::<PyMapping>().unwrap(),
            )
            .unwrap_err();
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py).to_string().contains("active_power_w"),
                "{}",
                err.value(py)
            );
        });
    }

    // -----------------------------------------------------------------------
    // The planned batch path (`ActionPlan` + `batch_step_with_plan`)
    // -----------------------------------------------------------------------

    /// The setpoint plan's compiled form, built through the same
    /// `ActionPlan::compile` the Python `ActionPlan` constructor uses.
    fn setpoint_plan(layout: Vec<(String, String)>, bounds: Vec<(f64, f64)>) -> ActionPlan {
        let mut signal_types = HashMap::new();
        signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
        ActionPlan::compile(&layout, &signal_types, &bounds).expect("the plan compiles")
    }

    fn setpoint_observation_plan(
        py: Python<'_>,
        dwelling: &Py<PyDwelling>,
    ) -> Py<PyObservationPlan> {
        let plan = dwelling
            .bind(py)
            .borrow()
            .observation_plan(vec!["total_power_w".to_string()])
            .expect("the plan builds");
        Py::new(py, plan).expect("the plan wraps")
    }

    /// The observation buffer as bit patterns, so a NaN row still compares
    /// bitwise.
    fn buffer_bits(buffer: &Bound<'_, numpy::PyArray2<f64>>) -> Vec<u64> {
        buffer
            .readonly()
            .as_slice()
            .expect("the buffer is contiguous")
            .iter()
            .map(|value| value.to_bits())
            .collect()
    }

    /// One planned batch run under a dedicated `n_threads` Rayon pool,
    /// returning the observation bits and each row's `repr`.
    fn run_planned_batch(
        n_envs: usize,
        include_step_dict: bool,
        n_threads: usize,
    ) -> (Vec<u64>, Vec<String>) {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(n_threads)
            .build()
            .expect("the pool builds");
        pool.install(|| {
            Python::attach(|py| {
                let dwellings: Vec<Py<PyDwelling>> =
                    (0..n_envs).map(|_| base_dwelling(py)).collect();
                let plans: Vec<Py<PyObservationPlan>> = dwellings
                    .iter()
                    .map(|dwelling| setpoint_observation_plan(py, dwelling))
                    .collect();
                let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
                let plan = Py::new(
                    py,
                    PyActionPlan {
                        plan: Arc::new(setpoint_plan(layout.clone(), vec![(-50.0, 80.0)])),
                    },
                )
                .expect("the plan wraps");
                let actions = actions_array(py, &vec![&[21.0][..]; n_envs]);
                let buffer = numpy::PyArray2::<f64>::zeros(py, (n_envs, 1), false);
                let rows = batch_step_with_plan_py(
                    py,
                    dwellings,
                    Some(actions.bind(py)),
                    plans,
                    plan.bind(py).borrow(),
                    buffer.as_any(),
                    include_step_dict,
                )
                .expect("the planned batch runs");
                let bits = buffer_bits(&buffer);
                let reprs = rows
                    .iter()
                    .map(|row| {
                        row.bind(py)
                            .repr()
                            .expect("repr")
                            .to_string_lossy()
                            .to_string()
                    })
                    .collect();
                (bits, reprs)
            })
        })
    }

    /// One legacy batch run on the default pool, returning the observation
    /// bits and each row's `repr`.
    fn run_legacy_batch(n_envs: usize, include_step_dict: bool) -> (Vec<u64>, Vec<String>) {
        Python::attach(|py| {
            let dwellings: Vec<Py<PyDwelling>> = (0..n_envs).map(|_| base_dwelling(py)).collect();
            let plans: Vec<Py<PyObservationPlan>> = dwellings
                .iter()
                .map(|dwelling| setpoint_observation_plan(py, dwelling))
                .collect();
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let actions = actions_array(py, &vec![&[21.0][..]; n_envs]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (n_envs, 1), false);
            let rows = batch_step_py(
                py,
                dwellings,
                Some(actions.bind(py)),
                plans,
                layout,
                signal_types,
                vec![(-50.0, 80.0)],
                buffer.as_any(),
                include_step_dict,
            )
            .expect("the legacy batch runs");
            let bits = buffer_bits(&buffer);
            let reprs = rows
                .iter()
                .map(|row| {
                    row.bind(py)
                        .repr()
                        .expect("repr")
                        .to_string_lossy()
                        .to_string()
                })
                .collect();
            (bits, reprs)
        })
    }

    /// The deterministic reference: step every dwelling serially through the
    /// compiled plan and read its observation, with no Rayon involvement.
    fn run_reference_batch(n_envs: usize) -> Vec<u64> {
        Python::attach(|py| {
            let dwellings: Vec<Py<PyDwelling>> = (0..n_envs).map(|_| base_dwelling(py)).collect();
            let plans: Vec<Py<PyObservationPlan>> = dwellings
                .iter()
                .map(|dwelling| setpoint_observation_plan(py, dwelling))
                .collect();
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let compiled = setpoint_plan(layout, vec![(-50.0, 80.0)]);
            let mut observations = vec![0.0f64; n_envs];
            let mut prepared = PreparedActionRow::new();
            for (idx, dwelling) in dwellings.iter().enumerate() {
                let raw = vec![21.0f64];
                let dwelling_ref = dwelling.bind(py).borrow();
                let mut guard = dwelling_ref.acquire().expect("not poisoned");
                let clamped = compiled
                    .prepare_row(&raw, &mut prepared)
                    .expect("the row prepares");
                guard
                    .record_clamped_actions(clamped)
                    .expect("the record lands");
                compiled
                    .try_for_each_signal(&prepared, |equipment, signal| {
                        guard.apply_control_validated_arc(Arc::clone(equipment), signal, None)
                    })
                    .expect("the signals apply");
                guard.step().expect("the step runs");
                let plan = Arc::clone(&plans[idx].bind(py).borrow().plan);
                guard
                    .observe_into(&plan, &mut observations[idx..idx + 1])
                    .expect("the observation reads");
            }
            observations.iter().map(|value| value.to_bits()).collect()
        })
    }

    /// The Python-facing constructor validates the layout and rejects a
    /// duplicate field with `ValueError`.
    #[test]
    fn action_plan_constructor_validates_the_layout() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let cls = py.get_type::<PyActionPlan>();
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let duplicate = vec![
                ("Gas Furnace".to_string(), "heat_c".to_string()),
                ("Gas Furnace".to_string(), "HEAT_C".to_string()),
            ];
            let err = cls
                .call1((
                    duplicate,
                    signal_types.clone(),
                    vec![(-50.0, 80.0), (-50.0, 80.0)],
                ))
                .expect_err("a case-variant duplicate is refused");
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py)
                    .to_string()
                    .contains("duplicate action layout entries")
            );

            let plan = cls
                .call1((
                    vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                    signal_types,
                    vec![(-50.0, 80.0)],
                ))
                .expect("a valid layout compiles");
            let n_actions: usize = plan.getattr("n_actions").unwrap().extract().unwrap();
            assert_eq!(n_actions, 1);
            let layout: Vec<(String, String)> = plan.getattr("layout").unwrap().extract().unwrap();
            assert_eq!(
                layout,
                vec![("Gas Furnace".to_string(), "heat_c".to_string())]
            );
            assert_eq!(
                plan.repr().unwrap().to_string_lossy(),
                "ActionPlan(n_actions=1)"
            );
        });
    }

    /// A repeated dwelling handle is refused before any lock, naming the
    /// unique-handle precondition.
    #[test]
    fn batch_step_with_plan_refuses_duplicate_dwelling_handles() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let plan = setpoint_observation_plan(py, &dwelling);
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            let actions = actions_array(py, &[&[21.0], &[21.0]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);
            let err = batch_step_with_plan_py(
                py,
                vec![dwelling.clone_ref(py), dwelling.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan.clone_ref(py), plan],
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect_err("a repeated handle is refused");
            assert!(err.is_instance_of::<PyValueError>(py));
            assert!(
                err.value(py)
                    .to_string()
                    .contains("unique dwelling handles")
            );
        });
    }

    /// A dwelling whose health policy sets a clamped-action limit is refused
    /// before any lock, directing the caller to the legacy path.
    #[test]
    fn batch_step_with_plan_refuses_a_clamped_action_limit() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            dwelling
                .bind(py)
                .borrow_mut()
                .config
                .settings
                .sim_config
                .health_policy
                .max_clamped_actions = Some(10);
            let plan = setpoint_observation_plan(py, &dwelling);
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            let actions = actions_array(py, &[&[21.0]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
            let err = batch_step_with_plan_py(
                py,
                vec![dwelling],
                Some(actions.bind(py)),
                vec![plan],
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect_err("a clamped-action limit is refused");
            assert!(err.is_instance_of::<PyValueError>(py));
            let message = err.value(py).to_string();
            assert!(message.contains("max_clamped_actions") && message.contains("batch_step"));
        });
    }

    /// Phase 1 validates every environment before any mutation and selects
    /// the lowest-index error: environment 0's missing target wins over
    /// environment 1's non-finite action.
    #[test]
    fn batch_step_with_plan_reports_the_lowest_index_error_first() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let first = base_dwelling(py);
            first
                .bind(py)
                .borrow_mut()
                .remove_equipment("Gas Furnace")
                .expect("the furnace is removed");
            let second = base_dwelling(py);
            let plans = vec![
                setpoint_observation_plan(py, &first),
                setpoint_observation_plan(py, &second),
            ];
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            let actions = actions_array(py, &[&[21.0], &[f64::NAN]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);
            let err = batch_step_with_plan_py(
                py,
                vec![first, second],
                Some(actions.bind(py)),
                plans,
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect_err("the lowest-index error is reported");
            assert!(err.is_instance_of::<PyValueError>(py));
            let message = err.value(py).to_string();
            assert!(
                message.contains("not found"),
                "environment 0's missing target wins over environment 1's NaN: {message}"
            );
        });
    }

    /// An equipment removed after the plan was compiled is refused by Phase
    /// 1's queue-time acceptance, before any step.
    #[test]
    fn batch_step_with_plan_refuses_equipment_removed_after_the_plan() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let plan = setpoint_observation_plan(py, &dwelling);
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            dwelling
                .bind(py)
                .borrow_mut()
                .remove_equipment("Gas Furnace")
                .expect("the furnace is removed");
            let actions = actions_array(py, &[&[21.0]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
            let err = batch_step_with_plan_py(
                py,
                vec![dwelling.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect_err("the removed target is refused");
            assert!(err.value(py).to_string().contains("not found"));
            assert_eq!(
                dwelling
                    .bind(py)
                    .borrow()
                    .telemetry()
                    .expect("telemetry")
                    .timestep_index(),
                0,
                "a refused row steps no dwelling"
            );
        });
    }

    /// A step panic under the planned path poisons the dwelling and is
    /// reported as a fatal row, exactly as the legacy path.
    #[test]
    fn batch_step_with_plan_classifies_a_step_panic_as_fatal() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let dwelling = base_dwelling(py);
            let plan = setpoint_observation_plan(py, &dwelling);
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            let actions = actions_array(py, &[&[21.0]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
            crate::py_dwelling::TEST_STEP_PANIC.store(true, Ordering::SeqCst);
            let result = batch_step_with_plan_py(
                py,
                vec![dwelling.clone_ref(py)],
                Some(actions.bind(py)),
                vec![plan],
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            );
            crate::py_dwelling::TEST_STEP_PANIC.store(false, Ordering::SeqCst);
            let rows = result.expect("the planned batch runs");
            assert!(dwelling.bind(py).borrow().poisoned.load(Ordering::SeqCst));
            let info = rows[0]
                .bind(py)
                .get_item("info")
                .expect("the row carries info")
                .cast_into::<PyDict>()
                .expect("info is a dict");
            assert!(
                info.get_item("dwelling_fatal")
                    .expect("info reads")
                    .is_some(),
                "a poisoning panic is a fatal row"
            );
            assert!(
                buffer_bits(&buffer)
                    .iter()
                    .all(|bits| f64::from_bits(*bits).is_nan()),
                "a poisoned row ends the environment NaN: the last observation cannot be read"
            );
        });
    }

    /// Neither no-action form is caller input: neither records a clamp nor
    /// makes the finished run non-replayable.
    #[test]
    fn batch_step_with_plan_without_actions_preserves_replayability() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            for empty_action_buffer in [false, true] {
                let dwelling = base_dwelling(py);
                let observation_plan = setpoint_observation_plan(py, &dwelling);
                let compiled = if empty_action_buffer {
                    ActionPlan::compile(&[], &HashMap::new(), &[]).expect("the empty plan compiles")
                } else {
                    setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heat_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )
                };
                let action_plan = Py::new(
                    py,
                    PyActionPlan {
                        plan: Arc::new(compiled),
                    },
                )
                .expect("the plan wraps");
                let actions = empty_action_buffer.then(|| actions_array(py, &[&[]]));
                let buffer = numpy::PyArray2::<f64>::zeros(py, (1, 1), false);
                batch_step_with_plan_py(
                    py,
                    vec![dwelling.clone_ref(py)],
                    actions.as_ref().map(|actions| actions.bind(py)),
                    vec![observation_plan],
                    action_plan.bind(py).borrow(),
                    buffer.as_any(),
                    false,
                )
                .expect("the no-action batch runs");

                let result = dwelling
                    .bind(py)
                    .borrow_mut()
                    .finish(py)
                    .expect("the run finishes");
                assert!(
                    result.inner.provenance.replay_blockers.is_empty(),
                    "empty_action_buffer={empty_action_buffer}: no actions must not record external input"
                );
            }
        });
    }

    /// The planned path records each dwelling's own clamp count on its run
    /// health, exactly as the legacy path: the 100.0 action is one clamped
    /// value on the first dwelling, the in-bounds 20.0 clamps nothing on the
    /// second.
    #[test]
    fn batch_step_with_plan_records_clamped_actions() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Python::attach(|py| {
            let first = base_dwelling(py);
            let second = base_dwelling(py);
            let plans = vec![
                setpoint_observation_plan(py, &first),
                setpoint_observation_plan(py, &second),
            ];
            let action_plan = Py::new(
                py,
                PyActionPlan {
                    plan: Arc::new(setpoint_plan(
                        vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())],
                        vec![(-50.0, 80.0)],
                    )),
                },
            )
            .expect("the plan wraps");
            let actions = actions_array(py, &[&[100.0], &[20.0]]);
            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);
            batch_step_with_plan_py(
                py,
                vec![first.clone_ref(py), second.clone_ref(py)],
                Some(actions.bind(py)),
                plans,
                action_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect("the planned batch runs");

            let first_clamped = first
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            let second_clamped = second
                .bind(py)
                .borrow()
                .acquire_string()
                .expect("not poisoned")
                .health()
                .clamped_actions;
            assert_eq!(first_clamped, 1, "the 100.0 action is one clamped value");
            assert_eq!(second_clamped, 0, "the in-bounds action clamps nothing");
        });
    }

    /// The compiled plan owns its layout: mutating the caller's list after
    /// compilation cannot change the plan.
    #[test]
    fn the_compiled_plan_copies_its_layout() {
        let mut layout = vec![("Gas Furnace".to_string(), "heat_c".to_string())];
        let compiled = setpoint_plan(layout.clone(), vec![(-50.0, 80.0)]);
        layout[0].1 = "cool_c".to_string();
        assert_eq!(
            compiled.layout(),
            &[("Gas Furnace".to_string(), "heat_c".to_string())],
            "the plan copied the layout at compile time"
        );
    }

    /// The planned and legacy paths and the serial reference produce the same
    /// observations bitwise, and the planned path is stable across Rayon
    /// thread counts (1, 2 and 8).
    #[test]
    fn batch_step_with_plan_is_bitwise_stable_across_thread_counts_and_paths() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let n_envs = 2;
        let planned: Vec<(Vec<u64>, Vec<String>)> = [1usize, 2, 8]
            .into_iter()
            .map(|threads| run_planned_batch(n_envs, true, threads))
            .collect();
        let legacy = run_legacy_batch(n_envs, true);
        let reference = run_reference_batch(n_envs);

        for (threads, run) in [1usize, 2, 8].into_iter().zip(&planned) {
            assert_eq!(
                run.0, planned[0].0,
                "{threads} threads: the observations are bitwise stable"
            );
            assert_eq!(
                run.1, planned[0].1,
                "{threads} threads: the rows are bitwise stable"
            );
        }
        assert_eq!(
            legacy.0, planned[0].0,
            "the legacy path's observations match the planned path's"
        );
        assert_eq!(
            legacy.1, planned[0].1,
            "the legacy path's rows match the planned path's"
        );
        assert_eq!(
            reference, planned[0].0,
            "the serial reference's observations match the planned path's"
        );
    }

    #[test]
    fn batch_step_with_plan_reserved_targets_cache_reuses_expansion_with_zero_steady_state_allocations()
     {
        use hares_types::alloc_count::thread_allocations;

        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        Python::attach(|py| {
            let layout = vec![
                ("@plug_loads".to_string(), "multiplier".to_string()),
                ("@appliances".to_string(), "multiplier".to_string()),
                ("@water_heaters".to_string(), "multiplier".to_string()),
                ("@occupancy".to_string(), "occupancy_multiplier".to_string()),
                (
                    "@natural_ventilation".to_string(),
                    "open_fraction".to_string(),
                ),
            ];
            let signal_types = HashMap::from([
                ("@plug_loads".to_string(), "UsageMultiplier".to_string()),
                ("@appliances".to_string(), "UsageMultiplier".to_string()),
                ("@water_heaters".to_string(), "UsageMultiplier".to_string()),
                ("@occupancy".to_string(), "OccupancyMultiplier".to_string()),
                (
                    "@natural_ventilation".to_string(),
                    "NaturalVentilationOpenFraction".to_string(),
                ),
            ]);
            let bounds = vec![(0.0, 5.0), (0.0, 5.0), (0.0, 5.0), (0.0, 5.0), (-1.0, 1.0)];
            let py_plan = Py::new(
                py,
                PyActionPlan::new(layout, signal_types, bounds)
                    .expect("reserved-target plan compiles"),
            )
            .expect("wrap action plan");
            let plan = Arc::clone(&py_plan.bind(py).borrow().plan);

            let dwellings = [
                base_dwelling_with_duration(py, 7_200),
                base_dwelling_with_duration(py, 7_200),
            ];
            let plans: Vec<Py<PyObservationPlan>> = dwellings
                .iter()
                .map(|dwelling| {
                    let obs = dwelling
                        .bind(py)
                        .borrow()
                        .observation_plan(vec!["total_power_w".to_string()])
                        .expect("observation plan builds");
                    Py::new(py, obs).expect("wrap observation plan")
                })
                .collect();
            let buffer = numpy::PyArray2::<f64>::zeros(py, (2, 1), false);
            let row_values = [2.0, 1.5, 1.25, 0.75, 0.5];
            let actions = actions_array(py, &[&row_values[..], &row_values[..]]);

            // Warm the per-dwelling ActionTargetCache and pending_dispatch capacity
            // through the real batch_step_with_plan entrypoint.
            let first = batch_step_with_plan_py(
                py,
                dwellings.iter().map(|d| d.clone_ref(py)).collect(),
                Some(actions.bind(py)),
                plans.iter().map(|p| p.clone_ref(py)).collect(),
                py_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect("first batch_step_with_plan succeeds");
            assert_eq!(first.len(), 2);

            // Second step via batch_step_with_plan must succeed cleanly and
            // preserve the updated dwelling-level multipliers.
            let next_values = [0.5, 2.0, 1.0, 1.5, -1.0];
            let next_actions = actions_array(py, &[&next_values[..], &next_values[..]]);
            let second = batch_step_with_plan_py(
                py,
                dwellings.iter().map(|d| d.clone_ref(py)).collect(),
                Some(next_actions.bind(py)),
                plans.iter().map(|p| p.clone_ref(py)).collect(),
                py_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect("second batch_step_with_plan succeeds");
            assert_eq!(second.len(), 2);

            // Once warm, Phase 1 validation and Phase 2 cached apply for a
            // reserved-target plan must reuse the per-dwelling ActionTargetCache
            // with zero heap allocations.
            let dw0 = dwellings[0].bind(py).borrow();
            let mut prepared = PreparedActionRow::new();
            let _ = validate_plan_row(&dw0, &plan, &row_values, &mut prepared)
                .expect("warm prepare_row buffer");

            let before_validate = thread_allocations().expect("counting allocator installed");
            let clamped = validate_plan_row(&dw0, &plan, &row_values, &mut prepared)
                .expect("warm reserved-target validation succeeds");
            let after_validate = thread_allocations().expect("counting allocator installed");
            assert_eq!(
                after_validate - before_validate,
                0,
                "warm Phase-1 validate_plan_row must not re-expand or allocate for reserved targets"
            );

            let before_apply = thread_allocations().expect("counting allocator installed");
            {
                let mut guard = dw0.acquire().expect("acquire dwelling");
                let mut cache = dw0.lock_action_target_cache();
                plan.apply_row_with_cached(
                    &mut guard,
                    &prepared,
                    clamped,
                    &mut cache,
                    |inner, equipment, signal| {
                        inner.apply_control_validated_arc(Arc::clone(equipment), signal, None)
                    },
                )
                .expect("warm reserved-target apply succeeds");
            }
            let after_apply = thread_allocations().expect("counting allocator installed");
            assert_eq!(
                after_apply - before_apply,
                0,
                "warm Phase-2 apply_row_with_cached must reuse the cached group expansion with zero allocations"
            );

            // Roster mutation bumps roster_epoch and refreshes the cache cleanly
            // without requiring manual invalidation.
            let plug_targets = dw0
                .usage_group_targets("@plug_loads")
                .expect("read @plug_loads membership");
            assert!(
                !plug_targets.is_empty(),
                "base dwelling must carry at least one @plug_loads unit"
            );
            let removed = plug_targets[0].clone();
            {
                let mut guard = dw0.acquire().expect("acquire dwelling");
                guard
                    .remove_equipment(&removed)
                    .expect("remove a plug load to advance roster_epoch");
            }
            // If the cache were stale it would still dispatch `removed` and
            // fail closed with an unknown-equipment error.
            validate_plan_row(&dw0, &plan, &row_values, &mut prepared)
                .expect("roster mutation must refresh the cached group expansion");
            drop(dw0);
            let third = batch_step_with_plan_py(
                py,
                dwellings.iter().map(|d| d.clone_ref(py)).collect(),
                Some(actions.bind(py)),
                plans.iter().map(|p| p.clone_ref(py)).collect(),
                py_plan.bind(py).borrow(),
                buffer.as_any(),
                false,
            )
            .expect("batch_step_with_plan succeeds after live roster mutation");
            assert_eq!(third.len(), 2);
        });
    }

    /// Hand-run measurement (ignored; `cargo test -p hares-python --release
    /// --lib batch_step_allocation_counts -- --ignored --nocapture`; the
    /// counting allocator is this crate's test-build global allocator, which
    /// the profiling feature's dev-dependency allocator displaces):
    /// the counting allocator's per-call allocation delta for whole
    /// `batch_step` and `batch_step_with_plan` calls at 1 and 8 environments,
    /// 20 calls each after 10 warm ones, with the step dict asked for and
    /// with it not. The two entrypoints run over their own freshly built
    /// fleet so both start at step 0; the episode is long enough that every
    /// call is a real step. The count is the calling thread's own: the
    /// parallel section's worker-thread allocations are not in it, so the
    /// figure covers the GIL-held conversion section, and the per-environment
    /// observation read's own count is pinned exactly by hares-core's
    /// `observe_into_allocates_nothing_after_the_first_step`.
    #[test]
    #[ignore = "manual release-mode allocation measurement requiring the test counting allocator; run with --ignored --nocapture"]
    fn batch_step_allocation_counts() {
        let _observation_fault_exclusive = OBSERVATION_FAULT_EXCLUSIVITY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        use hares_types::alloc_count::thread_allocations;

        Python::attach(|py| {
            let mut signal_types = HashMap::new();
            signal_types.insert("Gas Furnace".to_string(), "ThermalSetpoint".to_string());
            let layout = vec![("Gas Furnace".to_string(), "heating_setpoint_c".to_string())];
            let bounds_pair = vec![(-50.0, 80.0)];

            for n_envs in [1usize, 8] {
                for path in ["batch_step", "batch_step_with_plan"] {
                    // 120 steps: the two 30-call loops stay real steps.
                    let dwellings: Vec<Py<PyDwelling>> = (0..n_envs)
                        .map(|_| base_dwelling_with_duration(py, 7_200))
                        .collect();
                    let plans: Vec<Py<PyObservationPlan>> = dwellings
                        .iter()
                        .map(|dwelling| {
                            let plan = dwelling
                                .bind(py)
                                .borrow()
                                .observation_plan(vec!["total_power_w".to_string()])
                                .expect("the plan builds");
                            Py::new(py, plan).expect("the plan wraps")
                        })
                        .collect();
                    let buffer = numpy::PyArray2::<f64>::zeros(py, (n_envs, 1), false);
                    let actions = actions_array(py, &vec![&[21.0][..]; n_envs]);
                    let plan = Py::new(
                        py,
                        PyActionPlan::new(
                            layout.clone(),
                            signal_types.clone(),
                            bounds_pair.clone(),
                        )
                        .expect("the action plan compiles"),
                    )
                    .expect("the plan wraps");

                    for include_step_dict in [false, true] {
                        let mut deltas: Vec<u64> = Vec::new();
                        for call in 0..30 {
                            let before = thread_allocations().expect("the counting allocator");
                            if path == "batch_step" {
                                batch_step_py(
                                    py,
                                    dwellings
                                        .iter()
                                        .map(|dwelling| dwelling.clone_ref(py))
                                        .collect(),
                                    Some(actions.bind(py)),
                                    plans.iter().map(|plan| plan.clone_ref(py)).collect(),
                                    layout.clone(),
                                    signal_types.clone(),
                                    bounds_pair.clone(),
                                    buffer.as_any(),
                                    include_step_dict,
                                )
                                .expect("the legacy batch step runs");
                            } else {
                                batch_step_with_plan_py(
                                    py,
                                    dwellings
                                        .iter()
                                        .map(|dwelling| dwelling.clone_ref(py))
                                        .collect(),
                                    Some(actions.bind(py)),
                                    plans.iter().map(|plan| plan.clone_ref(py)).collect(),
                                    plan.bind(py).borrow(),
                                    buffer.as_any(),
                                    include_step_dict,
                                )
                                .expect("the planned batch step runs");
                            }
                            let after = thread_allocations().expect("the counting allocator");
                            if call >= 10 {
                                deltas.push(after - before);
                            }
                        }
                        deltas.sort_unstable();
                        let median = deltas[deltas.len() / 2];
                        println!(
                            "{path} n_envs={n_envs} include_step_dict={include_step_dict}: \
                             per-call calling-thread allocations \
                             median {median}, min {}, max {} over {} calls",
                            deltas[0],
                            deltas[deltas.len() - 1],
                            deltas.len()
                        );
                    }
                }
            }
        });
    }
}
