//! The operable-window control policy's per-step evaluation.
//!
//! One place resolves the `UnavailablePeriod` precedence, the policy's
//! outdoor cutoffs, the `AutomaticComfort` gate and adjustment factor, and
//! the `max_ach` cap around the AFN pressure solve, so the airflow solve and
//! its diagnostic consumers read the same effective flow.

#[cfg(feature = "observe")]
use hares_physics::natural_ventilation::NaturalVentilationSummary;
use hares_physics::natural_ventilation::{
    AirflowConditions, NaturalVentilationModel, apply_ach_cap, apply_comfort_gating_and_cap,
    comfort_gate_allows, validate_step_inputs,
};
use hares_types::{EnvironmentState, HaresError};

use super::config::{NaturalVentilationConfig, NaturalVentilationPolicy, ThermalSolverConfig};

/// The outcome of one step's natural-ventilation control evaluation: the AFN
/// summary the observe telemetry reads and the effective flow after gating,
/// adjustment and cap.
pub(crate) struct NaturalVentilationStep {
    /// The AFN solve's summary (observe-gated: only the diagnostic telemetry
    /// reads it). `None` when the effective fraction is zero and the pressure
    /// solve short-circuits.
    #[cfg(feature = "observe")]
    pub summary: Option<NaturalVentilationSummary>,
    /// The effective flow after the adjustment factor and `max_ach` cap.
    pub effective_flow_m3_s: f64,
    /// The requested opening fraction before the HVAC interlock: the runtime
    /// override or the base fraction scaled by the schedule, with the outdoor
    /// cutoffs applied. Observe-only.
    #[cfg(feature = "observe")]
    pub requested_open_fraction: f64,
    /// The opening fraction actually fed to the AFN after the HVAC interlock.
    /// Observe-only.
    #[cfg(feature = "observe")]
    pub effective_open_fraction: f64,
    /// Whether the HVAC interlock forced the windows closed on a step whose
    /// requested fraction was positive. Observe-only.
    #[cfg(feature = "observe")]
    pub hvac_interlocked: bool,
}

/// Resolve the effective opening fraction for one step, before the HVAC
/// interlock: the configured base fraction scaled by the schedule factor
/// (through the three-state `UnavailablePeriod` precedence) and the policy's
/// outdoor cutoffs, or the runtime override fraction when one is set.
///
/// The override replaces the policy's configured fraction and skips the
/// stateless schedule read, while `NoVent`, an always-unavailable period,
/// the outdoor cutoffs and the `AutomaticComfort` gate remain authoritative.
/// With no override the configured arithmetic executes unchanged.
///
/// # Errors
///
/// [`HaresError`] when a stateless schedule read fails or yields a value
/// outside `[0, 1]`; the caller treats it as a fail-closed solve error.
pub(crate) fn requested_open_fraction(
    config: &NaturalVentilationConfig,
    env: &EnvironmentState,
    conditions: &AirflowConditions,
    open_fraction_override: Option<f64>,
) -> Result<f64, HaresError> {
    let policy = &config.policy;
    if matches!(policy, NaturalVentilationPolicy::NoVent) {
        return Ok(0.0);
    }
    let unavailable = env.unavailable_periods.natural_ventilation;
    let requested = match open_fraction_override {
        Some(fraction) => {
            // An always-unavailable period still closes the windows; an
            // always-available period does not change the override, which
            // replaces the schedule entirely.
            if unavailable == Some(false) {
                return Ok(0.0);
            }
            fraction
        }
        None => {
            // Three-state precedence: an unavailable period closes, an
            // available one overrides a closed schedule hour, and the regular
            // schedule otherwise drives the fraction. The period ordering is
            // the input layer's; this reads its resolved flag only.
            let schedule_factor = match unavailable {
                Some(false) => 0.0,
                Some(true) => 1.0,
                None => match policy.schedule() {
                    Some(schedule) => schedule.value_at_stateless(env)?,
                    None => 1.0,
                },
            };
            config.open_fraction * schedule_factor
        }
    };
    // The comfort gate is the `AutomaticComfort` zone-versus-outdoors check;
    // the outdoor cutoffs apply to every active mode.
    let t_base_c = policy.t_base_c();
    let humidity = policy.max_outdoor_humidity_ratio();
    let min_temp = policy.min_outdoor_temp_c();
    let max_temp = policy.max_outdoor_temp_c();
    if let Some(t_base) = t_base_c
        && !comfort_gate_allows(conditions, t_base, humidity.unwrap_or(f64::INFINITY))
    {
        return Ok(0.0);
    }
    if !outdoor_cutoffs_allow(conditions, min_temp, max_temp, humidity) {
        return Ok(0.0);
    }
    Ok(requested)
}

