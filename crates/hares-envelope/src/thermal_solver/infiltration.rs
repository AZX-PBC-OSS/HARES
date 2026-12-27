use hares_physics::air_properties::check_air_density_plausible;
use hares_physics::air_properties::moist_air_density_kg_m3;
use hares_physics::constants::CP_DRY_AIR_J_KG_K;
use hares_physics::infiltration::{
    ach_infiltration, ashrae_wind_stack, duct_leakage_infiltration_m3_s, ela_infiltration,
};
use hares_physics::natural_ventilation::{AirflowConditions, NaturalVentilationModel};
use hares_types::{
    BoundaryPolicy, EnvironmentState, HaresError, ScheduleSource, ZoneId, ZoneState,
};

use super::H_FG_J_PER_KG;
use super::config::{InfiltrationMethod, ScheduledVentilationCombination, ThermalSolverConfig};
use super::natural_ventilation_control;

/// Per-zone infiltration/ventilation coupling for per-step treatment.
///
/// The sensible infiltration load `q = h_inf * (T_out - T_zone)` is carried
/// as a per-step coupling record (`h_inf_w_k` and `t_forcing_c`) into the
/// full-column Woodbury operator, which solves the within-step state response
/// against the driving temperature rather than a post-step diagonal blend.
///
/// The latent infiltration load `q_latent = m_dot_lat * h_fg * (W_out - W_zone)` is
/// split for the humidity solver:
///   - Implicit part: `m_dot_lat * h_fg * W_{n+1}` moves to the denominator
///   - Explicit part: `m_dot_lat * h_fg * W_out` remains as forcing
///
/// The moisture path remains semi-implicit, following the EnergyPlus zone air
/// moisture balance (Engineering Reference, "Moisture Predictor-Corrector":
/// `C_z dW/dt = ... + m_inf*(W_out - W_z)` where `m_inf` enters the implicit
/// denominator coefficient).
#[derive(Debug, Clone)]
pub(crate) struct InfiltrationCoupling {
    pub zone: ZoneId,
    /// Infiltration+ventilation sensible conductance [W/K] = m_dot_sens * cp.
    pub h_inf_w_k: f64,
    /// Scaled infiltration sensible conductance [W/K] (including the duct and
    /// unbalanced-interaction effects), the infiltration share of `h_inf_w_k`.
    /// The three component conductances sum to `h_inf_w_k`, so a diagnostic
    /// re-evaluation at the committed post-step temperature partitions the
    /// combined gain without re-solving the airflow.
    pub h_infiltration_w_k: f64,
    /// Forced ventilation sensible conductance [W/K] after balanced heat
    /// recovery, the forced share of `h_inf_w_k`.
    pub h_forced_sensible_w_k: f64,
    /// Natural ventilation sensible conductance [W/K], the operable-window
    /// share of `h_inf_w_k`.
    pub h_natural_w_k: f64,
    /// Outdoor temperature driving the sensible forcing [°C].
    pub t_forcing_c: f64,
    /// Zone air temperature at the airflow solve [C], retained so the
    /// recovery-dependent sensible diagnostics can be recomputed in place.
    pub zone_temp_c: f64,
    /// Diagnostic sensible gain [W] = h_inf * (T_out - T_zone) for reporting.
    /// Accessed in thermal_solver/mod.rs for component_gains.
    pub q_sensible_diagnostic_w: f64,
    /// Pure infiltration sensible gain [W] -- excludes ventilation components.
    pub q_infiltration_w: f64,
    /// Forced mechanical ventilation sensible gain [W] -- after recovery efficiency.
    pub q_forced_vent_w: f64,
    /// Natural ventilation sensible gain [W] -- operable window stack/wind flow.
    pub q_natural_vent_w: f64,
    /// Combined sensible flow [m3/s] -- infiltration + ventilation after the
    /// configured [`ScheduledVentilationCombination`].
    pub combined_flow_m3_s: f64,
    /// Latent mass flow rate [kg/s] = rho * latent_flow_m3_s.
    /// Stored directly (not re-derived from volume flow × density) to avoid
    /// recomputing density in format_domain_update, which lacks env access.
    pub m_dot_lat_kg_s: f64,
    /// Outdoor humidity ratio driving the latent forcing [kg/kg].
    /// Passed to the humidity solver for semi-implicit moisture coupling.
    pub w_outdoor: f64,
    /// Raw AIM-2 infiltration flow before ventilation interaction [m³/s].
    pub raw_inf_m3_s: f64,
    /// Forced ventilation flow [m³/s].
    pub forced_flow_m3_s: f64,
    /// Natural ventilation flow [m³/s].
    pub nat_flow_m3_s: f64,
    /// Natural ventilation AFN exchange solved from the pressure balance [m³/s].
    /// Populated only when natural ventilation is active; 0.0 otherwise.
    #[cfg(feature = "observe")]
    pub natural_ventilation_afn_m3_s: f64,
    /// The Warren & Parkins (1985) single-sided floor [m³/s].
    #[cfg(feature = "observe")]
    pub natural_ventilation_single_sided_floor_m3_s: f64,
    /// Whether the single-sided floor exceeded the solved AFN exchange.
    #[cfg(feature = "observe")]
    pub natural_ventilation_floor_active: bool,
    /// The solved zone reference pressure [Pa].
    #[cfg(feature = "observe")]
    pub natural_ventilation_zone_pressure_pa: f64,
    /// The converged mass-balance residual [kg/s].
    #[cfg(feature = "observe")]
    pub natural_ventilation_mass_residual_kg_s: f64,
    /// Newton iterations taken by the mass balance.
    #[cfg(feature = "observe")]
    pub natural_ventilation_iterations: f64,
    /// The requested opening fraction before the HVAC interlock.
    #[cfg(feature = "observe")]
    pub nv_requested_open_fraction: f64,
    /// The opening fraction actually fed to the AFN after the HVAC interlock.
    #[cfg(feature = "observe")]
    pub nv_effective_open_fraction: f64,
    /// Whether the HVAC interlock forced the windows closed this step.
    #[cfg(feature = "observe")]
    pub nv_hvac_interlocked: bool,
}

/// Recomputes the recovery-dependent sensible airflow conductances and
/// diagnostics of one coupling in place from its immutable flow components.
///
/// This is the single source of truth for the balanced / unbalanced
/// infiltration + mechanical-ventilation combination shared with
/// [`apply_infiltration_and_ventilation_with_zone_flows`].
pub(crate) fn recompute_sensible_airflow_conductances(
    inf: &mut InfiltrationCoupling,
    rho: f64,
    balanced: bool,
    sensible_recovery_efficiency: f64,
    scheduled_combination: ScheduledVentilationCombination,
) {
    let total_nat_flow = inf.raw_inf_m3_s + inf.nat_flow_m3_s;
    let forced_flow_m3_s = inf.forced_flow_m3_s;
    let (sensible_flow_m3_s, scaled_inf_m3_s, scaled_nat_m3_s, scaled_forced_m3_s) = if balanced {
        (
            total_nat_flow + forced_flow_m3_s * (1.0 - sensible_recovery_efficiency),
            inf.raw_inf_m3_s,
            inf.nat_flow_m3_s,
            forced_flow_m3_s,
        )
    } else {
        match scheduled_combination {
            ScheduledVentilationCombination::Quadrature => {
                let combined = (total_nat_flow * total_nat_flow
                    + forced_flow_m3_s * forced_flow_m3_s)
                    .sqrt();
                let nat_flow_ratio = if total_nat_flow > 0.0 {
                    (combined - forced_flow_m3_s) / total_nat_flow
                } else {
                    1.0
                };
                (
                    combined,
                    inf.raw_inf_m3_s * nat_flow_ratio,
                    inf.nat_flow_m3_s * nat_flow_ratio,
                    forced_flow_m3_s,
                )
            }
            ScheduledVentilationCombination::Additive => (
                total_nat_flow + forced_flow_m3_s,
                inf.raw_inf_m3_s,
                inf.nat_flow_m3_s,
                forced_flow_m3_s,
            ),
        }
    };
    let forced_sens_eff = super::config::MechanicalVentilationParams::forced_sensible_factor_for(
        balanced,
        sensible_recovery_efficiency,
    );
    let h_inf_w_k = rho * sensible_flow_m3_s * CP_DRY_AIR_J_KG_K;
    let h_infiltration_w_k = rho * scaled_inf_m3_s * CP_DRY_AIR_J_KG_K;
    let h_natural_w_k = rho * scaled_nat_m3_s * CP_DRY_AIR_J_KG_K;
    let h_forced_sensible_w_k = rho * scaled_forced_m3_s * forced_sens_eff * CP_DRY_AIR_J_KG_K;
    let dt_c = inf.t_forcing_c - inf.zone_temp_c;
    inf.h_inf_w_k = h_inf_w_k;
    inf.h_infiltration_w_k = h_infiltration_w_k;
    inf.h_forced_sensible_w_k = h_forced_sensible_w_k;
    inf.h_natural_w_k = h_natural_w_k;
    inf.q_sensible_diagnostic_w = h_inf_w_k * dt_c;
    inf.q_infiltration_w = h_infiltration_w_k * dt_c;
    inf.q_forced_vent_w = h_forced_sensible_w_k * dt_c;
    inf.q_natural_vent_w = h_natural_w_k * dt_c;
    inf.combined_flow_m3_s = sensible_flow_m3_s;
}

/// The zone's raw infiltration flow [m3/s] for this step: the configured
/// method evaluated at the zone and weather state, with the ASHRAE 152
/// duct-leakage superposition applied to the conditioned zone while the HVAC
/// fan runs. Shared by the full airflow solve and the lightweight duct-context
/// preview so their arithmetic cannot drift.
pub(crate) fn raw_infiltration_m3_s(
    config: &ThermalSolverConfig,
    zone: &ZoneState,
    outdoor_temp_c: f64,
    wind_speed_m_s: f64,
    hvac_active: bool,
) -> f64 {
    // Look up per-zone infiltration; default to zero ACH if not configured.
    let method = config
        .infiltration
        .iter()
        .find(|(id, _)| *id == zone.id)
        .map(|(_, m)| *m)
        .unwrap_or_default();

    // Both AshraeWindStack and Ela branches pass raw met-station wind speed
    // directly. Terrain/height correction is already embedded in the
    // pre-computed coefficients:
    //   - AshraeWindStack: shelter_coeff via terrain_wind_speed(1.0, ...) in
    //     aim2_coefficients_from_ach50
    //   - Ela: wind_coeff via OS-HPXML's sherman_grimsrud_terrain_factor in
    //     calculate_ela_coefficients
    // Applying a second terrain correction at runtime would double-correct.
    // Per ASHRAE HoF 2021 Ch.16, AIM-2 embeds the terrain correction in shelter
    // coefficients during setup; EnergyPlus similarly corrects globally upstream
    // so all infiltration models see the already-corrected wind speed. HARES
    // embeds it in the coefficients and keeps runtime wind uncorrected.
    let mut q_inf_m3_s = match method {
        InfiltrationMethod::AshraeWindStack {
            c_s,
            c_w,
            shielding_coeff,
            n_i,
        } => ashrae_wind_stack(
            c_s,
            c_w,
            outdoor_temp_c - zone.temperature_c,
            wind_speed_m_s,
            shielding_coeff,
            n_i,
        ),
        InfiltrationMethod::Ela {
            ela_m2,
            stack_coeff,
            wind_coeff,
        } => ela_infiltration(
            ela_m2,
            stack_coeff,
            wind_coeff,
            outdoor_temp_c - zone.temperature_c,
            wind_speed_m_s,
        ),
        InfiltrationMethod::Ach { ach } => ach_infiltration(ach, zone.volume_m3),
    };

    // ASHRAE 152: duct leakage imbalance adjusts infiltration when the HVAC
    // fan is running. Only applied to the conditioned zone (duct leakage does
    // not directly pressurise unconditioned zones).
    if hvac_active
        && zone.id == config.indoor_zone_id
        && (config.supply_duct_leakage_m3_s > 0.0 || config.return_duct_leakage_m3_s > 0.0)
    {
        q_inf_m3_s = duct_leakage_infiltration_m3_s(
            q_inf_m3_s,
            config.supply_duct_leakage_m3_s,
            config.return_duct_leakage_m3_s,
            zone.volume_m3,
        );
    }
    q_inf_m3_s
}

