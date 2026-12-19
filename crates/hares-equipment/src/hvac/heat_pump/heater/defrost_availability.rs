//! Shared defrost availability, part-load allocation, and delivery helpers for
//! `HeatPumpHeaterCore`.
//!
//! Committing (`compute_step`), staging (`resolve_heating_staging`), and
//! delivery previews (`heating_delivers`, `forced_mode_delivers`) all evaluate
//! post-defrost capacity, continuous resistive-element contribution, and
//! defrost power through this single module so preview and commit agree.

use hares_types::EnvironmentState;

use super::super::constants::{
    DEFROST_CAPACITY_MULTIPLIER_BASE, DEFROST_POWER_MULTIPLIER_NUMERATOR,
};
use super::super::defrost::{
    DefrostControl, DefrostInputs, DefrostResult, DefrostStrategy, DefrostWeatherEval,
    evaluate_defrost_weather, resistive_defrost_destination,
};
use super::HeatPumpHeaterCore;
use crate::hvac::helpers::lookup_zone;
use crate::hvac::hvac_core::MAX_SPEEDS;
use crate::hvac::speed_control::SpeedControlMode;
use crate::hvac::staging::{blend_discrete_stage_capacity_weighted, blend_discrete_stage_rate};

/// The defrost state a step's compressor output faces: the weather- and
/// rating-driven evaluation plus whether the discrete cycle resolves to
/// Defrosting on this step. Pure, so the committing `compute_step` and the
/// staging/interlock previews read the same post-defrost availability.
#[derive(Clone, Copy)]
pub(super) struct StepDefrost {
    pub(super) weather: DefrostWeatherEval,
    pub(super) discrete_cycle: bool,
    pub(super) discrete_defrosting: bool,
}

/// The selected stage curve and entering conditions an availability preview
/// evaluates.
#[derive(Clone, Copy)]
pub(super) struct HpCurveSelection {
    pub(super) curve_capacity_w: f64,
    pub(super) stage_capacity_w: f64,
    pub(super) speed_index: usize,
    pub(super) speed_frac: f64,
    pub(super) zone_temp_c: f64,
    pub(super) selected_plr: Option<f64>,
    /// When true, an ideal request brackets the discrete multi-stage ladder
    /// against current-condition post-defrost capacities instead of using the
    /// fixed stage fields above.
    pub(super) discrete_ideal_bracket: bool,
}

/// The selected discrete multi-stage ideal bracket details shared by staging,
/// preview, and commit. Pure and stack-only.
#[derive(Clone, Copy)]
pub(super) struct DiscreteHeatingBracket {
    /// Full-on bracket: PLR, PLF, and RTF are all 1.0 unconditionally.
    pub(super) full_on: bool,
    /// Blended full-on indoor fan power at the operating point [W].
    pub(super) fan_power_w: f64,
    /// Selected bracket's blended post-defrost full-on capacity [W].
    pub(super) steady_post_capacity_w: f64,
}

/// The compressor's delivered capacity, power operating point, and defrost
/// state at the current request. These compose the same backup residual in the
/// committing step and the delivery previews.
#[derive(Clone, Copy)]
pub(super) struct HpOperatingPoint {
    pub(super) capacity_w: f64,
    /// Pre-defrost capacity that powers the compressor and any reverse-cycle
    /// event, before load-fraction curtailment.
    pub(super) power_capacity_w: f64,
    pub(super) stage_eir: f64,
    pub(super) eir_ratio: f64,
    pub(super) part_load_ratio: f64,
    pub(super) runtime_fraction: f64,
    pub(super) defrost: Option<StepDefrost>,
    pub(super) speed_index: usize,
    pub(super) speed_frac: f64,
    /// Discrete multi-stage ideal bracket details, `None` for every other path.
    pub(super) discrete: Option<DiscreteHeatingBracket>,
}

/// The predicted defrost zone heat and electric components, split by the
/// voltage response each component follows.
#[derive(Clone, Copy, Default)]
pub(super) struct StepDefrostDelivery {
    pub(super) zone_heat_w: f64,
    pub(super) motor_electric_w: f64,
    /// Continuous resistive-element draw, which follows the compressor's
    /// external load curtailment but the element's own voltage response.
    pub(super) continuous_resistive_electric_w: f64,
    /// Discrete resistive-element draw, which is exempt from load curtailment.
    pub(super) resistive_electric_w: f64,
}