/// True when the outdoor temperature and humidity cutoffs allow ventilation.
/// Each cutoff is independent and absent cutoffs allow.
fn outdoor_cutoffs_allow(
    conditions: &AirflowConditions,
    min_temp_c: Option<f64>,
    max_temp_c: Option<f64>,
    max_humidity_ratio: Option<f64>,
) -> bool {
    !max_humidity_ratio.is_some_and(|max_w| conditions.w_out >= max_w)
        && !min_temp_c.is_some_and(|min| conditions.t_out_c < min)
        && !max_temp_c.is_some_and(|max| conditions.t_out_c > max)
}

/// Solve one step's natural ventilation under `config`'s policy.
///
/// Validates the runtime inputs first (a corrupt input fails closed even when
/// the policy would close the windows), applies the HVAC interlock, and
/// short-circuits with a zero-flow step when the effective fraction is zero
/// (no AFN iterations). The returned flow is the AFN inflow after the
/// `AutomaticComfort`
/// adjustment factor and the `max_ach` cap.
///
/// # Errors
///
/// [`HaresError`] when the runtime inputs are non-physical, a schedule read
/// fails, or the AFN solve fails.
pub(crate) fn solve_step(
    model: &NaturalVentilationModel,
    config: &NaturalVentilationConfig,
    env: &EnvironmentState,
    conditions: &AirflowConditions,
    zone_volume_m3: f64,
    close_windows: bool,
    open_fraction_override: Option<f64>,
) -> Result<NaturalVentilationStep, HaresError> {
    validate_step_inputs(conditions, config.open_fraction)?;
    let requested = requested_open_fraction(config, env, conditions, open_fraction_override)?;
    let effective = if close_windows { 0.0 } else { requested };
    #[cfg(feature = "observe")]
    let hvac_interlocked = close_windows && requested > 0.0;
    if effective == 0.0 {
        return Ok(NaturalVentilationStep {
            #[cfg(feature = "observe")]
            summary: None,
            effective_flow_m3_s: 0.0,
            #[cfg(feature = "observe")]
            requested_open_fraction: requested,
            #[cfg(feature = "observe")]
            effective_open_fraction: 0.0,
            #[cfg(feature = "observe")]
            hvac_interlocked,
        });
    }
    let summary = model.solve_step(conditions, effective)?;
    let effective_flow_m3_s = match &config.policy {
        NaturalVentilationPolicy::AutomaticComfort {
            t_base_c,
            max_outdoor_humidity_ratio,
            ..
        } => apply_comfort_gating_and_cap(
            summary.inflow_m3_s,
            conditions,
            *t_base_c,
            max_outdoor_humidity_ratio.unwrap_or(f64::INFINITY),
            zone_volume_m3,
            config.max_ach,
        ),
        NaturalVentilationPolicy::Scheduled { .. }
        | NaturalVentilationPolicy::ForcedOpen { .. } => {
            apply_ach_cap(summary.inflow_m3_s, zone_volume_m3, config.max_ach)
        }
        NaturalVentilationPolicy::NoVent => 0.0,
    };
    Ok(NaturalVentilationStep {
        #[cfg(feature = "observe")]
        summary: Some(summary),
        effective_flow_m3_s,
        #[cfg(feature = "observe")]
        requested_open_fraction: requested,
        #[cfg(feature = "observe")]
        effective_open_fraction: effective,
        #[cfg(feature = "observe")]
        hvac_interlocked,
    })
}

/// The stateless natural-ventilation schedule's value for this step, or
/// `None` when the policy declares no schedule or an override replaces the
/// schedule entirely. Under an override the cache always keys `None`, so
/// schedule transitions do not miss the airflow cache while any override
/// change does. A read error is returned to the caller, which treats it as
/// an airflow-cache miss so the fresh solve's error ordering is preserved.
pub(crate) fn selected_nv_schedule_fraction(
    config: &ThermalSolverConfig,
    env: &EnvironmentState,
    open_fraction_override: Option<f64>,
) -> Result<Option<f64>, HaresError> {
    if open_fraction_override.is_some() {
        return Ok(None);
    }
    match config
        .natural_ventilation
        .as_ref()
        .and_then(|nv| nv.policy.schedule())
    {
        Some(schedule) => schedule.value_at_stateless(env).map(Some),
        None => Ok(None),
    }
}