/// The zone's forced mechanical ventilation flow [m3/s] for this step. The
/// scheduled indoor flow or per-zone scheduled flow wins when declared; the
/// indoor zone falls back to the configured constant and other zones to zero.
/// Shared by the full airflow solve and the lightweight duct-context preview.
pub(crate) fn forced_ventilation_flow_m3_s(
    config: &ThermalSolverConfig,
    zone_id: ZoneId,
    scheduled_flow_m3_s: Option<f64>,
    zone_scheduled_flows: &[(ZoneId, f64)],
) -> f64 {
    if zone_id == config.indoor_zone_id {
        match scheduled_flow_m3_s.or_else(|| {
            zone_scheduled_flows
                .iter()
                .find(|(id, _)| *id == zone_id)
                .map(|(_, flow)| *flow)
        }) {
            Some(flow) => flow,
            None => config
                .ventilation
                .zone_flow_m3_s
                .get(&zone_id)
                .copied()
                .unwrap_or(config.ventilation_flow_m3_s),
        }
    } else if let Some(&(_, flow)) = zone_scheduled_flows.iter().find(|(id, _)| *id == zone_id) {
        flow
    } else {
        config
            .ventilation
            .zone_flow_m3_s
            .get(&zone_id)
            .copied()
            .unwrap_or(0.0)
    }
}

/// Reject a negative scheduled ventilation rate before it becomes a coupling.
fn check_scheduled_ventilation_flow(flow: f64, col: usize) -> Result<f64, HaresError> {
    if flow < 0.0 {
        return Err(HaresError::Equipment(format!(
            "mechanical ventilation schedule column {col} produced {flow} m3/s; flow must be non-negative"
        )));
    }
    Ok(flow)
}

/// The forced ventilation flow the solve reads this step: the config's
/// schedule column value when one is declared, `None` when the constants
/// govern. An error (a missing schedule payload, a corrupt value) is returned
/// to the caller, which treats it as a cache miss so the solve's own air
/// density screen keeps its error order.
pub(crate) fn selected_scheduled_flow_m3_s(
    config: &ThermalSolverConfig,
    env: &EnvironmentState,
) -> Result<Option<f64>, HaresError> {
    match config.ventilation.flow_schedule_col {
        Some(col) => {
            let flow = ScheduleSource::schedule_column_value(env, col, BoundaryPolicy::Wrap)?;
            check_scheduled_ventilation_flow(flow, col).map(Some)
        }
        None => Ok(None),
    }
}

/// Evaluate every per-zone scheduled mechanical ventilation column into the
/// caller's reused storage.
pub(crate) fn selected_zone_scheduled_flows_m3_s(
    config: &ThermalSolverConfig,
    env: &EnvironmentState,
    flows: &mut Vec<(ZoneId, f64)>,
) -> Result<(), HaresError> {
    flows.clear();
    for &(zone, col) in &config.ventilation.zone_flow_schedule_cols {
        let flow = ScheduleSource::schedule_column_value(env, col, BoundaryPolicy::Wrap)?;
        flows.push((zone, check_scheduled_ventilation_flow(flow, col)?));
    }
    Ok(())
}

/// Computes infiltration and ventilation coupling terms and accumulates latent loads
/// into `latent_out` (which the caller has already cleared).
///
/// `hvac_active` indicates whether the HVAC fan is running this timestep.  When
/// true and the config carries non-zero duct leakage flows, the conditioned-zone
/// infiltration rate is adjusted by the ASHRAE 152 duct-leakage/infiltration
/// superposition. `close_windows` is the HVAC interlock bit, and
/// `nv_open_fraction_override` is the runtime operable-window opening-fraction
/// override applied in place of the configured natural-ventilation fraction.
///
/// Returns per-zone `InfiltrationCoupling` structs for per-step coupling
/// treatment and the validated air density `rho` (kg_da/m³) the screen approved, so a
/// caller that reports the density does not recompute it. The air density
/// screen is unconditional: non-finite density from bad weather pressure or
/// temperature is a typed error in every build profile.
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments are the airflow solve's complete input plus its output buffers"
)]
pub(crate) fn apply_infiltration_and_ventilation(
    config: &ThermalSolverConfig,
    env: &EnvironmentState,
    natural_ventilation_model: Option<&NaturalVentilationModel>,
    hvac_active: bool,
    close_windows: bool,
    nv_open_fraction_override: Option<f64>,
    latent_out: &mut Vec<(ZoneId, f64)>,
    couplings: &mut Vec<InfiltrationCoupling>,
) -> Result<f64, HaresError> {
    apply_infiltration_and_ventilation_with_zone_flows(
        config,
        env,
        natural_ventilation_model,
        hvac_active,
        close_windows,
        nv_open_fraction_override,
        None,
        latent_out,
        couplings,
    )
}