impl HeatPumpHeaterCore {
    /// Whether the discrete frost cycle owns this step's multipliers: enabled
    /// and the step no longer than the event duration
    /// (`DefrostCycleTracker::resolves_event_at`). Pure.
    pub(super) fn discrete_defrost_cycle_applies(&self, dt_s: f64) -> bool {
        self.defrost_config.defrost_discrete_cycle
            && self.defrost_cycle_tracker.resolves_event_at(dt_s)
    }

    /// The step's weather defrost evaluation at the rated capacity, or `None`
    /// when the unit declares no heating capacity. Pure.
    pub(super) fn defrost_weather_eval(
        &self,
        env: &EnvironmentState,
        inlet_wb_c: Option<f64>,
    ) -> crate::Result<Option<DefrostWeatherEval>> {
        let rated_capacity_w = self
            .hvac
            .config
            .heating_capacities_w
            .last()
            .copied()
            .unwrap_or(0.0)
            .max(0.0);
        if rated_capacity_w <= 0.0 {
            return Ok(None);
        }
        let weather = evaluate_defrost_weather(
            &self.defrost_config,
            DefrostInputs {
                outdoor_db_c: env.weather.outdoor_temp_c,
                outdoor_humidity_ratio: env.weather.outdoor_humidity_ratio,
                pressure_pa: env.weather.pressure_pa(),
                inlet_wb_c,
                rated_capacity_w,
                current_capacity_w: rated_capacity_w,
                runtime_fraction: 1.0,
            },
            self.defrost_cycle_tracker.is_defrosting(),
        )?;
        Ok(Some(weather))
    }

    /// Whether this step's defrost evaluation needs the inlet wet-bulb: the
    /// defrost model reads it below the activation threshold, or a continuing
    /// discrete defrost event still evaluates its curve after outdoor
    /// conditions crossed above `max_oat_defrost_c`. Pure.
    pub(super) fn defrost_needs_inlet_wb(&self, outdoor_db_c: f64) -> bool {
        self.defrost_config.uses_inlet_wet_bulb(outdoor_db_c)
            || (self.defrost_cycle_tracker.is_defrosting()
                && self.defrost_config.uses_inlet_wet_bulb_when_active())
    }

    /// The defrost state the current step faces, predicting the discrete FSM's
    /// post-advance phase from the same inputs `step_inner` advances with.
    /// Weather-driven capacity remains available under curtailment, but new
    /// frost accumulation requires actual compressor delivery. `None` when the
    /// compressor cannot be the heat source (no rated capacity or an unreadable
    /// zone for a required wet-bulb). Pure.
    pub(super) fn step_defrost(&self, env: &EnvironmentState, dt_s: f64) -> Option<StepDefrost> {
        let inlet_wb_c = if self.defrost_needs_inlet_wb(env.weather.outdoor_temp_c) {
            let zone_id = self.hvac.config.served_zone().ok()?;
            let zone = lookup_zone(env, zone_id).ok()?;
            Some(hares_physics::psychrometrics::zone_wet_bulb_c(
                zone,
                env.weather.pressure_pa(),
            ))
        } else {
            None
        };
        // `evaluate_defrost_weather` can only fail when the configuration
        // requires the inlet wet-bulb and none was supplied; the branch above
        // supplies it whenever `defrost_needs_inlet_wb` holds, so the error is
        // unreachable here. The committing pass surfaces it if it ever fires;
        // a preview that cannot evaluate degrades to no defrost prediction.
        let weather = self.defrost_weather_eval(env, inlet_wb_c).ok()??;
        let discrete_cycle = self.discrete_defrost_cycle_applies(dt_s);
        let discrete_defrosting = if discrete_cycle {
            self.defrost_cycle_tracker
                .advanced(
                    dt_s,
                    weather.time_fraction,
                    weather.active && self.compressor_delivers(),
                    env.weather.outdoor_temp_c,
                )
                .map(|next| next.is_defrosting())
                .unwrap_or(false)
        } else {
            false
        };
        Some(StepDefrost {
            weather,
            discrete_cycle,
            discrete_defrosting,
        })
    }

    /// Bare accumulating-phase frost multiplier for the discrete defrost cycle.
    ///
    /// During discrete operation, explicit zero-output `Defrosting` events
    /// already account for `time_fraction` of the cycle, so the `Accumulating`
    /// phase must carry the de-averaged frost derate rather than the
    /// time-averaged continuous multiplier:
    /// - `OnDemand`: `0.875` (`DEFROST_CAPACITY_MULTIPLIER_BASE`), removing
    ///   `(1 - time_fraction)` analytically.
    /// - `Timed`: `(capacity_multiplier / (1 - time_fraction)).clamp(0.0, 1.0)`.
    ///   Whenever `capacity_multiplier <= 1 - time_fraction` (which holds
    ///   unconditionally for `time_fraction <= 0.091`, including the
    ///   EnergyPlus/OpenStudio IDD default `0.058333` where
    ///   `0.909 / (1 - 0.058333) = 0.9653 <= 1.0`), the upper cap never
    ///   engages and the discrete long-run average converges to the continuous
    ///   DOE-2/EnergyPlus multiplier. At elevated `time_fraction > 0.091`
    ///   (such as an explicit `0.166667` override) in dry winter air where
    ///   `capacity_multiplier > 1 - time_fraction`, the `1.0` physical ceiling
    ///   prevents a frosted coil from exceeding 100% of its frost-free steady
    ///   capacity during `Accumulating` steps, bounding the discrete cycle's
    ///   average capacity at `1 - time_fraction`.
    ///
    /// Shared by `post_defrost_capacity_w` and `compute_step` so delivered
    /// capacity and `DEFROST_CAPACITY_MULTIPLIER` telemetry stay aligned. Pure.
    pub(super) fn accumulating_capacity_multiplier(
        &self,
        capacity_multiplier: f64,
        time_fraction: f64,
    ) -> f64 {
        match self.defrost_config.control {
            DefrostControl::Timed => {
                let active_fraction = 1.0 - time_fraction;
                if active_fraction > 0.0 {
                    (capacity_multiplier / active_fraction).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            }
            DefrostControl::OnDemand => DEFROST_CAPACITY_MULTIPLIER_BASE,
            DefrostControl::Disabled => 1.0,
        }
    }

    /// The compressor's post-defrost heating capacity for the current step,
    /// before the external capacity limit and the request clip (or after PLR
    /// and ceiling when called with non-ideal pre-defrost capacity).
    /// During a discrete defrost event the compressor delivers no heat, so the
    /// available capacity is zero. Pure.
    pub(super) fn post_defrost_capacity_w(&self, step: &StepDefrost, curve_capacity_w: f64) -> f64 {
        if curve_capacity_w <= 0.0 {
            return 0.0;
        }
        if step.discrete_defrosting {
            return 0.0;
        }
        if !step.weather.active {
            return curve_capacity_w;
        }
        let capacity_multiplier = if step.discrete_cycle {
            self.accumulating_capacity_multiplier(
                step.weather.capacity_multiplier,
                step.weather.time_fraction,
            )
        } else {
            step.weather.capacity_multiplier
        };
        let crf = self
            .defrost_config
            .capacity_reduction_factor
            .clamp(0.0, 1.0);
        // A resistive defrost element's zone share is separate delivery, not
        // compressor capacity. In the continuous model its runtime-scaled heat
        // joins the thermal step outside compressor PLR and startup scaling.
        let capacity_q_w = if self.defrost_config.strategy == DefrostStrategy::Resistive {
            0.0
        } else {
            step.weather.q_defrost_w
        };
        (curve_capacity_w * capacity_multiplier - capacity_q_w).max(0.0) * crf
    }

    /// The continuous resistive-defrost element's zone heat at full compressor
    /// runtime fraction: its rated capacity scaled by the defrost time
    /// fraction and the zone-leakage share, for both `Timed` and `OnDemand`
    /// resistive defrost. Zero for reverse-cycle, disabled, discrete, or
    /// inactive steps. This is the element's contribution per unit runtime, so
    /// the ideal allocation can reserve it before sizing the compressor. Pure.
    pub(super) fn continuous_defrost_element_capacity_w(&self, step: Option<&StepDefrost>) -> f64 {
        let Some(step) = step else {
            return 0.0;
        };
        if step.discrete_cycle
            || step.discrete_defrosting
            || !step.weather.active
            || self.defrost_config.control == DefrostControl::Disabled
            || self.defrost_config.strategy != DefrostStrategy::Resistive
        {
            return 0.0;
        }
        let (zone_w, _) = resistive_defrost_destination(
            self.defrost_config.resistive_defrost_capacity_w * step.weather.time_fraction,
            self.defrost_config.resistive_defrost_zone_fraction,
        );
        zone_w
    }

    /// The ideal part-load ratio that closes `request_w` across compressor-coil
    /// heat and any continuous resistive-defrost element heat. The compressor
    /// delivers `denominator_w * plr`; the element delivers
    /// `element_capacity_w * (plr / plf)`, so `compressor + element = request`
    /// is solved at the actual coil capacity (the element's runtime fraction
    /// tracks the compressor's). `stage_capacity_w` sets the legacy denominator
    /// floor only when there is no element heat to allocate. Pure, so the
    /// preview, staging, and delivery predicates agree with the committing pass.
    pub(super) fn ideal_part_load_ratio(
        &self,
        request_w: f64,
        denominator_w: f64,
        element_capacity_w: f64,
        stage_capacity_w: f64,
        speed_index: usize,
    ) -> f64 {
        let coil_capacity_w = denominator_w.max(0.0);
        let request_w = request_w.max(0.0);
        if request_w <= 0.0 {
            return 0.0;
        }
        if element_capacity_w <= 0.0 {
            let min_denominator_w = (stage_capacity_w * 0.01).max(1.0);
            return (request_w / denominator_w.max(min_denominator_w)).clamp(0.0, 1.0);
        }
        let delivered_w = |plr: f64| {
            let plf = self.hvac.part_load_factor_at(plr, speed_index);
            let runtime_fraction = if plf > 0.0 {
                (plr / plf).clamp(0.0, 1.0)
            } else {
                1.0
            };
            coil_capacity_w * plr + element_capacity_w * runtime_fraction
        };
        if request_w >= delivered_w(1.0) {
            return 1.0;
        }
        // Solve the actual delivered-heat equation rather than dividing by the
        // legacy denominator floor: at a zero coil ceiling that floor would
        // reserve phantom compressor heat and starve the element-only request.
        // Physical part-load delivery is non-decreasing, so bisection needs no
        // contraction assumption and remains bounded for every valid PLF curve.
        let mut low = 0.0;
        let mut high = 1.0;
        for _ in 0..48 {
            let mid = (low + high) * 0.5;
            let delivered_w = delivered_w(mid);
            if delivered_w == request_w {
                return mid;
            }
            if delivered_w < request_w {
                low = mid;
            } else {
                high = mid;
            }
            if high - low <= 1e-12 {
                break;
            }
        }
        // The upper bracket covers the request. Returning the lower bracket
        // could manufacture a tiny backup call at the exact staging boundary.
        high
    }

    /// Resolve the discrete multi-stage ideal heating bracket and operating
    /// point against the post-defrost capacity ladder. Pure and stack-only:
    /// the pre- and post-defrost ladders live in fixed arrays and every
    /// consumer (staging, delivery previews, ER threshold, and commit) reads
    /// this one resolution.
    fn discrete_ideal_operating_point(
        &self,
        env: &EnvironmentState,
        zone_temp_c: f64,
        request_w: f64,
        step_defrost: Option<StepDefrost>,
    ) -> HpOperatingPoint {
        let dt_s = env.time_step_secs().max(0.0);
        let capacities = &self.hvac.config.heating_capacities_w;
        let total_speeds = capacities.len().max(1);
        let populated = capacities.len().min(MAX_SPEEDS);
        let source_temp_c = self.source_temp.compute(env);
        let (pre_ladder, _) =
            self.hvac
                .curve_corrected_ladder(true, zone_temp_c, source_temp_c, 1.0);
        let mut post_ladder = [0.0_f64; MAX_SPEEDS];
        for stage in 0..populated {
            post_ladder[stage] = match step_defrost.as_ref() {
                Some(step) => self.post_defrost_capacity_w(step, pre_ladder[stage]),
                None => pre_ladder[stage],
            };
        }
        let max_pre_capacity_w = populated
            .checked_sub(1)
            .map(|top| pre_ladder[top])
            .unwrap_or(0.0);
        let max_post_capacity_w = populated
            .checked_sub(1)
            .map(|top| post_ladder[top])
            .unwrap_or(0.0);
        let element_capacity_w = self.continuous_defrost_element_capacity_w(step_defrost.as_ref());

        let mut speed_index = 0usize;
        let mut speed_frac = 0.0_f64;
        let mut part_load_ratio = 0.0_f64;
        let mut full_on = false;
        // A zero external ceiling must release the compressor before the
        // continuous element can solve a positive duty with no power basis.
        if populated > 0
            && max_pre_capacity_w > 0.0
            && self.hvac.control.max_capacity_fraction > 0.0
        {
            if element_capacity_w > 0.0 && request_w <= post_ladder[0] + element_capacity_w {
                let stage0_capacity_w = capacities.first().copied().unwrap_or(0.0);
                part_load_ratio = self.ideal_part_load_ratio(
                    request_w,
                    post_ladder[0],
                    element_capacity_w,
                    stage0_capacity_w,
                    0,
                );
                full_on = part_load_ratio >= 1.0;
            } else if element_capacity_w > 0.0 {
                let coil_target_w = (request_w - element_capacity_w).max(0.0);
                let selection = if max_post_capacity_w <= 0.0 {
                    self.hvac
                        .bracket_against_capacity_ladder(&pre_ladder, populated, coil_target_w)
                } else {
                    self.hvac.bracket_against_capacity_ladder(
                        &post_ladder,
                        populated,
                        coil_target_w,
                    )
                };
                speed_index = selection.speed_index;
                speed_frac = selection.speed_frac;
                part_load_ratio = 1.0;
                full_on = true;
            } else {
                let use_post_ladder = max_post_capacity_w > 0.0;
                let selection = if use_post_ladder {
                    self.hvac
                        .bracket_against_capacity_ladder(&post_ladder, populated, request_w)
                } else {
                    self.hvac
                        .bracket_against_capacity_ladder(&pre_ladder, populated, request_w)
                };
                speed_index = selection.speed_index;
                speed_frac = selection.speed_frac;
                part_load_ratio = selection.part_load_ratio;
                full_on = speed_frac > 0.0
                    || speed_index >= populated.saturating_sub(1)
                    || part_load_ratio >= 1.0;
            }
        }
        let low = speed_index.min(populated.saturating_sub(1));
        let high = (speed_index + 1).min(populated.saturating_sub(1));
        let low_nominal_capacity_w = capacities.get(low).copied().unwrap_or(0.0);
        let high_nominal_capacity_w = capacities.get(high).copied().unwrap_or(0.0);
        let low_pre_capacity_w = pre_ladder.get(low).copied().unwrap_or(0.0);
        let high_pre_capacity_w = pre_ladder.get(high).copied().unwrap_or(0.0);
        let low_post_capacity_w = post_ladder.get(low).copied().unwrap_or(0.0);
        let high_post_capacity_w = post_ladder.get(high).copied().unwrap_or(0.0);
        let steady_pre_capacity_w =
            blend_discrete_stage_rate(low_pre_capacity_w, high_pre_capacity_w, speed_frac);
        let steady_post_capacity_w =
            blend_discrete_stage_rate(low_post_capacity_w, high_post_capacity_w, speed_frac);

        let eir_curve_low = self
            .hvac
            .interpolated_biquadratic(
                low * 2 + 1,
                0.0,
                total_speeds,
                zone_temp_c,
                source_temp_c,
                1.0,
            )
            .flow_adjusted;
        let eir_curve_high = if speed_frac > 0.0 {
            self.hvac
                .interpolated_biquadratic(
                    high * 2 + 1,
                    0.0,
                    total_speeds,
                    zone_temp_c,
                    source_temp_c,
                    1.0,
                )
                .flow_adjusted
        } else {
            eir_curve_low
        };
        let eir_low = self.hvac.eir_at_stage(low) * eir_curve_low;
        let eir_high = self.hvac.eir_at_stage(high) * eir_curve_high;
        let effective_eir = blend_discrete_stage_capacity_weighted(
            low_pre_capacity_w,
            eir_low,
            high_pre_capacity_w,
            eir_high,
            speed_frac,
        );
        let plf = if full_on {
            1.0
        } else {
            self.hvac.part_load_factor_at(part_load_ratio, speed_index)
        };
        let runtime_fraction = if plf > 0.0 {
            (part_load_ratio / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let (stage_eir, eir_ratio) = if full_on {
            (effective_eir, 1.0)
        } else {
            let stage_nominal_eir = self.hvac.eir_at_stage(speed_index);
            let ratio = if plf > 0.0 {
                eir_curve_low / plf
            } else {
                eir_curve_low
            };
            (stage_nominal_eir, ratio)
        };
        let full_on_fan_power_w = self.hvac.blend_discrete_stage_fan_power_w(
            low_nominal_capacity_w,
            high_nominal_capacity_w,
            speed_frac,
        );
        let fan_power_w = if full_on {
            full_on_fan_power_w
        } else {
            self.staged_indoor_fan_power_w(low_nominal_capacity_w) * part_load_ratio
        };

        let mut startup = self.hvac.runtime.startup;
        let startup_multiplier = startup.capacity_multiplier(true, dt_s / 60.0);
        let max_capacity_fraction = self.hvac.control.max_capacity_fraction;
        let power_capacity_w = if max_pre_capacity_w <= 0.0 || part_load_ratio <= 0.0 {
            0.0
        } else {
            (steady_pre_capacity_w * part_load_ratio * startup_multiplier)
                .min(max_pre_capacity_w * max_capacity_fraction)
        };
        let capacity_w = if max_post_capacity_w <= 0.0 || part_load_ratio <= 0.0 {
            0.0
        } else {
            (steady_post_capacity_w * part_load_ratio * startup_multiplier)
                .min(max_post_capacity_w * max_capacity_fraction)
        };
        HpOperatingPoint {
            capacity_w,
            power_capacity_w,
            stage_eir,
            eir_ratio,
            part_load_ratio,
            runtime_fraction,
            defrost: step_defrost,
            speed_index,
            speed_frac,
            discrete: Some(DiscreteHeatingBracket {
                full_on,
                fan_power_w,
                steady_post_capacity_w,
            }),
        }
    }

    /// The post-defrost, startup-degraded heating capacity and part-load ratio
    /// at current conditions for a curve-corrected capacity. When
    /// `ideal_request_w` is present, returns the operating point at that
    /// request; otherwise returns the selected duty's operating point (or the
    /// saturated ceiling when no duty was selected). `stage_capacity_w` is
    /// the selected nominal stage capacity used by the committing PLR floor.
    /// `selected_plr` supplies variable-speed duty when no continuous element
    /// allocation is needed. Requests with that element and non-variable ideal
    /// requests use the shared delivered-heat solve. The discrete cycle and
    /// startup ramp are previewed on stack copies, and the ideal vs non-ideal
    /// defrost and external-ceiling ordering mirrors `compute_step` exactly.
    /// Pure.
    pub(super) fn hp_available_operating_point(
        &self,
        env: &EnvironmentState,
        selection: HpCurveSelection,
        ideal_request_w: Option<f64>,
    ) -> HpOperatingPoint {
        let dt_s = env.time_step_secs().max(0.0);
        let step_defrost = self.step_defrost(env, dt_s);
        self.hp_available_operating_point_at_step(env, selection, ideal_request_w, step_defrost)
    }

    /// [`Self::hp_available_operating_point`] with the committing step's
    /// already-evaluated defrost state, so `compute_step` shares one frost
    /// evaluation per step. Pure.
    pub(super) fn hp_available_operating_point_at_step(
        &self,
        env: &EnvironmentState,
        selection: HpCurveSelection,
        ideal_request_w: Option<f64>,
        step_defrost: Option<StepDefrost>,
    ) -> HpOperatingPoint {
        if selection.discrete_ideal_bracket
            && self.use_ideal
            && self
                .hvac
                .config
                .speed_control_mode
                .is_discrete_multi_stage()
            && self.hvac.config.heating_capacities_w.len().max(1) > 1
            && let Some(request_w) = ideal_request_w
        {
            return self.discrete_ideal_operating_point(
                env,
                selection.zone_temp_c,
                request_w,
                step_defrost,
            );
        }
        let HpCurveSelection {
            curve_capacity_w,
            stage_capacity_w,
            speed_index,
            speed_frac,
            zone_temp_c,
            selected_plr,
            ..
        } = selection;
        let dt_s = env.time_step_secs().max(0.0);
        let post_defrost_w = if self.use_ideal {
            match step_defrost {
                Some(step) => self.post_defrost_capacity_w(&step, curve_capacity_w),
                None => curve_capacity_w,
            }
        } else {
            curve_capacity_w
        };
        let variable_speed = self.use_ideal
            && self.hvac.config.speed_control_mode == SpeedControlMode::VariableSpeedIdeal;
        let element_capacity_w = self.continuous_defrost_element_capacity_w(step_defrost.as_ref());
        let allocation_curve_w =
            if variable_speed && ideal_request_w.is_some() && element_capacity_w > 0.0 {
                let cap_eval = self.hvac.interpolated_biquadratic(
                    speed_index * 2,
                    self.hvac.curve_interpolation_frac(speed_frac),
                    self.hvac.config.heating_capacities_w.len().max(1),
                    zone_temp_c,
                    self.source_temp.compute(env),
                    1.0,
                );
                (stage_capacity_w * cap_eval.flow_adjusted).max(0.0)
            } else {
                curve_capacity_w
            };
        let allocation_post_defrost_w =
            if variable_speed && ideal_request_w.is_some() && element_capacity_w > 0.0 {
                step_defrost.as_ref().map_or(allocation_curve_w, |step| {
                    self.post_defrost_capacity_w(step, allocation_curve_w)
                })
            } else {
                post_defrost_w
            };
        let part_load_ratio = if self.hvac.control.max_capacity_fraction <= 0.0 {
            0.0
        } else if variable_speed {
            if let Some(request_w) = ideal_request_w {
                if element_capacity_w > 0.0 {
                    self.ideal_part_load_ratio(
                        request_w,
                        allocation_post_defrost_w,
                        element_capacity_w,
                        stage_capacity_w,
                        speed_index,
                    )
                } else {
                    selected_plr.unwrap_or(1.0).clamp(0.0, 1.0)
                }
            } else {
                selected_plr.unwrap_or(1.0).clamp(0.0, 1.0)
            }
        } else if let Some(request_w) = ideal_request_w {
            self.ideal_part_load_ratio(
                request_w,
                post_defrost_w,
                element_capacity_w,
                stage_capacity_w,
                speed_index,
            )
        } else if let Some(plr) = selected_plr {
            plr.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let mut startup = self.hvac.runtime.startup;
        let startup_multiplier = startup.capacity_multiplier(true, dt_s / 60.0);
        // The variable-speed ideal arm delivers the request directly, so it
        // reserves the continuous resistive-defrost element's runtime-scaled
        // zone heat before sizing the coil, exactly as `compute_step` does.
        // The element's runtime fraction tracks the bracket duty cycle.
        let variable_speed_element_heat_w = if variable_speed && element_capacity_w > 0.0 {
            let plf = self.hvac.part_load_factor_at(part_load_ratio, speed_index);
            let runtime_fraction = if plf > 0.0 {
                (part_load_ratio / plf).clamp(0.0, 1.0)
            } else {
                1.0
            };
            element_capacity_w * runtime_fraction
        } else {
            0.0
        };
        let delivered_capacity = |steady_w: f64| -> f64 {
            let external_ceiling_w = steady_w * self.hvac.control.max_capacity_fraction;
            if variable_speed {
                ideal_request_w.map_or(external_ceiling_w, |request_w| {
                    (request_w - variable_speed_element_heat_w)
                        .max(0.0)
                        .clamp(0.0, external_ceiling_w)
                }) * startup_multiplier
            } else {
                (steady_w * startup_multiplier * part_load_ratio).min(external_ceiling_w)
            }
        };
        let power_capacity_w =
            if variable_speed && ideal_request_w.is_some() && element_capacity_w > 0.0 {
                (allocation_curve_w * startup_multiplier * part_load_ratio)
                    .min(allocation_curve_w * self.hvac.control.max_capacity_fraction)
            } else {
                delivered_capacity(curve_capacity_w)
            };
        // Mirror `compute_step`: ideal mode applies defrost to the steady
        // curve capacity before startup, PLR, and the external ceiling;
        // non-ideal mode applies startup, PLR, and the pre-defrost ceiling
        // first, then applies defrost to the delivered capacity.
        let capacity_w = if self.use_ideal {
            if post_defrost_w <= 0.0 {
                0.0
            } else {
                delivered_capacity(post_defrost_w)
            }
        } else {
            let pre_defrost_delivered_w = delivered_capacity(curve_capacity_w);
            match step_defrost {
                Some(step) => self.post_defrost_capacity_w(&step, pre_defrost_delivered_w),
                None => pre_defrost_delivered_w,
            }
        };
        let plf = self.hvac.part_load_factor_at(part_load_ratio, speed_index);
        let runtime_fraction = if plf > 0.0 {
            (part_load_ratio / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let stage_eir = if matches!(
            self.hvac.config.speed_control_mode,
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal
        ) {
            self.hvac.interpolated_eir(speed_index, speed_frac)
        } else {
            self.hvac.eir_at_stage(speed_index)
        };
        let eir_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2 + 1,
            self.hvac.curve_interpolation_frac(speed_frac),
            self.hvac.config.heating_capacities_w.len().max(1),
            zone_temp_c,
            self.source_temp.compute(env),
            1.0,
        );
        let eir_ratio = if plf > 0.0 {
            eir_eval.flow_adjusted / plf
        } else {
            eir_eval.flow_adjusted
        };
        HpOperatingPoint {
            capacity_w,
            power_capacity_w,
            stage_eir,
            eir_ratio,
            part_load_ratio,
            runtime_fraction,
            defrost: step_defrost,
            speed_index,
            speed_frac,
            discrete: None,
        }
    }

    /// The defrost input-power multiplier for the step's compressor draw.
    ///
    /// EnergyPlus scales the pre-defrost coil power by its
    /// `InputPowerMultiplier` (`DXCoils.cc:11338`). The continuous model
    /// (`!discrete_cycle`) carries the result's own average multiplier. The
    /// discrete model's Defrosting events already own the `time_fraction`
    /// duty, so the Accumulating phase carries the de-averaged multiplier:
    /// `OnDemand` uses the bare `0.954`, and `Timed` divides by `1 - tf`
    /// without an upper clamp to `1.0` (high-duty cycles such as `tf = 0.166667`
    /// exceed the continuous multiplier). A degenerate `tf >= 1.0` has no
    /// active accumulating phase and returns `0.0`. `Disabled` applies no
    /// defrost penalty (`1.0`). Pure.
    pub(super) fn defrost_power_multiplier(
        &self,
        discrete_cycle: bool,
        defrost: &DefrostResult,
    ) -> f64 {
        match self.defrost_config.control {
            DefrostControl::Disabled => 1.0,
            DefrostControl::OnDemand if discrete_cycle => DEFROST_POWER_MULTIPLIER_NUMERATOR,
            DefrostControl::OnDemand => defrost.power_multiplier,
            DefrostControl::Timed if !discrete_cycle => defrost.power_multiplier,
            DefrostControl::Timed => {
                let active_fraction = 1.0 - defrost.time_fraction;
                if active_fraction > 0.0 {
                    (defrost.power_multiplier / active_fraction).max(0.0)
                } else {
                    0.0
                }
            }
        }
    }

    /// The predicted defrost zone heat and electric components. A discrete
    /// reverse-cycle event concentrates power by the same duty as the
    /// committing step; continuous and accumulating operation use the
    /// compressor's pre-defrost operating point. Pure.
    pub(super) fn step_defrost_delivery(&self, point: &HpOperatingPoint) -> StepDefrostDelivery {
        let Some(step) = point.defrost else {
            return StepDefrostDelivery {
                motor_electric_w: compressor_motor_electric_w(point, 1.0, 0.0),
                ..StepDefrostDelivery::default()
            };
        };
        if step.discrete_defrosting {
            // A discrete defrost event needs a compressor power basis: with a
            // zero external capacity ceiling (or any zero pre-defrost
            // operating point) there is nothing to defrost, so the element
            // must not deliver phantom zone heat or draw.
            if point.power_capacity_w <= 0.0 {
                return StepDefrostDelivery::default();
            }
            return match self.defrost_config.strategy {
                DefrostStrategy::ReverseCycle => {
                    let duty = if step.weather.active && step.weather.time_fraction > 0.0 {
                        step.weather.time_fraction
                    } else {
                        self.defrost_cycle_tracker
                            .ewma_time_fraction
                            .max(f64::EPSILON)
                    };
                    StepDefrostDelivery {
                        motor_electric_w: step.weather.power_at_runtime(point.runtime_fraction)
                            / duty,
                        ..StepDefrostDelivery::default()
                    }
                }
                DefrostStrategy::Resistive => {
                    let (zone_heat_w, _) = resistive_defrost_destination(
                        self.defrost_config.resistive_defrost_capacity_w,
                        self.defrost_config.resistive_defrost_zone_fraction,
                    );
                    StepDefrostDelivery {
                        zone_heat_w,
                        resistive_electric_w: self.defrost_config.resistive_defrost_capacity_w
                            + self.defrost_config.defrost_power_w,
                        ..StepDefrostDelivery::default()
                    }
                }
            };
        }
        if !step.weather.active || point.power_capacity_w <= 0.0 {
            // Defrost is inactive on this step, so only the ordinary
            // compressor motor draws power and no defrost multiplier applies.
            return StepDefrostDelivery {
                motor_electric_w: compressor_motor_electric_w(point, 1.0, 0.0),
                ..StepDefrostDelivery::default()
            };
        }
        let defrost = step.weather.resolve(
            &self.defrost_config,
            point.power_capacity_w,
            point.runtime_fraction,
        );
        let power_multiplier = self.defrost_power_multiplier(step.discrete_cycle, &defrost);
        let extra_power_w = if step.discrete_cycle {
            0.0
        } else {
            defrost.extra_power_w
        };
        let continuous_resistive = !step.discrete_cycle
            && self.defrost_config.control != DefrostControl::Disabled
            && self.defrost_config.strategy == DefrostStrategy::Resistive;
        let (motor_extra_w, continuous_resistive_electric_w, zone_heat_w) = if continuous_resistive
        {
            (0.0, extra_power_w, (-defrost.q_defrost_w).max(0.0))
        } else {
            (extra_power_w, 0.0, 0.0)
        };
        StepDefrostDelivery {
            zone_heat_w,
            motor_electric_w: compressor_motor_electric_w(point, power_multiplier, motor_extra_w),
            continuous_resistive_electric_w,
            ..StepDefrostDelivery::default()
        }
    }
}

/// Compressor motor electric for an operating point: pre-defrost power scaled
/// by the defrost input-power multiplier plus any defrost draw.
fn compressor_motor_electric_w(
    point: &HpOperatingPoint,
    power_multiplier: f64,
    extra_w: f64,
) -> f64 {
    if point.power_capacity_w <= 0.0 {
        return 0.0;
    }
    point.power_capacity_w * point.stage_eir * point.eir_ratio * power_multiplier + extra_w
}