/// Airflow solve with the per-zone schedule already evaluated by the caller.
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments are the airflow solve's complete input plus its output buffers"
)]
pub(crate) fn apply_infiltration_and_ventilation_with_zone_flows(
    config: &ThermalSolverConfig,
    env: &EnvironmentState,
    natural_ventilation_model: Option<&NaturalVentilationModel>,
    hvac_active: bool,
    close_windows: bool,
    nv_open_fraction_override: Option<f64>,
    zone_scheduled_flows: Option<&[(ZoneId, f64)]>,
    latent_out: &mut Vec<(ZoneId, f64)>,
    couplings: &mut Vec<InfiltrationCoupling>,
) -> Result<f64, HaresError> {
    couplings.clear();
    let p_pa = env.weather.pressure_pa();
    let t_out = env.weather.outdoor_temp_c;
    let w_out = env.weather.outdoor_humidity_ratio;
    // moist_air_density_kg_m3 inverts ASHRAE HOF 2021 Ch.1 Eq.28 specific volume
    // (v = R_da·T·(1+W/ε)/p [m³/kg_da]), so it already yields kg_da/m³.
    let rho = moist_air_density_kg_m3(p_pa, t_out, w_out);
    check_air_density_plausible(rho, "infiltration mass flow")?;

    // The scheduled ventilation flow, read once per step: the config's
    // declared schedule column's value for this step's schedule row is the
    // indoor zone's forced ventilation flow (m³/s). `None` when the config
    // declares no column: the constants govern.
    let scheduled_flow_m3_s = selected_scheduled_flow_m3_s(config, env)?;
    let mut zone_scheduled_flows_storage;
    let zone_scheduled_flows = match zone_scheduled_flows {
        Some(flows) => flows,
        None => {
            zone_scheduled_flows_storage =
                Vec::with_capacity(config.ventilation.zone_flow_schedule_cols.len());
            selected_zone_scheduled_flows_m3_s(config, env, &mut zone_scheduled_flows_storage)?;
            &zone_scheduled_flows_storage
        }
    };

    for zone in &env.zones {
        let q_inf_m3_s =
            raw_infiltration_m3_s(config, zone, t_out, env.weather.wind_speed_m_s, hvac_active);

        // Natural ventilation is only applied to the indoor/conditioned zone.
        // The control policy resolves the `UnavailablePeriod` precedence, the
        // outdoor cutoffs and the `AutomaticComfort` gate; the HVAC interlock
        // (`close_windows`) is applied inside the same evaluation so the
        // pressure solve never runs against a closed window. The evaluation
        // always returns a step (a closed or gated window short-circuits with
        // zero flow) so the observe telemetry reports the requested fraction
        // even when the interlock closes it.
        let nat_vent = if zone.id == config.indoor_zone_id {
            // `ThermalSolver::new` builds the model only when the config
            // declares natural ventilation with at least one opening, so an
            // empty-aperture config (for example `NoVent`) leaves the model
            // `None`; the fallback arm leaves the step's flow at zero.
            match (
                natural_ventilation_model,
                config.natural_ventilation_for(zone.id),
            ) {
                (Some(model), Some(nv)) => {
                    let conditions = AirflowConditions {
                        t_zone_c: zone.temperature_c,
                        t_out_c: t_out,
                        w_zone: zone.humidity_ratio,
                        w_out,
                        p_zone_pa: p_pa,
                        p_out_pa: p_pa,
                        wind_speed_m_s: env.weather.wind_speed_m_s,
                        wind_direction_deg: env.weather.wind_dir_deg,
                    };
                    // Validation or the AFN solve can fail after an earlier
                    // zone has already produced a coupling. An error must not
                    // leave that partial solve in the caller's reused buffer.
                    Some(
                        natural_ventilation_control::solve_step(
                            model,
                            nv,
                            env,
                            &conditions,
                            zone.volume_m3,
                            close_windows,
                            nv_open_fraction_override,
                        )
                        .inspect_err(|_| {
                            couplings.clear();
                        })?,
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        let q_nat_m3_s = nat_vent
            .as_ref()
            .map(|step| step.effective_flow_m3_s)
            .unwrap_or(0.0);
        #[cfg(feature = "observe")]
        let (
            nv_afn_m3_s,
            nv_floor_m3_s,
            nv_floor_active,
            nv_pressure_pa,
            nv_residual_kg_s,
            nv_iterations,
        ) = nat_vent
            .as_ref()
            .and_then(|step| step.summary.as_ref())
            .map(|summary| {
                (
                    summary.afn_inflow_m3_s,
                    summary.single_sided_floor_m3_s,
                    summary.floor_active,
                    summary.zone_pressure_pa,
                    summary.mass_residual_kg_s,
                    f64::from(summary.iterations),
                )
            })
            .unwrap_or((0.0, 0.0, false, 0.0, 0.0, 0.0));
        #[cfg(feature = "observe")]
        let (nv_requested_open_fraction, nv_effective_open_fraction, nv_hvac_interlocked) =
            nat_vent
                .as_ref()
                .map(|step| {
                    (
                        step.requested_open_fraction,
                        step.effective_open_fraction,
                        step.hvac_interlocked,
                    )
                })
                .unwrap_or((0.0, 0.0, false));

        // Forced mechanical ventilation flow -- only for zones with explicit flow
        // or the indoor zone (which gets the global ventilation rate). The
        // scheduled flow, when the config declares the schedule column, is the
        // indoor zone's per-step fan rate (the schedule samples at the step's
        // time: the row the environment publishes for this step's schedule
        // address, so an hour-declared fan is the hour's value held across the
        // hour's steps); the constants govern every zone the schedule does not
        // cover and every configuration that declares no column.
        let forced_flow_m3_s = forced_ventilation_flow_m3_s(
            config,
            zone.id,
            scheduled_flow_m3_s,
            zone_scheduled_flows,
        );

        // Combine infiltration + natural ventilation + forced ventilation.
        // OCHRE Envelope.py:59-87: the sensible combination (balanced or the
        // configured scheduled combination) is owned by
        // `recompute_sensible_airflow_conductances`; the latent flow uses the
        // same shape with the latent recovery effectiveness.
        let total_nat_flow = q_inf_m3_s + q_nat_m3_s;
        let mut coupling = InfiltrationCoupling {

            zone: zone.id,
            h_inf_w_k: 0.0,
            h_infiltration_w_k: 0.0,
            h_forced_sensible_w_k: 0.0,
            h_natural_w_k: 0.0,
            t_forcing_c: t_out,
            zone_temp_c: zone.temperature_c,
            q_sensible_diagnostic_w: 0.0,
            q_infiltration_w: 0.0,
            q_forced_vent_w: 0.0,
            q_natural_vent_w: 0.0,
            combined_flow_m3_s: 0.0,
            m_dot_lat_kg_s: 0.0,
            w_outdoor: w_out,
            raw_inf_m3_s: q_inf_m3_s,
            forced_flow_m3_s,
            nat_flow_m3_s: q_nat_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_afn_m3_s: nv_afn_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_single_sided_floor_m3_s: nv_floor_m3_s,
            #[cfg(feature = "observe")]
            natural_ventilation_floor_active: nv_floor_active,
            #[cfg(feature = "observe")]
            natural_ventilation_zone_pressure_pa: nv_pressure_pa,
            #[cfg(feature = "observe")]
            natural_ventilation_mass_residual_kg_s: nv_residual_kg_s,
            #[cfg(feature = "observe")]
            natural_ventilation_iterations: nv_iterations,
            #[cfg(feature = "observe")]
            nv_requested_open_fraction,
            #[cfg(feature = "observe")]
            nv_effective_open_fraction,
            #[cfg(feature = "observe")]
            nv_hvac_interlocked,
        };
        recompute_sensible_airflow_conductances(
            &mut coupling,
            rho,
            config.ventilation.balanced,
            config.ventilation.sensible_recovery_efficiency,
            config.ventilation.scheduled_combination,
        );
        let latent_flow_m3_s = if config.ventilation.balanced {
            total_nat_flow
                + forced_flow_m3_s * (1.0 - config.ventilation.latent_recovery_efficiency)
        } else {
            coupling.combined_flow_m3_s
        };
        coupling.m_dot_lat_kg_s = rho * latent_flow_m3_s;
        let q_latent = coupling.m_dot_lat_kg_s * H_FG_J_PER_KG * (w_out - zone.humidity_ratio);
        couplings.push(coupling);
        if let Some((_, val)) = latent_out.iter_mut().find(|(id, _)| *id == zone.id) {
            *val += q_latent;
        } else {
            latent_out.push((zone.id, q_latent));
        }
    }
    Ok(rho)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use chrono::{FixedOffset, TimeZone};
    use hares_physics::air_properties::{moist_air_density_kg_m3, standard_pressure_pa};
    use hares_types::{
        ElectricalSummary, EnvironmentState, GridState, PriceSignal, SurfaceIrradiance,
        WeatherState, ZoneId, ZoneState,
    };

    use hares_physics::natural_ventilation::NaturalVentilationModel;

    use super::{
        InfiltrationCoupling, apply_infiltration_and_ventilation, selected_scheduled_flow_m3_s,
    };
    use crate::thermal_solver::config::{
        InfiltrationMethod, NaturalVentilationPolicy, ScheduledVentilationCombination,
        ThermalSolverConfig,
    };

    /// Build the AFN model the solver would build for `config`, mirroring the
    /// construction-time step so a direct caller can pass it to
    /// `apply_infiltration_and_ventilation`.
    fn natural_ventilation_model(config: &ThermalSolverConfig) -> NaturalVentilationModel {
        let nv = config
            .primary_natural_ventilation()
            .expect("the fixture config declares natural ventilation");
        NaturalVentilationModel::new(nv.openings.clone(), nv.terrain)
            .expect("the fixture openings build")
    }

    fn make_env(t_out_c: f64, wind_m_s: f64, zone_temp_c: f64, volume_m3: f64) -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: zone_temp_c,
                humidity_ratio: 0.007,
                volume_m3,
            }],
            weather: WeatherState {
                outdoor_temp_c: t_out_c,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: wind_m_s,
                wind_dir_deg: 180.0,
                ground_temp_c: t_out_c,
                sky_temp_c: t_out_c - 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            },
            grid: GridState {
                voltage_pu: 1.0,
                frequency_hz: 60.0,
                nominal_frequency_hz: 60.0,
                island_bus_voltage_pu: None,
                main_energized_fraction: 1.0,
                sub_buses: Vec::new(),
            },
            schedule_row: None,
            unavailable_periods: hares_types::UnavailablePeriodState::default(),
            domains: hares_types::DomainSlots::default(),
            equipment_telemetry: HashMap::new(),
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: PriceSignal::default(),
            electrical: ElectricalSummary::default(),
        }
    }

    fn make_two_zone_env(
        t_out_c: f64,
        wind_m_s: f64,
        indoor_temp_c: f64,
        other_temp_c: f64,
        volume_m3: f64,
        other_volume_m3: f64,
    ) -> EnvironmentState {
        let mut env = make_env(t_out_c, wind_m_s, indoor_temp_c, volume_m3);
        env.zones.push(ZoneState {
            id: ZoneId(2),
            temperature_c: other_temp_c,
            humidity_ratio: 0.007,
            volume_m3: other_volume_m3,
        });
        env
    }

    #[test]
    fn density_is_dry_air_basis_kg_da_per_m3() {
        // psychrolib.GetMoistAirVolume(20, 0.010, 101325) = 0.84380 m³/kg_da
        // → 1/v = 1.18510 kg_da/m³   (reference from psychrolib 2.5)
        let rho = moist_air_density_kg_m3(101_325.0, 20.0, 0.010);
        assert!(
            (rho - 1.18510).abs() < 0.001,
            "expected ~1.185 kg_da/m³, got {rho}",
        );
    }

    /// ACH method: Q = ACH × V / 3600
    /// For a 300 m³ zone at 0.5 ACH: Q = 0.5 × 300 / 3600 = 0.04167 m³/s
    #[test]
    fn infiltration_constant_ach() {
        let volume_m3 = 300.0;
        let ach = 0.5_f64;
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(5.0, 3.0, 21.0, volume_m3);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 1);
        let coupling = &couplings[0];

        let expected_flow_m3_s = ach * volume_m3 / 3600.0;
        assert!(
            (coupling.raw_inf_m3_s - expected_flow_m3_s).abs() < 1e-10,
            "ACH flow: expected {expected_flow_m3_s:.6} m³/s, got {:.6}",
            coupling.raw_inf_m3_s,
        );
        // Without forced or natural ventilation, combined flow equals raw infiltration.
        assert!(
            (coupling.combined_flow_m3_s - expected_flow_m3_s).abs() < 1e-10,
            "combined flow must equal raw ACH flow when no ventilation",
        );
    }

    /// AIM-2 with zero wind: only stack effect drives infiltration.
    /// Q_stack = c_s × |ΔT|^n_i must be non-zero when T_zone ≠ T_out.
    /// Q = sqrt(Q_stack² + 0²) = Q_stack -- no quadrature cancellation.
    #[test]
    fn infiltration_zero_wind_nonzero_stack() {
        // Typical single-storey residential coefficients from OCHRE defaults:
        // c_s = 0.000290 [m³/s / K^0.65] (stack coefficient with n_stories=1 baked in)
        // n_i = 0.65 (OCHRE/ResStock default pressure exponent)
        let c_s = 0.000_290_f64;
        let c_w = 0.000_150_f64; // non-zero but wind is zero, so this term vanishes
        let n_i = 0.65_f64;
        let t_zone = 21.0_f64;
        let t_out = 0.0_f64;
        let delta_t = (t_zone - t_out).abs(); // 21 K

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(
                ZoneId(1),
                InfiltrationMethod::AshraeWindStack {
                    c_s,
                    c_w,
                    shielding_coeff: 0.5,
                    n_i,
                },
            )],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        // wind_speed = 0.0 so wind term is zero
        let env = make_env(t_out, 0.0, t_zone, 300.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 1);
        let flow = couplings[0].raw_inf_m3_s;

        // Stack-only expected: Q = c_s × |ΔT|^n_i
        let expected = c_s * delta_t.powf(n_i);
        assert!(
            flow > 0.0,
            "stack infiltration must be non-zero for 21 K temperature difference, got {flow}",
        );
        assert!(
            (flow - expected).abs() < 1e-9,
            "AIM-2 zero-wind flow: expected {expected:.8} m³/s, got {flow:.8} m³/s",
        );
    }

    /// ELA variant: nominal conditions (non-zero wind and stack effect).
    /// Q = ela_cm2 * sqrt(stack_coeff * |ΔT| + wind_coeff * v²) * LPS_PER_CM2_TO_M3PS_PER_CM2
    /// Verify the solver returns a positive, non-trivial flow for known ELA inputs.
    #[test]
    fn infiltration_ela_nominal() {
        // ELA = 100 cm² = 0.01 m²; typical single-family home (LBNL/ASHRAE 136)
        let ela_m2 = 0.01_f64;
        let stack_coeff = 0.000_290_f64;
        let wind_coeff = 0.000_150_f64;
        let t_zone = 21.0_f64;
        let t_out = 0.0_f64;
        let wind_m_s = 3.0_f64;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(
                ZoneId(1),
                InfiltrationMethod::Ela {
                    ela_m2,
                    stack_coeff,
                    wind_coeff,
                },
            )],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(t_out, wind_m_s, t_zone, 300.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 1);
        let flow = couplings[0].raw_inf_m3_s;
        assert!(
            flow > 0.0,
            "ELA infiltration must be positive under stack+wind, got {flow}"
        );

        // Hand-calculate expected: ela_cm2 = 0.01 * 10_000 = 100 cm²
        // driver = stack_coeff * |ΔT| + wind_coeff * v² = 0.000290*21 + 0.000150*9
        // flow_lps_per_cm2 = sqrt(driver); flow_m3_s = ela_cm2 * flow_lps_per_cm2 / 1000
        // (LPS_PER_CM2_TO_M3PS_PER_CM2 = 1/1000)
        let ela_cm2 = ela_m2 * 10_000.0;
        let driver = stack_coeff * (t_zone - t_out).abs() + wind_coeff * wind_m_s.powi(2);
        let expected = ela_cm2 * driver.sqrt() / 1000.0;
        assert!(
            (flow - expected).abs() < 1e-9,
            "ELA flow: expected {expected:.8} m³/s, got {flow:.8} m³/s"
        );
    }

    /// ELA variant: zero wind -- only stack effect drives infiltration.
    /// Q = ela_cm2 * sqrt(stack_coeff * |ΔT|) / 1000
    #[test]
    fn infiltration_ela_zero_wind() {
        let ela_m2 = 0.01_f64;
        let stack_coeff = 0.000_290_f64;
        let wind_coeff = 0.000_150_f64;
        let t_zone = 21.0_f64;
        let t_out = 0.0_f64;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(
                ZoneId(1),
                InfiltrationMethod::Ela {
                    ela_m2,
                    stack_coeff,
                    wind_coeff,
                },
            )],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(t_out, 0.0, t_zone, 300.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        let flow = couplings[0].raw_inf_m3_s;
        let ela_cm2 = ela_m2 * 10_000.0;
        let expected = ela_cm2 * (stack_coeff * (t_zone - t_out).abs()).sqrt() / 1000.0;
        assert!(
            flow > 0.0,
            "stack-only ELA infiltration must be positive, got {flow}"
        );
        assert!(
            (flow - expected).abs() < 1e-9,
            "ELA zero-wind: expected {expected:.8} m³/s, got {flow:.8} m³/s"
        );
    }

    /// Duct leakage interaction with HVAC active: the real CFM25 sample's
    /// 75/25 CFM25 imbalance in a 21,600 ft^3 house reproduces ASHRAE 152's
    /// IP adjusted/baseline ratio through `apply_infiltration_and_ventilation`.
    #[test]
    fn infiltration_duct_leakage_interaction_hvac_on() {
        use hares_physics::constants::CFM_TO_M3_S;
        use hares_physics::units::volume_ft3_to_m3;

        let house_volume_ft3 = 21_600.0_f64;
        let volume_m3 = volume_ft3_to_m3(house_volume_ft3);
        let ach = 0.5_f64;
        let supply = 75.0 * CFM_TO_M3_S;
        let ret = 25.0 * CFM_TO_M3_S;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            supply_duct_leakage_m3_s: supply,
            return_duct_leakage_m3_s: ret,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(5.0, 3.0, 21.0, volume_m3);

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            true,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();
        let adjusted_flow = couplings[0].raw_inf_m3_s;

        // ASHRAE 152 pressurisation evaluated in IP units (CFM). The
        // adjusted/baseline ratio is dimensionless and scales the base flow.
        let base_infil = ach * volume_m3 / 3600.0;
        let infil_fan_off_cfm = 0.35 * house_volume_ft3 / 60.0;
        let imb_cfm = 75.0_f64 - 25.0;
        let adjusted_cfm = (infil_fan_off_cfm.powf(1.5) + imb_cfm.powf(1.5)).powf(0.67);
        let expected = base_infil * (adjusted_cfm / infil_fan_off_cfm);

        assert!(
            (adjusted_flow - expected).abs() < 1e-9,
            "ASHRAE 152 pressurisation: expected {expected:.9} m³/s, got {adjusted_flow:.9} m³/s"
        );
        assert!(
            (adjusted_flow / base_infil - 1.189_668_9).abs() < 1e-6,
            "the IP superposition ratio must be ~1.1896689, got {}",
            adjusted_flow / base_infil
        );
    }

    /// Duct leakage config present but hvac_active = false: no adjustment applied.
    /// raw_inf_m3_s must equal base ACH flow.
    #[test]
    fn infiltration_duct_leakage_hvac_off() {
        let volume_m3 = 300.0_f64;
        let ach = 0.5_f64;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            supply_duct_leakage_m3_s: 0.02,
            return_duct_leakage_m3_s: 0.01,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(5.0, 3.0, 21.0, volume_m3);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        let flow = couplings[0].raw_inf_m3_s;
        let expected = ach * volume_m3 / 3600.0;
        assert!(
            (flow - expected).abs() < 1e-10,
            "HVAC off: duct leakage must not affect infiltration; \
             expected {expected:.6} m³/s, got {flow:.6} m³/s"
        );
    }

    /// The scheduled ventilation flow: the config's declared schedule
    /// column's payload value IS the indoor zone's forced ventilation flow.
    /// Hand-calculated: the payload carries 0.4731 m³/s (the BESTEST 650
    /// fan's 1703.16 m³/h), the constants carry a different rate, and the
    /// coupling's forced flow must read the schedule's value: the
    /// schedule is the flow's most specific input.
    #[test]
    fn scheduled_ventilation_flow_reads_the_schedule_payload() {
        let flow_m3_s = 1703.16_f64 / 3600.0;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            ventilation_flow_m3_s: 0.1,
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                zone_flow_m3_s: HashMap::from([(ZoneId(1), 0.2)]),
                flow_schedule_col: Some(0),
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_env(5.0, 3.0, 21.0, 300.0);
        env.domains.schedule.payload_mut().push(flow_m3_s);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert!(
            (couplings[0].forced_flow_m3_s - flow_m3_s).abs() < 1e-12,
            "the scheduled flow must be the payload's value {flow_m3_s}, got {}",
            couplings[0].forced_flow_m3_s
        );
    }

    /// The schedule column declared but the environment's schedule slot
    /// holding no payload: a typed error naming the read, never a silent
    /// fall-back to the constants.
    #[test]
    fn scheduled_ventilation_flow_without_a_payload_is_a_typed_error() {
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let env = make_env(5.0, 3.0, 21.0, 300.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        let err = apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .expect_err("a declared schedule column with no payload must fail the step");
        assert!(
            err.to_string().contains("schedule payload"),
            "the error must name the missing schedule payload: {err}"
        );
    }

    #[test]
    fn scheduled_ventilation_rejects_negative_flow_rates() {
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![
                (ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 }),
                (ZoneId(2), InfiltrationMethod::Ach { ach: 0.0 }),
            ],
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                zone_flow_schedule_cols: vec![(ZoneId(2), 1)],
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_two_zone_env(5.0, 3.0, 21.0, 20.0, 300.0, 200.0);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        for (payload, bad_column) in [([-0.01, 0.02], 0), ([0.01, -0.02], 1)] {
            *env.domains.schedule.payload_mut() = payload.to_vec();
            let err = apply_infiltration_and_ventilation(
                &config,
                &env,
                None,
                false,
                false,
                None,
                &mut latent,
                &mut couplings,
            )
            .expect_err("a negative scheduled ventilation rate must fail closed");
            assert!(
                err.to_string().contains("non-negative")
                    && err.to_string().contains(&format!("column {bad_column}")),
                "the error names the invalid schedule column: {err}"
            );
            assert!(couplings.is_empty());
        }
    }

    /// No schedule column declared: the constants govern, the payload (if
    /// any) is unread; the constants remain the default configuration.
    #[test]
    fn unscheduled_ventilation_flow_keeps_the_constants() {
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            ventilation_flow_m3_s: 0.1,
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                zone_flow_m3_s: HashMap::new(),
                flow_schedule_col: None,
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_env(5.0, 3.0, 21.0, 300.0);
        env.domains.schedule.payload_mut().push(999.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert!(
            (couplings[0].forced_flow_m3_s - 0.1).abs() < 1e-12,
            "the indoor zone's forced flow must be the global constant, got {}",
            couplings[0].forced_flow_m3_s
        );
    }

    /// One indoor zone at the BESTEST volume and infiltration rate, with the
    /// scheduled fan at 0.4731 m3/s and the requested combination. `None`
    /// leaves the combination field at its default.
    fn scheduled_combination_coupling(
        combination: Option<ScheduledVentilationCombination>,
        balanced: bool,
    ) -> InfiltrationCoupling {
        let mut ventilation = crate::thermal_solver::config::MechanicalVentilationParams {
            flow_schedule_col: Some(0),
            balanced,
            ..Default::default()
        };
        if let Some(combination) = combination {
            ventilation.scheduled_combination = combination;
        }
        if balanced {
            ventilation.sensible_recovery_efficiency = 0.7;
            ventilation.latent_recovery_efficiency = 0.3;
        }
        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_env(5.0, 3.0, 21.0, 129.6);
        env.domains.schedule.payload_mut().push(0.4731);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();
        couplings.remove(0)
    }

    /// ASHRAE 140 Section 7.2.2.1.5: the bestest night-purge fan (0.4731 m3/s)
    /// runs in addition to the 0.5 ACH infiltration (0.0180 m3/s): the
    /// combined flow is 0.4911 m3/s, not the quadrature 0.47344 m3/s. The
    /// component flows stay unscaled so their conductances partition the
    /// combined conductance.
    #[test]
    fn additive_scheduled_ventilation_combines_with_infiltration_without_scaling_components() {
        let c =
            scheduled_combination_coupling(Some(ScheduledVentilationCombination::Additive), false);
        let infiltration_m3_s = 0.5 * 129.6 / 3600.0;
        let forced_m3_s = 0.4731;
        assert!((c.raw_inf_m3_s - infiltration_m3_s).abs() < 1e-12);
        assert!((c.forced_flow_m3_s - forced_m3_s).abs() < 1e-12);
        let additive = infiltration_m3_s + forced_m3_s;
        assert!((additive - 0.4911).abs() < 1e-12);
        assert!(
            (c.combined_flow_m3_s - additive).abs() < 1e-12,
            "additive combination must be {additive} m3/s, got {}",
            c.combined_flow_m3_s
        );
        let quadrature = (infiltration_m3_s * infiltration_m3_s + forced_m3_s * forced_m3_s).sqrt();
        assert!(
            (c.combined_flow_m3_s - quadrature).abs() > 0.01,
            "additive combination must differ from quadrature {quadrature} m3/s"
        );

        let rho = moist_air_density_kg_m3(101_325.0, 5.0, 0.005);
        let cp = hares_physics::constants::CP_DRY_AIR_J_KG_K;
        assert!((c.h_infiltration_w_k - rho * infiltration_m3_s * cp).abs() < 1e-12);
        assert!((c.h_forced_sensible_w_k - rho * forced_m3_s * cp).abs() < 1e-9);
        assert!(c.h_natural_w_k.abs() < 1e-15);
        let partition = c.h_infiltration_w_k + c.h_forced_sensible_w_k + c.h_natural_w_k;
        assert!(
            (partition - c.h_inf_w_k).abs() < 1e-9,
            "component conductances {partition} W/K must sum to h_inf_w_k {} W/K",
            c.h_inf_w_k
        );
    }

    /// An omitted combination stays the default quadrature path bitwise: the
    /// default field and an explicit `Quadrature` produce the same coupling.
    #[test]
    fn omitted_scheduled_combination_keeps_quadrature_behaviour() {
        assert_eq!(
            ScheduledVentilationCombination::default(),
            ScheduledVentilationCombination::Quadrature
        );
        let omitted = scheduled_combination_coupling(None, false);
        let explicit = scheduled_combination_coupling(
            Some(ScheduledVentilationCombination::Quadrature),
            false,
        );
        assert_eq!(
            omitted.combined_flow_m3_s.to_bits(),
            explicit.combined_flow_m3_s.to_bits()
        );
        assert_eq!(omitted.h_inf_w_k.to_bits(), explicit.h_inf_w_k.to_bits());
        assert_eq!(
            omitted.h_infiltration_w_k.to_bits(),
            explicit.h_infiltration_w_k.to_bits()
        );
        let infiltration_m3_s: f64 = 0.5 * 129.6 / 3600.0;
        let quadrature = (infiltration_m3_s * infiltration_m3_s + 0.4731 * 0.4731).sqrt();
        assert!((omitted.combined_flow_m3_s - quadrature).abs() < 1e-12);
        let additive =
            scheduled_combination_coupling(Some(ScheduledVentilationCombination::Additive), false);
        assert!(additive.combined_flow_m3_s > omitted.combined_flow_m3_s);
    }

    /// Balanced ERV/HRV recovery owns its own airflow form: the combination
    /// mode leaves the sensible and latent recovery flows bitwise unchanged.
    #[test]
    fn balanced_recovery_ignores_scheduled_ventilation_combination() {
        let quadrature =
            scheduled_combination_coupling(Some(ScheduledVentilationCombination::Quadrature), true);
        let additive =
            scheduled_combination_coupling(Some(ScheduledVentilationCombination::Additive), true);
        assert_eq!(
            quadrature.combined_flow_m3_s.to_bits(),
            additive.combined_flow_m3_s.to_bits(),
            "balanced sensible flow must ignore the combination mode"
        );
        assert_eq!(
            quadrature.m_dot_lat_kg_s.to_bits(),
            additive.m_dot_lat_kg_s.to_bits(),
            "balanced latent flow must ignore the combination mode"
        );
        assert_eq!(quadrature.h_inf_w_k.to_bits(), additive.h_inf_w_k.to_bits());
        assert_eq!(
            quadrature.h_forced_sensible_w_k.to_bits(),
            additive.h_forced_sensible_w_k.to_bits()
        );

        let infiltration_m3_s = 0.5 * 129.6 / 3600.0;
        let expected_sensible = infiltration_m3_s + 0.4731 * (1.0 - 0.7);
        let expected_latent = infiltration_m3_s + 0.4731 * (1.0 - 0.3);
        let rho = moist_air_density_kg_m3(101_325.0, 5.0, 0.005);
        assert!((quadrature.combined_flow_m3_s - expected_sensible).abs() < 1e-12);
        assert!((quadrature.m_dot_lat_kg_s - rho * expected_latent).abs() < 1e-12);
    }

    /// Additive combination includes natural ventilation as an unscaled
    /// component alongside infiltration and the scheduled fan.
    #[test]
    fn additive_scheduled_ventilation_preserves_natural_flow_and_conductance() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.5 })],
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                flow_schedule_col: Some(0),
                scheduled_combination: ScheduledVentilationCombination::Additive,
                ..Default::default()
            },
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(0.5))],
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let mut env = make_env(15.0, 2.0, 26.0, 129.6);
        env.domains.schedule.payload_mut().push(0.4731);

        let c = natural_vent_coupling(&config, &env, false);
        assert!(c.nat_flow_m3_s > 0.0);
        let expected = (c.raw_inf_m3_s + c.nat_flow_m3_s) + c.forced_flow_m3_s;
        assert!((c.combined_flow_m3_s - expected).abs() < 1e-12);

        let rho = moist_air_density_kg_m3(101_325.0, 15.0, 0.005);
        let cp = hares_physics::constants::CP_DRY_AIR_J_KG_K;
        assert!((c.h_natural_w_k - rho * c.nat_flow_m3_s * cp).abs() < 1e-12);
        let partition = c.h_infiltration_w_k + c.h_natural_w_k + c.h_forced_sensible_w_k;
        assert!((partition - c.h_inf_w_k).abs() < 1e-9);
    }

    /// Natural ventilation open: the passed AFN model's comfort-gated flow
    /// reaches the indoor coupling. The AFN physics is covered in
    /// `hares_physics::natural_ventilation`; this pins the solver wiring from
    /// the config and model into the coupling and its diagnostics.
    #[test]
    fn infiltration_natural_ventilation_open() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(0.5))],
            doorways: Vec::new(),
            multi_zone: false,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let model = natural_ventilation_model(&config);
        // zone=26°C > t_base=22.778°C > outdoor=15°C; w_out=0.005 < 0.0115
        let mut env = make_env(15.0, 2.0, 26.0, 300.0);
        env.weather.outdoor_humidity_ratio = 0.005;

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        let nat_flow = couplings[0].nat_flow_m3_s;
        assert!(
            nat_flow > 0.0,
            "natural ventilation must be open under warm, dry conditions, got {nat_flow}"
        );
        #[cfg(feature = "observe")]
        {
            assert!(couplings[0].natural_ventilation_afn_m3_s > 0.0);
            assert!(
                couplings[0]
                    .natural_ventilation_zone_pressure_pa
                    .is_finite()
            );
            assert!(couplings[0].natural_ventilation_iterations > 0.0);
        }
    }

    /// Natural ventilation closed: zone temp ≤ outdoor temp -- the comfort gate
    /// closes the flow, so nat_flow must be zero.
    #[test]
    fn infiltration_natural_ventilation_closed() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(0.5))],
            doorways: Vec::new(),
            multi_zone: false,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let model = natural_ventilation_model(&config);
        // zone=18°C < outdoor=20°C → gating condition fails
        let env = make_env(20.0, 2.0, 18.0, 300.0);

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        let nat_flow = couplings[0].nat_flow_m3_s;
        assert!(
            nat_flow.abs() < 1e-12,
            "natural ventilation must be zero when zone <= outdoor, got {nat_flow}"
        );
        #[cfg(feature = "observe")]
        {
            assert_eq!(couplings[0].natural_ventilation_afn_m3_s, 0.0);
            assert_eq!(
                couplings[0].natural_ventilation_single_sided_floor_m3_s,
                0.0
            );
            assert!(!couplings[0].natural_ventilation_floor_active);
            assert_eq!(couplings[0].natural_ventilation_zone_pressure_pa, 0.0);
            assert_eq!(couplings[0].natural_ventilation_mass_residual_kg_s, 0.0);
            assert_eq!(couplings[0].natural_ventilation_iterations, 0.0);
        }
    }

    /// Natural ventilation is scoped to the indoor zone only.
    #[test]
    fn infiltration_natural_ventilation_indoor_only() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![
                (ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 }),
                (ZoneId(2), InfiltrationMethod::Ach { ach: 0.0 }),
            ],
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(0.5))],
            doorways: Vec::new(),
            multi_zone: false,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let model = natural_ventilation_model(&config);
        let env = make_two_zone_env(15.0, 2.0, 26.0, 26.0, 300.0, 250.0);

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 2);
        assert!(
            couplings
                .iter()
                .find(|c| c.zone == ZoneId(1))
                .expect("indoor coupling expected")
                .nat_flow_m3_s
                > 0.0,
            "indoor zone should receive natural ventilation"
        );
        assert_eq!(
            couplings
                .iter()
                .find(|c| c.zone == ZoneId(2))
                .expect("other zone coupling expected")
                .nat_flow_m3_s,
            0.0,
            "non-indoor zone must not receive natural ventilation"
        );
    }

    /// Latent output: outdoor humidity ratio > indoor → latent_out must be positive
    /// (moisture flows into the zone).  The magnitude must match
    /// m_dot_lat * H_FG * (w_out - w_zone).
    #[test]
    fn infiltration_latent_output() {
        use super::super::H_FG_J_PER_KG;
        use hares_physics::air_properties::moist_air_density_kg_m3;

        let volume_m3 = 300.0_f64;
        let ach = 0.5_f64;
        let w_indoor = 0.005_f64;
        let w_outdoor = 0.012_f64;
        let t_zone = 21.0_f64;
        let t_out = 10.0_f64;
        let p_pa = 101_325.0_f64;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        let mut env = make_env(t_out, 0.0, t_zone, volume_m3);
        env.weather.outdoor_humidity_ratio = w_outdoor;
        env.zones[0].humidity_ratio = w_indoor;
        env.weather.pressure_kpa = p_pa / 1000.0;

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        let rho = apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        let q_latent = latent
            .iter()
            .find(|(z, _)| *z == ZoneId(1))
            .map(|(_, v)| *v)
            .unwrap_or(0.0);
        assert!(
            q_latent > 0.0,
            "outdoor humidity > indoor → positive latent gain, got {q_latent}"
        );

        // First-principles check: q_latent = rho * Q * H_FG * (w_out - w_in)
        let expected_rho = moist_air_density_kg_m3(p_pa, t_out, w_outdoor);
        assert_eq!(
            rho.to_bits(),
            expected_rho.to_bits(),
            "the solve must return the exact density used for its mass flows"
        );
        let q_flow = ach * volume_m3 / 3600.0;
        let m_dot = expected_rho * q_flow;
        let expected = m_dot * H_FG_J_PER_KG * (w_outdoor - w_indoor);
        assert!(
            (q_latent - expected).abs() / expected < 0.01,
            "latent output: expected ~{expected:.2} W, got {q_latent:.2} W"
        );
    }

    /// Energy decomposition: infiltration + forced_vent + natural_vent ≈ sensible_diagnostic.
    ///
    /// The three scaled components are computed from the combined sensible flow split back
    /// through proportional scaling. Their sum must equal h_inf × (T_out - T_zone)
    /// (the q_sensible_diagnostic_w field), confirming mass conservation through the
    /// flow decomposition logic.
    #[test]
    fn infiltration_energy_decomposition_sums() {
        // Setup: balanced ventilation with known flows so decomposition is deterministic.
        // Forced flow = 0.02 m³/s (balanced ERV, 75% sensible recovery efficiency).
        // Infiltration via ACH=1.0 on 300 m³ zone → 300/3600 = 0.0833 m³/s.
        // With balanced ventilation: sensible_flow = nat_flow + forced × (1 - 0.75).
        let volume_m3 = 300.0_f64;
        let ach = 1.0_f64;
        let forced_m3_s = 0.02_f64;
        let sens_recovery = 0.75_f64;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            ventilation_flow_m3_s: forced_m3_s,
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                balanced: true,
                sensible_recovery_efficiency: sens_recovery,
                latent_recovery_efficiency: 0.0,
                zone_flow_m3_s: HashMap::new(),
                flow_schedule_col: None,
                flow_models: Vec::new(),
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        // Cold outdoor → large ΔT to produce a measurable sensible gain.
        let env = make_env(-10.0, 3.0, 21.0, volume_m3);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();

        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 1);
        let c = &couplings[0];

        // The three diagnostic components must sum to the overall sensible diagnostic.
        // q_sensible_diagnostic = h_inf × (T_out - T_zone); components are scaled
        // re-attributions of the same combined flow, so their sum must equal it.
        let decomposition_sum = c.q_infiltration_w + c.q_forced_vent_w + c.q_natural_vent_w;
        assert!(
            (decomposition_sum - c.q_sensible_diagnostic_w).abs() < 0.01,
            "energy decomposition sum {decomposition_sum:.4} W ≠ q_sensible_diagnostic \
             {:.4} W (diff = {:.6} W)",
            c.q_sensible_diagnostic_w,
            (decomposition_sum - c.q_sensible_diagnostic_w).abs(),
        );

        // The component conductances partition h_inf_w_k: the committed-
        // temperature recompute multiplies each by the same (T_forcing − T_zone),
        // so the identity is what makes the component gains sum to the combined
        // airflow sensible gain at the post-step temperature.
        let h_sum = c.h_infiltration_w_k + c.h_forced_sensible_w_k + c.h_natural_w_k;
        assert!(
            (h_sum - c.h_inf_w_k).abs() < 1e-12,
            "component conductances {h_sum:.15} W/K ≠ h_inf_w_k {:.15} W/K",
            c.h_inf_w_k,
        );
        // Each component gain is its conductance times the same temperature gap.
        let delta_t_c = c.t_forcing_c - 21.0;
        for (component_w, conductance_w_k) in [
            (c.q_infiltration_w, c.h_infiltration_w_k),
            (c.q_forced_vent_w, c.h_forced_sensible_w_k),
            (c.q_natural_vent_w, c.h_natural_w_k),
        ] {
            assert!(
                (component_w - conductance_w_k * delta_t_c).abs() < 1e-9,
                "component gain {component_w:.6} W ≠ conductance {conductance_w_k:.6} W/K \
                 × ΔT {delta_t_c:.6} K",
            );
        }

        // Sanity: sensible diagnostic must be negative (cold outdoor → heat loss).
        assert!(
            c.q_sensible_diagnostic_w < 0.0,
            "cold outdoor must produce heat loss, got {:.2} W",
            c.q_sensible_diagnostic_w,
        );
    }

    // -------------------------------------------------------------------------
    // Regression test for ERV/HRV bypass/defrost effectiveness not
    // propagated to the thermal solver.
    //
    // The bug: `ThermalSolverConfig.ventilation.sensible_recovery_efficiency` is
    // set once at init from rated values and never updated per-timestep.  When
    // bypass is active the infiltration solver should receive 0.0 effectiveness
    // (full outdoor load), but instead it sees the rated 0.75 value — a 4×
    // underestimate of the ventilation sensible load.
    //
    // These tests confirm the *solver* contract: if the caller correctly propagates
    // effectiveness = 0.0 (bypass) the sensible flow is forced_flow × 1.0;
    // with effectiveness = 0.75 (rated) it is forced_flow × 0.25.  The 4× ratio
    // is the energy-balance error that occurs whenever the propagation is absent.
    // -------------------------------------------------------------------------

    /// Bypass active (effectiveness = 0.0): ventilation sensible flow must equal
    /// the full forced flow rate (no heat recovery).
    ///
    /// This is the *correct* path — it verifies that the solver produces the right
    /// answer when the orchestration layer has propagated `eff_s = 0.0`.  The
    /// complementary test below shows the wrong answer produced by the stale rated
    /// value.
    #[test]
    fn bypass_zero_effectiveness_gives_full_ventilation_load() {
        let forced_m3_s = 0.03_f64;

        // Bypass active: effectiveness = 0.0
        let config_bypass = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![],
            ventilation_flow_m3_s: forced_m3_s,
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                balanced: true,
                sensible_recovery_efficiency: 0.0, // bypass: no recovery
                latent_recovery_efficiency: 0.0,
                zone_flow_m3_s: HashMap::new(),
                flow_schedule_col: None,
                flow_models: Vec::new(),
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        // Cold outdoor → large ΔT for a measurable load.
        let env = make_env(-10.0, 0.0, 20.0, 200.0);
        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &config_bypass,
            &env,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();

        assert_eq!(couplings.len(), 1, "expected one zone coupling");
        let c = &couplings[0];

        // With effectiveness = 0.0: sensible_flow = forced_flow × (1 - 0.0) = forced_flow
        // h_inf_w_k = rho × forced_flow × cp (rho depends on moist air, ~1.2–1.33 kg/m³)
        // Just confirm it is in the expected ballpark: rho ∈ [1.1, 1.4], so h_inf ∈ [33, 51] W/K.
        let expected_h_inf_approx = 1.2 * forced_m3_s * hares_physics::constants::CP_DRY_AIR_J_KG_K;
        assert!(
            c.h_inf_w_k > expected_h_inf_approx * 0.85
                && c.h_inf_w_k < expected_h_inf_approx * 1.20,
            "bypass: h_inf_w_k should be ≈ forced_flow × rho × cp ≈ {expected_h_inf_approx:.2} W/K, got {:.2} W/K",
            c.h_inf_w_k
        );

        // q_forced_vent_w should dominate (no infiltration configured)
        assert!(
            c.q_forced_vent_w < -1.0,
            "bypass: forced vent sensible gain must be a significant heat loss (cold outdoor), got {:.2} W",
            c.q_forced_vent_w
        );
    }

    /// Rated effectiveness (0.75) gives a 4× smaller forced-ventilation sensible load
    /// than bypass effectiveness (0.0) at the same conditions.
    ///
    /// This is the ratio that the bug silently applies when bypass is active but the
    /// orchestration layer has NOT updated `sensible_recovery_efficiency`.  Confirming
    /// the 4× ratio documents exactly what goes wrong when the fix is absent.
    #[test]
    fn rated_vs_bypass_effectiveness_ratio_is_4x() {
        let forced_m3_s = 0.03_f64;

        let make_config = |eff: f64| ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![],
            ventilation_flow_m3_s: forced_m3_s,
            ventilation: crate::thermal_solver::config::MechanicalVentilationParams {
                balanced: true,
                sensible_recovery_efficiency: eff,
                latent_recovery_efficiency: 0.0,
                zone_flow_m3_s: HashMap::new(),
                flow_schedule_col: None,
                flow_models: Vec::new(),
                ..Default::default()
            },
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        let env = make_env(-10.0, 0.0, 20.0, 200.0);

        let mut lat_bypass: Vec<(ZoneId, f64)> = Vec::new();
        let mut coup_bypass: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &make_config(0.0),
            &env,
            None,
            false,
            false,
            None,
            &mut lat_bypass,
            &mut coup_bypass,
        )
        .unwrap();

        let mut lat_rated: Vec<(ZoneId, f64)> = Vec::new();
        let mut coup_rated: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &make_config(0.75),
            &env,
            None,
            false,
            false,
            None,
            &mut lat_rated,
            &mut coup_rated,
        )
        .unwrap();

        let h_bypass = coup_bypass[0].h_inf_w_k;
        let h_rated = coup_rated[0].h_inf_w_k;

        // With balanced ventilation and no infiltration:
        //   bypass  (eff=0.00): sensible_flow = forced * (1 - 0.00) = 1.00 × forced
        //   rated   (eff=0.75): sensible_flow = forced * (1 - 0.75) = 0.25 × forced
        // Ratio = 4.0
        let ratio = h_bypass / h_rated;
        assert!(
            (ratio - 4.0).abs() < 0.01,
            "bypass/rated h_inf ratio must be 4.0 (energy-balance error), got {ratio:.4}"
        );
    }

    /// Infiltration sensible conductance must be reduced at Denver altitude (~1609 m,
    /// ISA standard pressure ≈ 83431 Pa) by ~17% versus sea level, confirming that
    /// the altitude-aware density computation flows through the infiltration coupling.
    ///
    /// ASHRAE HoF 2021 §1.8 Eq.28; ISA 1976 / ICAO Doc 7488.
    /// Acceptance criterion: "Run a BESTEST case with site elevation set
    /// to Denver and verify the infiltration sensible load differs from sea-level by
    /// the expected ~17%."  This unit test covers the same physics path
    /// (`apply_infiltration_and_ventilation` → `h_inf_w_k`) at a lower integration
    /// level, satisfying the criterion.
    #[test]
    fn infiltration_sensible_conductance_reduced_at_denver_altitude() {
        let volume_m3 = 300.0_f64;
        let ach = 0.5_f64;
        let t_zone = 21.0_f64;
        let t_out = 5.0_f64;

        let p_sea = standard_pressure_pa(0.0);
        let p_denver = standard_pressure_pa(1609.0);

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach })],
            ..ThermalSolverConfig::new(ZoneId(1))
        };

        // Sea-level case
        let mut env_sea = make_env(t_out, 0.0, t_zone, volume_m3);
        env_sea.weather.pressure_kpa = p_sea / 1000.0;

        let mut latent: Vec<(ZoneId, f64)> = Vec::new();
        let mut couplings: Vec<InfiltrationCoupling> = Vec::new();
        apply_infiltration_and_ventilation(
            &config,
            &env_sea,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();
        let h_inf_sea = couplings[0].h_inf_w_k;

        // Denver case
        let mut env_denver = make_env(t_out, 0.0, t_zone, volume_m3);
        env_denver.weather.pressure_kpa = p_denver / 1000.0;

        latent.clear();
        couplings.clear();
        apply_infiltration_and_ventilation(
            &config,
            &env_denver,
            None,
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .unwrap();
        let h_inf_denver = couplings[0].h_inf_w_k;

        let reduction_pct = (1.0 - h_inf_denver / h_inf_sea) * 100.0;
        assert!(
            reduction_pct > 15.0 && reduction_pct < 20.0,
            "Denver infiltration sensible conductance reduction: {reduction_pct:.1}% \
             (expected ~17%, outside [15, 20]%)"
        );
    }
    /// An unavailable period's `NaturalVentilation` option applies to the
    /// step whatever the period's type: `always unavailable` closes the
    /// step's natural ventilation flow, `always available` and `regular
    /// schedule` leave it (OpenStudio-HPXML applies the option to the
    /// natural-ventilation availability schedule through the same period
    /// rules, `resources/airflow.rb:337, 570-597`, v1.12.0).
    #[test]
    fn natural_ventilation_option_applies_to_every_period() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            natural_ventilation: vec![(ZoneId(1), NaturalVentilationConfig::from_window_area(2.0))],
            doorways: Vec::new(),
            multi_zone: false,
            ..ThermalSolverConfig::new(ZoneId(1))
        };
        let model = natural_ventilation_model(&config);
        // A warm zone against a mild outdoor: the physics produces flow.
        let mut env = make_env(15.0, 2.0, 25.0, 200.0);
        let flow = |env: &EnvironmentState| {
            let mut latent: Vec<(ZoneId, f64)> = Vec::new();
            let mut couplings: Vec<InfiltrationCoupling> = Vec::new();
            apply_infiltration_and_ventilation(
                &config,
                env,
                Some(&model),
                false,
                false,
                None,
                &mut latent,
                &mut couplings,
            )
            .unwrap();
            couplings[0].q_natural_vent_w
        };
        // The zone is warmer than the outdoor: the flow is a heat loss
        // (negative W), nonzero while available.
        let available = flow(&env);
        assert!(
            available < 0.0,
            "the physics produces natural ventilation flow: {available}"
        );

        env.unavailable_periods.natural_ventilation = Some(false);
        assert_eq!(flow(&env), 0.0, "always unavailable closes the step's flow");
        env.unavailable_periods.natural_ventilation = Some(true);
        assert!(
            flow(&env) == available,
            "always available leaves the flow on bits"
        );
        env.unavailable_periods.natural_ventilation = None;
        assert!(flow(&env) == available, "regular schedule leaves the flow");
    }

    #[test]
    fn failed_afn_solve_clears_couplings_from_earlier_zones() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(2),
            infiltration: vec![
                (ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 }),
                (ZoneId(2), InfiltrationMethod::Ach { ach: 0.0 }),
            ],
            natural_ventilation: vec![(
                ZoneId(2),
                NaturalVentilationConfig {
                    open_fraction: f64::NAN,
                    ..NaturalVentilationConfig::from_window_area(1.0)
                },
            )],
            ..ThermalSolverConfig::new(ZoneId(2))
        };
        let model = natural_ventilation_model(&config);
        let env = make_two_zone_env(15.0, 2.0, 24.0, 26.0, 200.0, 300.0);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();

        let err = apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .expect_err("the invalid open fraction fails the indoor zone's AFN solve");
        assert!(err.to_string().contains("open_fraction"));
        assert!(
            couplings.is_empty(),
            "an error after another zone's coupling must not leave a partial result"
        );
    }

    #[test]
    fn malformed_inputs_still_fail_closed_when_comfort_gate_is_closed() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        // Zone 2 is the indoor zone at 18 C against 5 C outdoors (below
        // t_base_c = 22.778 C), so the comfort gate is closed. Invalid runtime
        // inputs must still fail closed and clear earlier zone couplings.
        let base_config = ThermalSolverConfig {
            indoor_zone_id: ZoneId(2),
            infiltration: vec![
                (ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 }),
                (ZoneId(2), InfiltrationMethod::Ach { ach: 0.0 }),
            ],
            natural_ventilation: vec![(ZoneId(2), NaturalVentilationConfig::from_window_area(1.0))],
            doorways: Vec::new(),
            multi_zone: false,
            ..ThermalSolverConfig::new(ZoneId(2))
        };
        let model = natural_ventilation_model(&base_config);

        // Case 1: NaN wind direction with closed comfort gate.
        let mut env_bad_wind = make_two_zone_env(5.0, 2.0, 18.0, 18.0, 200.0, 300.0);
        env_bad_wind.weather.wind_dir_deg = f64::NAN;
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        let err = apply_infiltration_and_ventilation(
            &base_config,
            &env_bad_wind,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .expect_err("NaN wind direction must fail closed even when comfort gate is closed");
        assert!(err.to_string().contains("wind_direction_deg"));
        assert!(couplings.is_empty());

        // Case 2: NaN open_fraction with closed comfort gate.
        let bad_fraction_config = ThermalSolverConfig {
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            natural_ventilation: vec![(
                ZoneId(2),
                NaturalVentilationConfig {
                    open_fraction: f64::NAN,
                    ..NaturalVentilationConfig::from_window_area(1.0)
                },
            )],
            ..base_config
        };
        let env_closed = make_two_zone_env(5.0, 2.0, 18.0, 18.0, 200.0, 300.0);
        latent.clear();
        couplings.clear();
        let err = apply_infiltration_and_ventilation(
            &bad_fraction_config,
            &env_closed,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        )
        .expect_err("NaN open_fraction must fail closed even when comfort gate is closed");
        assert!(err.to_string().contains("open_fraction"));
        assert!(couplings.is_empty());
    }

    #[test]
    fn selected_scheduled_flow_reports_read_errors() {
        let config = ThermalSolverConfig::new(ZoneId(1));
        let env = make_env(5.0, 3.0, 21.0, 300.0);
        assert_eq!(selected_scheduled_flow_m3_s(&config, &env).unwrap(), None);

        let mut declared = config.clone();
        declared.ventilation.flow_schedule_col = Some(0);
        // No schedule payload: the read errors, and the error is returned for
        // the caller to treat as a miss.
        assert!(selected_scheduled_flow_m3_s(&declared, &env).is_err());
    }

    // ── Operable-window control policy ─────────────────────────────

    /// Build a one-zone solver config whose natural-ventilation policy is the
    /// supplied one.
    fn policy_config(policy: NaturalVentilationPolicy) -> ThermalSolverConfig {
        use crate::thermal_solver::config::NaturalVentilationConfig;
        let base = NaturalVentilationConfig::from_window_area(1.0);
        ThermalSolverConfig {
            indoor_zone_id: ZoneId(1),
            infiltration: vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })],
            natural_ventilation: vec![(
                ZoneId(1),
                NaturalVentilationConfig {
                    openings: base.openings,
                    terrain: base.terrain,
                    open_fraction: base.open_fraction,
                    max_ach: base.max_ach,
                    close_on_hvac: true,
                    policy,
                },
            )],
            ..ThermalSolverConfig::new(ZoneId(1))
        }
    }

    fn schedule(value: f64) -> hares_types::ScheduleSource {
        hares_types::ScheduleSource::DailyProfile {
            weekday: [value; 24],
            weekend: [value; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        }
    }

    fn natural_vent_coupling(
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        close_windows: bool,
    ) -> InfiltrationCoupling {
        let model = natural_ventilation_model(config);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        apply_infiltration_and_ventilation(
            config,
            env,
            Some(&model),
            false,
            close_windows,
            None,
            &mut latent,
            &mut couplings,
        )
        .expect("the policy solve succeeds");
        couplings
            .into_iter()
            .find(|c| c.zone == ZoneId(1))
            .expect("the indoor zone has an airflow coupling")
    }

    fn natural_vent_flow_m3_s(
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        close_windows: bool,
    ) -> f64 {
        natural_vent_coupling(config, env, close_windows).nat_flow_m3_s
    }

    fn natural_vent_coupling_with_override(
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        close_windows: bool,
        open_fraction_override: Option<f64>,
    ) -> InfiltrationCoupling {
        let model = natural_ventilation_model(config);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        apply_infiltration_and_ventilation(
            config,
            env,
            Some(&model),
            false,
            close_windows,
            open_fraction_override,
            &mut latent,
            &mut couplings,
        )
        .expect("the policy solve succeeds");
        couplings
            .into_iter()
            .find(|c| c.zone == ZoneId(1))
            .expect("the indoor zone has an airflow coupling")
    }

    fn natural_vent_flow_with_override(
        config: &ThermalSolverConfig,
        env: &EnvironmentState,
        close_windows: bool,
        open_fraction_override: Option<f64>,
    ) -> f64 {
        natural_vent_coupling_with_override(config, env, close_windows, open_fraction_override)
            .nat_flow_m3_s
    }

    fn policy_config_with(
        policy: NaturalVentilationPolicy,
        open_fraction: f64,
        max_ach: f64,
    ) -> ThermalSolverConfig {
        let mut config = policy_config(policy);
        let nv = config
            .natural_ventilation
            .first_mut()
            .map(|(_, nv)| nv)
            .expect("policy_config declares natural ventilation");
        nv.open_fraction = open_fraction;
        nv.max_ach = max_ach;
        config
    }

    #[test]
    fn scheduled_policy_bypasses_the_comfort_gate_for_reverse_stack() {
        use crate::thermal_solver::config::{NaturalVentilationConfig, NaturalVentilationPolicy};
        // Zone 18 C against 25 C outdoors: the comfort gate would close, but a
        // scheduled policy bypasses it for night flush / reverse stack.
        let config = policy_config(NaturalVentilationPolicy::Scheduled {
            schedule: schedule(1.0),
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        });
        let env = make_env(25.0, 3.0, 18.0, 300.0);
        assert!(
            natural_vent_flow_m3_s(&config, &env, false) > 0.0,
            "a scheduled reverse-stack step must ventilate"
        );

        // The same conditions under AutomaticComfort close the gate.
        let auto = policy_config(NaturalVentilationPolicy::AutomaticComfort {
            t_base_c: NaturalVentilationConfig::DEFAULT_T_BASE_C,
            max_outdoor_humidity_ratio: Some(
                NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO,
            ),
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
            schedule: None,
        });
        assert_eq!(
            natural_vent_flow_m3_s(&auto, &env, false),
            0.0,
            "the comfort gate closes when the zone is cooler than the outdoors"
        );
    }

    #[test]
    fn forced_open_opens_regardless_of_the_comfort_gate() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;
        let config = policy_config(NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        });
        // A normal stack (outdoors cooler) and a reverse stack (outdoors
        // warmer) both open: the policy bypasses the comfort gate either way.
        for (t_out_c, label) in [(5.0, "normal stack"), (25.0, "reverse stack")] {
            let env = make_env(t_out_c, 3.0, 18.0, 300.0);
            assert!(
                natural_vent_flow_m3_s(&config, &env, false) > 0.0,
                "forced_open must ventilate under a {label}"
            );
        }
    }

    #[test]
    fn no_vent_yields_zero_flow_without_an_afn_solve() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;
        let config = policy_config(NaturalVentilationPolicy::NoVent);
        let env = make_env(5.0, 3.0, 26.0, 300.0);
        let coupling = natural_vent_coupling(&config, &env, false);
        assert_eq!(coupling.nat_flow_m3_s, 0.0);
        #[cfg(feature = "observe")]
        assert_eq!(
            coupling.natural_ventilation_iterations, 0.0,
            "a disabled policy short-circuits before the AFN solve"
        );
    }

    #[test]
    fn outdoor_cutoffs_close_a_forced_open_policy() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;
        let config = policy_config(NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: Some(10.0),
            max_outdoor_temp_c: Some(20.0),
        });
        let env = make_env(5.0, 3.0, 18.0, 300.0);
        assert_eq!(
            natural_vent_flow_m3_s(&config, &env, false),
            0.0,
            "the minimum outdoor temperature cutoff closes the step"
        );
        let warm = make_env(15.0, 3.0, 18.0, 300.0);
        assert!(natural_vent_flow_m3_s(&config, &warm, false) > 0.0);
        let hot = make_env(25.0, 3.0, 18.0, 300.0);
        assert_eq!(
            natural_vent_flow_m3_s(&config, &hot, false),
            0.0,
            "the maximum outdoor temperature cutoff closes the step"
        );

        // The humidity cutoff closes at equality with the environment's
        // 0.005 kg/kg, not only above it.
        let humid = policy_config(NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: Some(0.005),
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        });
        assert_eq!(
            natural_vent_flow_m3_s(&humid, &warm, false),
            0.0,
            "the humidity cutoff closes the step"
        );
    }

    #[test]
    fn automatic_comfort_schedule_multiplies_the_opening_fraction() {
        use crate::thermal_solver::config::{NaturalVentilationConfig, NaturalVentilationPolicy};
        let with_schedule = |fraction: f64| {
            policy_config(NaturalVentilationPolicy::AutomaticComfort {
                t_base_c: NaturalVentilationConfig::DEFAULT_T_BASE_C,
                max_outdoor_humidity_ratio: Some(
                    NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO,
                ),
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
                schedule: Some(schedule(fraction)),
            })
        };
        // Zone 26 C against 5 C outdoors is above the comfort base, so the
        // gate is open and the schedule is the only variable.
        let env = make_env(5.0, 3.0, 26.0, 300.0);
        let full = natural_vent_flow_m3_s(&with_schedule(1.0), &env, false);
        let half = natural_vent_flow_m3_s(&with_schedule(0.5), &env, false);
        assert!(full > 0.0, "the open gate ventilates");
        assert!(
            half > 0.0 && half < full,
            "the schedule scales the opening fraction: half {half} vs full {full}"
        );
    }

    #[test]
    fn unavailable_period_three_state_precedence_over_the_schedule() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;
        // A closed schedule hour.
        let config = policy_config(NaturalVentilationPolicy::Scheduled {
            schedule: schedule(0.0),
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        });
        let env = make_env(25.0, 3.0, 18.0, 300.0);
        assert_eq!(
            natural_vent_flow_m3_s(&config, &env, false),
            0.0,
            "the regular schedule governs when no period flag is set"
        );

        let mut always_available = env.clone();
        always_available.unavailable_periods.natural_ventilation = Some(true);
        assert!(
            natural_vent_flow_m3_s(&config, &always_available, false) > 0.0,
            "an always-available period overrides the closed schedule hour"
        );

        let mut always_unavailable = env.clone();
        always_unavailable.unavailable_periods.natural_ventilation = Some(false);
        assert_eq!(
            natural_vent_flow_m3_s(&config, &always_unavailable, false),
            0.0,
            "an always-unavailable period closes the step"
        );
    }

    #[test]
    fn hvac_interlock_closes_the_open_windows() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;
        let config = policy_config(NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        });
        let env = make_env(5.0, 3.0, 26.0, 300.0);
        assert!(natural_vent_flow_m3_s(&config, &env, false) > 0.0);
        assert_eq!(
            natural_vent_flow_m3_s(&config, &env, true),
            0.0,
            "the HVAC interlock closes the windows"
        );
    }

    #[test]
    fn natural_ventilation_override_replaces_the_policy_fraction_across_active_policies() {
        use crate::thermal_solver::config::{NaturalVentilationConfig, NaturalVentilationPolicy};

        let env = make_env(5.0, 3.0, 26.0, 300.0);

        // Scheduled: configured open_fraction 0.4 times schedule 0.5 is
        // replaced outright by 0.8, not scaled by the schedule. The reference
        // sets the configured fraction to 0.8 with a unit schedule, so the
        // flow must match bitwise.
        let scheduled_override = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: schedule(0.5),
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.4,
            20.0,
        );
        let scheduled_reference = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: schedule(1.0),
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.8,
            20.0,
        );
        let override_flow =
            natural_vent_flow_with_override(&scheduled_override, &env, false, Some(0.8));
        let reference_flow = natural_vent_flow_m3_s(&scheduled_reference, &env, false);
        assert!(
            override_flow > 0.0,
            "the scheduled override opens the windows"
        );
        assert_eq!(
            override_flow.to_bits(),
            reference_flow.to_bits(),
            "Scheduled with 0.5 schedule and 0.8 override must equal configured 0.8"
        );

        // ForcedOpen: the override replaces the configured fraction.
        let forced_override = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.35,
            20.0,
        );
        let forced_reference = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.8,
            20.0,
        );
        let forced_override_flow =
            natural_vent_flow_with_override(&forced_override, &env, false, Some(0.8));
        let forced_reference_flow = natural_vent_flow_m3_s(&forced_reference, &env, false);
        assert!(forced_override_flow > 0.0);
        assert_eq!(
            forced_override_flow.to_bits(),
            forced_reference_flow.to_bits(),
            "ForcedOpen override replaces the configured open fraction"
        );

        // AutomaticComfort: a closed schedule would zero the flow, but the
        // override replaces the configured times scheduled fraction outright
        // while still passing the comfort gate.
        let comfort_override = policy_config_with(
            NaturalVentilationPolicy::AutomaticComfort {
                t_base_c: NaturalVentilationConfig::DEFAULT_T_BASE_C,
                max_outdoor_humidity_ratio: Some(
                    NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO,
                ),
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
                schedule: Some(schedule(0.0)),
            },
            0.35,
            20.0,
        );
        let comfort_reference = policy_config_with(
            NaturalVentilationPolicy::AutomaticComfort {
                t_base_c: NaturalVentilationConfig::DEFAULT_T_BASE_C,
                max_outdoor_humidity_ratio: Some(
                    NaturalVentilationConfig::DEFAULT_MAX_OUTDOOR_HUMIDITY_RATIO,
                ),
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
                schedule: None,
            },
            0.8,
            20.0,
        );
        let comfort_override_flow =
            natural_vent_flow_with_override(&comfort_override, &env, false, Some(0.8));
        let comfort_reference_flow = natural_vent_flow_m3_s(&comfort_reference, &env, false);
        assert!(comfort_override_flow > 0.0);
        assert_eq!(
            comfort_override_flow.to_bits(),
            comfort_reference_flow.to_bits(),
            "AutomaticComfort override replaces the configured times scheduled fraction"
        );

        // NoVent: an override cannot enable the AFN.
        let no_vent = policy_config_with(NaturalVentilationPolicy::NoVent, 0.2, 20.0);
        let coupling = natural_vent_coupling_with_override(&no_vent, &env, false, Some(1.0));
        assert_eq!(coupling.nat_flow_m3_s, 0.0);
        #[cfg(feature = "observe")]
        assert_eq!(coupling.natural_ventilation_iterations, 0.0);
    }

    #[test]
    fn natural_ventilation_override_skips_the_schedule_read() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;

        // A ColumnRef with no schedule payload errors when evaluated. With an
        // override the schedule is skipped, so the solve succeeds; without
        // one the read error still surfaces.
        let config = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: hares_types::ScheduleSource::ColumnRef {
                    col_idx: 5,
                    boundary: hares_types::BoundaryPolicy::Wrap,
                },
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.2,
            20.0,
        );
        let env = make_env(5.0, 3.0, 26.0, 300.0);
        let model = natural_ventilation_model(&config);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        let without = apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            None,
            &mut latent,
            &mut couplings,
        );
        assert!(
            without.is_err(),
            "without an override the missing schedule column fails closed"
        );
        couplings.clear();
        let with = apply_infiltration_and_ventilation(
            &config,
            &env,
            Some(&model),
            false,
            false,
            Some(0.8),
            &mut latent,
            &mut couplings,
        );
        assert!(
            with.is_ok(),
            "the override skips the schedule read: {with:?}"
        );
        let coupling = couplings
            .iter()
            .find(|c| c.zone == ZoneId(1))
            .expect("the indoor zone coupling is present");
        assert!(coupling.nat_flow_m3_s > 0.0);
    }

    #[test]
    fn natural_ventilation_override_keeps_gates_cutoffs_interlock_and_cap() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;

        // AutomaticComfort temperature gate: below t_base and reverse-stack
        // both stay closed under an override.
        let comfort = policy_config_with(
            NaturalVentilationPolicy::AutomaticComfort {
                t_base_c: 22.778,
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
                schedule: None,
            },
            0.2,
            20.0,
        );
        let cold_zone = make_env(5.0, 3.0, 20.0, 300.0);
        assert_eq!(
            natural_vent_flow_with_override(&comfort, &cold_zone, false, Some(1.0)),
            0.0,
            "the comfort base gates an override"
        );
        let reverse_stack = make_env(25.0, 3.0, 18.0, 300.0);
        assert_eq!(
            natural_vent_flow_with_override(&comfort, &reverse_stack, false, Some(1.0)),
            0.0,
            "the reverse-stack gate removes an override"
        );

        // Outdoor temperature and humidity cutoffs apply under an override.
        let cutoff = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: Some(10.0),
                max_outdoor_temp_c: Some(20.0),
            },
            0.2,
            20.0,
        );
        let cold = make_env(5.0, 3.0, 26.0, 300.0);
        let warm = make_env(15.0, 3.0, 26.0, 300.0);
        let hot = make_env(25.0, 3.0, 26.0, 300.0);
        assert_eq!(
            natural_vent_flow_with_override(&cutoff, &cold, false, Some(1.0)),
            0.0,
            "the minimum outdoor temperature cutoff closes an override"
        );
        assert_eq!(
            natural_vent_flow_with_override(&cutoff, &hot, false, Some(1.0)),
            0.0,
            "the maximum outdoor temperature cutoff closes an override"
        );
        assert!(
            natural_vent_flow_with_override(&cutoff, &warm, false, Some(1.0)) > 0.0,
            "in-band conditions allow the override"
        );
        let humid = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: Some(0.005),
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.2,
            20.0,
        );
        assert_eq!(
            natural_vent_flow_with_override(&humid, &warm, false, Some(1.0)),
            0.0,
            "the humidity cutoff closes an override at equality"
        );

        // UnavailablePeriod(Some(false)) still closes every active policy,
        // including a scheduled policy whose override would otherwise open.
        let scheduled = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: schedule(1.0),
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.2,
            20.0,
        );
        let forced = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.2,
            20.0,
        );
        let open_env = make_env(15.0, 3.0, 26.0, 300.0);
        for (policy, config) in [
            ("scheduled", &scheduled),
            ("forced_open", &forced),
            ("automatic_comfort", &comfort),
        ] {
            let mut unavailable = open_env.clone();
            unavailable.unavailable_periods.natural_ventilation = Some(false);
            assert_eq!(
                natural_vent_flow_with_override(config, &unavailable, false, Some(1.0)),
                0.0,
                "UnavailablePeriod(Some(false)) closes {policy} under an override"
            );
            let mut available = open_env.clone();
            available.unavailable_periods.natural_ventilation = Some(true);
            assert!(
                natural_vent_flow_with_override(config, &available, false, Some(1.0)) > 0.0,
                "UnavailablePeriod(Some(true)) keeps {policy} open under an override"
            );
        }

        // The HVAC interlock still closes the windows.
        assert_eq!(
            natural_vent_flow_with_override(&forced, &open_env, true, Some(1.0)),
            0.0,
            "the HVAC interlock closes an overridden window"
        );

        // max_ach still caps the overridden flow; the cap is the exact
        // min(physical flow, max_ach * volume / 3600).
        let uncapped = natural_vent_flow_with_override(&forced, &open_env, false, Some(1.0));
        let capped_config = policy_config_with(
            NaturalVentilationPolicy::ForcedOpen {
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.2,
            0.1,
        );
        let capped = natural_vent_flow_with_override(&capped_config, &open_env, false, Some(1.0));
        let expected_cap = 0.1_f64 * 300.0 / 3600.0;
        assert!(
            uncapped > expected_cap,
            "the fixture must exceed the cap: uncapped={uncapped}, cap={expected_cap}"
        );
        assert_eq!(capped.to_bits(), expected_cap.to_bits());

        // Some(0.0) short-circuits the AFN solve.
        let coupling = natural_vent_coupling_with_override(&forced, &open_env, false, Some(0.0));
        assert_eq!(coupling.nat_flow_m3_s, 0.0);
        #[cfg(feature = "observe")]
        {
            assert_eq!(coupling.natural_ventilation_iterations, 0.0);
            assert_eq!(coupling.nv_requested_open_fraction, 0.0);
        }
    }

    #[test]
    fn natural_ventilation_override_is_a_zero_flow_noop_without_apertures() {
        use crate::thermal_solver::config::NaturalVentilationConfig;

        let mut config = ThermalSolverConfig::new(ZoneId(1));
        config.infiltration = vec![(ZoneId(1), InfiltrationMethod::Ach { ach: 0.0 })];
        let mut nv = NaturalVentilationConfig::from_window_area(1.0);
        nv.openings.clear();
        nv.policy = NaturalVentilationPolicy::ForcedOpen {
            max_outdoor_humidity_ratio: None,
            min_outdoor_temp_c: None,
            max_outdoor_temp_c: None,
        };
        config.natural_ventilation = vec![(ZoneId(1), nv)];
        let env = make_env(5.0, 3.0, 26.0, 300.0);
        let mut latent = Vec::new();
        let mut couplings = Vec::new();
        // The solver builds no AFN model when the openings are empty; the
        // override must be a zero-flow no-op on that path.
        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            Some(1.0),
            &mut latent,
            &mut couplings,
        )
        .expect("an unconfigured/zero-aperture home remains a no-op");
        let coupling = couplings
            .iter()
            .find(|c| c.zone == ZoneId(1))
            .expect("the indoor zone coupling is present");
        assert_eq!(coupling.nat_flow_m3_s, 0.0);

        // The same with no natural-ventilation configuration at all.
        config.natural_ventilation = Vec::new();
        couplings.clear();
        apply_infiltration_and_ventilation(
            &config,
            &env,
            None,
            false,
            false,
            Some(1.0),
            &mut latent,
            &mut couplings,
        )
        .expect("an unconfigured home remains a no-op");
        assert_eq!(
            couplings
                .iter()
                .find(|c| c.zone == ZoneId(1))
                .expect("the indoor zone coupling is present")
                .nat_flow_m3_s,
            0.0
        );
    }

    #[test]
    fn natural_ventilation_without_override_keeps_legacy_fraction_arithmetic() {
        use crate::thermal_solver::config::NaturalVentilationPolicy;

        let env = make_env(5.0, 3.0, 26.0, 300.0);
        let scheduled = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: schedule(0.5),
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.25,
            20.0,
        );
        let reference = policy_config_with(
            NaturalVentilationPolicy::Scheduled {
                schedule: schedule(1.0),
                max_outdoor_humidity_ratio: None,
                min_outdoor_temp_c: None,
                max_outdoor_temp_c: None,
            },
            0.125,
            20.0,
        );
        let legacy = natural_vent_flow_m3_s(&scheduled, &env, false);
        let reference_flow = natural_vent_flow_m3_s(&reference, &env, false);
        assert!(
            legacy > 0.0,
            "the fixture must produce natural-ventilation flow"
        );
        assert_eq!(
            legacy.to_bits(),
            reference_flow.to_bits(),
            "None override keeps the legacy open_fraction * schedule arithmetic bitwise"
        );
    }
}
