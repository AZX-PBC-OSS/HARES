//! Dynamic ducted heating model, inverse decisions, delivery predicates, and
//! preview projections for the heat-pump heater core.

use hares_physics::duct_model::{
    DuctAirstreamModel, DuctOperation, find_lowest_partition_root, plf_sensible_critical_points,
    sort_and_dedup,
};
use hares_types::{BusAvailability, EnvironmentState, HaresError, OperatingMode};

use super::super::defrost::{DefrostStrategy, resistive_defrost_destination};
use super::defrost_availability::{HpOperatingPoint, StepDefrost, StepDefrostDelivery};
use super::{HeatPumpHeaterCore, HeaterStep};
use crate::Equipment;
use crate::hvac::{
    HvacEquipment, SpeedControlMode, SpeedSelection,
    duct_distribution::{
        DynamicDuctBase, DynamicDuctDelivery, DynamicDuctResolution, derivative_extrema,
        directional_duct_loss_w, dynamic_delivery_from_forward, dynamic_heating_delivery_holds_off,
    },
};
/// PLR/RTF airstream model for a heat-pump heater stage, including sensible
/// and latent defrost contributions and continuous or discrete element heat.
struct HeaterDuctModel<'a> {
    hvac: &'a HvacEquipment,
    stage_index: usize,
    /// Uncapped full-on post-defrost and startup compressor heat [W].
    hp_full_w: f64,
    /// Absolute external capacity ceiling on compressor heat [W].
    hp_cap_w: f64,
    fan_full_w: f64,
    continuous_defrost_w: f64,
    discrete_defrost_w: f64,
    /// Latent share of the compressor's delivered heat, including the
    /// reverse-cycle defrost recovery fraction and defrost time fraction.
    latent_fraction: f64,
    plf_coefficients: [f64; 3],
    plf_min: f64,
    plf_max: f64,
    unity_cycle: bool,
    capacity_cap_binds: bool,
}

impl<'a> HeaterDuctModel<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        hvac: &'a HvacEquipment,
        stage_index: usize,
        hp_full_w: f64,
        hp_cap_w: f64,
        fan_full_w: f64,
        continuous_defrost_w: f64,
        discrete_defrost_w: f64,
        latent_fraction: f64,
    ) -> Self {
        let plf_coefficients = hvac.resolved_plf_coefficients(stage_index);
        let (plf_min, plf_max) = hvac.resolved_plf_bounds(stage_index);
        let linear_plf = hvac.config.eir_plr_coefficients.is_none();
        let unity_cycle =
            linear_plf && plf_coefficients == [1.0, 0.0, 0.0] && plf_min <= 1.0 && plf_max >= 1.0;
        let capacity_cap_binds = hp_full_w > 0.0 && hp_cap_w < hp_full_w;
        Self {
            hvac,
            stage_index,
            hp_full_w,
            hp_cap_w: hp_cap_w.max(0.0),
            fan_full_w,
            continuous_defrost_w,
            discrete_defrost_w,
            latent_fraction,
            plf_coefficients,
            plf_min,
            plf_max,
            unity_cycle,
            capacity_cap_binds,
        }
    }

    fn runtime_fraction_at(&self, plr: f64) -> f64 {
        let plf = self.hvac.part_load_factor_at(plr, self.stage_index);
        if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    fn hp_average_w(&self, plr: f64) -> f64 {
        (plr * self.hp_full_w).max(0.0).min(self.hp_cap_w)
    }

    fn latent_average_w(&self, plr: f64) -> f64 {
        self.hp_average_w(plr) * self.latent_fraction
    }

    fn capacity_cap_breakpoint(&self) -> Option<f64> {
        if !self.capacity_cap_binds {
            return None;
        }
        let plr_cap = self.hp_cap_w / self.hp_full_w;
        (plr_cap.is_finite() && plr_cap > 0.0 && plr_cap < 1.0).then_some(plr_cap)
    }
}

impl hares_physics::duct_model::DuctAirstreamModel for HeaterDuctModel<'_> {
    fn on_cycle_sensible_w(&self) -> f64 {
        self.hp_average_w(1.0) * (1.0 - self.latent_fraction)
            + self.fan_full_w
            + self.continuous_defrost_w
            + self.discrete_defrost_w
    }

    fn average_sensible_w(&self, plr: f64) -> f64 {
        let r = self.runtime_fraction_at(plr);
        self.hp_average_w(plr) * (1.0 - self.latent_fraction)
            + plr * self.fan_full_w
            + r * self.continuous_defrost_w
            + self.discrete_defrost_w
    }

    fn average_latent_w(&self, plr: f64) -> f64 {
        self.latent_average_w(plr)
    }

    fn runtime_fraction(&self, plr: f64) -> f64 {
        self.runtime_fraction_at(plr)
    }

    fn sensible_critical_points(
        &self,
        response: &hares_physics::duct_model::DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, HaresError> {
        for (name, value) in [
            ("hp_full_w", self.hp_full_w),
            ("hp_cap_w", self.hp_cap_w),
            ("fan_full_w", self.fan_full_w),
            ("continuous_defrost_w", self.continuous_defrost_w),
            ("discrete_defrost_w", self.discrete_defrost_w),
            ("latent_fraction", self.latent_fraction),
        ] {
            if !value.is_finite() {
                return Err(HaresError::Physics(format!(
                    "heater duct model {name} must be finite, got {value}"
                )));
            }
        }
        let mut breakpoints = [0.0_f64; 1];
        let breakpoint_count = if let Some(plr_cap) = self.capacity_cap_breakpoint() {
            breakpoints[0] = plr_cap;
            1
        } else {
            0
        };
        let hp_full_w = self.hp_full_w;
        let hp_cap_w = self.hp_cap_w;
        let fan_full_w = self.fan_full_w;
        let continuous_defrost_w = self.continuous_defrost_w;
        let latent_fraction = self.latent_fraction;
        let segment = move |mid: f64| {
            let hp_plr_slope = if hp_full_w > 0.0 && mid * hp_full_w > hp_cap_w {
                0.0
            } else {
                hp_full_w
            };
            (
                hp_plr_slope * (1.0 - latent_fraction) + fan_full_w,
                continuous_defrost_w,
            )
        };
        plf_sensible_critical_points(
            response,
            self.plf_coefficients,
            self.plf_min,
            self.plf_max,
            &breakpoints[..breakpoint_count],
            &segment,
            out,
        )
    }

    fn linear_unity_cycle_sensible_w(&self) -> Option<f64> {
        if self.unity_cycle
            && !self.capacity_cap_binds
            && self.continuous_defrost_w == 0.0
            && self.discrete_defrost_w == 0.0
        {
            Some(self.on_cycle_sensible_w())
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct DynamicHeaterStaging {
    pub(super) speed_index: usize,
    pub(super) speed_frac: f64,
    pub(super) hp_allowed: bool,
    pub(super) er_allowed: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DynamicHeaterInputs {
    speed_index: usize,
    speed_frac: f64,
    pub(super) fan_capacity_w: f64,
    hp_full_w: f64,
    hp_cap_w: f64,
    fan_full_w: f64,
    continuous_defrost_w: f64,
    discrete_defrost_w: f64,
    latent_fraction: f64,
    hp_allowed: bool,
    er_allowed: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DynamicHeaterDecision {
    pub(super) hp_on: bool,
    pub(super) er_on: bool,
    pub(super) plr: f64,
    pub(super) er_thermal_w: f64,
    pub(super) held_off: bool,
}

#[derive(Clone, Copy)]
pub(super) enum DynamicHeaterOutcome {
    Dynamic(DynamicHeaterDecision),
    StaticFallback { served_fraction: f64 },
}

impl HeatPumpHeaterCore {
    pub(super) fn dynamic_fan_capacity_w(
        &self,
        speed_index: usize,
        speed_frac: f64,
        hp_control_active: bool,
    ) -> f64 {
        let stage_capacity_w = self.stage_nominal_capacity_w(speed_index, speed_frac);
        if hp_control_active {
            stage_capacity_w
        } else {
            self.er_only_fan_capacity_w(stage_capacity_w)
        }
    }

    pub(super) fn dynamic_heater_inputs(
        &self,
        env: &EnvironmentState,
        step_defrost: Option<StepDefrost>,
        speed_index: usize,
        speed_frac: f64,
        hp_allowed: bool,
        er_allowed: bool,
    ) -> DynamicHeaterInputs {
        let zone_temp_c = self
            .hvac
            .config
            .zone_id
            .and_then(|zone| env.zones.iter().find(|z| z.id == zone))
            .map_or(20.0, |zone| zone.temperature_c);
        let source_temp_c = self.source_temp.compute(env);
        let num_speeds = self.hvac.config.heating_capacities_w.len().max(1);
        let stage_capacity_w = self.stage_nominal_capacity_w(speed_index, speed_frac);
        let cap_eval = self.hvac.interpolated_biquadratic(
            speed_index * 2,
            self.hvac.curve_interpolation_frac(speed_frac),
            num_speeds,
            zone_temp_c,
            source_temp_c,
            1.0,
        );
        let steady_capacity_w = (stage_capacity_w * cap_eval.flow_adjusted).max(0.0);
        let post_defrost_steady_w = match step_defrost {
            Some(step) => self.post_defrost_capacity_w(&step, steady_capacity_w),
            None => steady_capacity_w,
        };
        let discrete_defrosting = step_defrost.is_some_and(|step| step.discrete_defrosting);
        let discrete_defrost_w =
            if discrete_defrosting && self.defrost_config.strategy == DefrostStrategy::Resistive {
                resistive_defrost_destination(
                    self.defrost_config.resistive_defrost_capacity_w,
                    self.defrost_config.resistive_defrost_zone_fraction,
                )
                .0
            } else {
                0.0
            };
        let continuous_defrost_w = if hp_allowed && !discrete_defrosting {
            self.continuous_defrost_element_capacity_w(step_defrost.as_ref())
        } else {
            0.0
        };
        let dt_min = env.time_step_secs().max(0.0) / 60.0;
        let startup_mult = if hp_allowed {
            let mut startup = self.hvac.runtime.startup;
            startup.capacity_multiplier(true, dt_min)
        } else {
            1.0
        };
        let hp_full_w = if hp_allowed && !discrete_defrosting {
            (post_defrost_steady_w * startup_mult).max(0.0)
        } else {
            0.0
        };
        let hp_cap_w = if hp_allowed {
            (post_defrost_steady_w * self.hvac.control.max_capacity_fraction).max(0.0)
        } else {
            0.0
        };
        let fan_capacity_w = self.dynamic_fan_capacity_w(speed_index, speed_frac, hp_allowed);
        let fan_full_w = self.staged_indoor_fan_power_w(fan_capacity_w);
        let latent_fraction = if hp_allowed
            && self.defrost_config.strategy == DefrostStrategy::ReverseCycle
            && let Some(step) = step_defrost
            && step.weather.active
        {
            (1.0 - self.heating_shr).max(0.0) * step.weather.time_fraction
        } else {
            0.0
        };
        DynamicHeaterInputs {
            speed_index,
            speed_frac,
            fan_capacity_w,
            hp_full_w,
            hp_cap_w,
            fan_full_w,
            continuous_defrost_w,
            discrete_defrost_w,
            latent_fraction,
            hp_allowed,
            er_allowed,
        }
    }

    pub(super) fn solve_dynamic_heater_decision(
        &self,
        resolution: &DynamicDuctResolution,
        inputs: DynamicHeaterInputs,
        request_w: f64,
    ) -> crate::Result<DynamicHeaterDecision> {
        let off = DynamicHeaterDecision {
            hp_on: false,
            er_on: false,
            plr: 0.0,
            er_thermal_w: 0.0,
            held_off: false,
        };
        if request_w <= f64::EPSILON || self.hvac.control.max_capacity_fraction <= 0.0 {
            return Ok(off);
        }
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = resolution
        else {
            return Ok(off);
        };
        let model = HeaterDuctModel::new(
            &self.hvac,
            inputs.speed_index,
            inputs.hp_full_w,
            inputs.hp_cap_w,
            inputs.fan_full_w,
            inputs.continuous_defrost_w,
            inputs.discrete_defrost_w,
            inputs.latent_fraction,
        );
        if inputs.hp_allowed && model.on_cycle_sensible_w() > 0.0 {
            let outcome = stage.invert_ideal(conditions, context, &model, request_w, &[])?;
            if let Some(solution) = outcome.solution
                && solution.forward.served_sensible_w > 0.0
            {
                return Ok(DynamicHeaterDecision {
                    hp_on: true,
                    er_on: false,
                    plr: solution.part_load_ratio,
                    er_thermal_w: 0.0,
                    held_off: false,
                });
            }
            if inputs.er_allowed && self.backup_capacity_w > 0.0 {
                let affine = stage.invert_affine_er(
                    conditions,
                    context,
                    &model,
                    request_w,
                    self.backup_capacity_w,
                )?;
                if affine.held_off {
                    return Ok(DynamicHeaterDecision {
                        held_off: true,
                        ..off
                    });
                }
                if affine.er_sensible_w > 0.0 {
                    return Ok(DynamicHeaterDecision {
                        hp_on: true,
                        er_on: true,
                        plr: 1.0,
                        er_thermal_w: affine.er_sensible_w,
                        held_off: false,
                    });
                }
            }
            if outcome.best_delivery_w > 0.0
                && let Some(solution) = stage
                    .invert_ideal(conditions, context, &model, outcome.best_delivery_w, &[])?
                    .solution
                && solution.forward.served_sensible_w > 0.0
            {
                return Ok(DynamicHeaterDecision {
                    hp_on: true,
                    er_on: false,
                    plr: solution.part_load_ratio,
                    er_thermal_w: 0.0,
                    held_off: false,
                });
            }
            let full = hares_physics::duct_model::PreparedDuctStage::forward(
                stage,
                conditions,
                Some(context),
                &DuctOperation {
                    part_load_ratio: 1.0,
                    runtime_fraction: model.runtime_fraction_at(1.0),
                    airstream_sensible_w: model.average_sensible_w(1.0),
                    airstream_latent_w: model.average_latent_w(1.0),
                    on_cycle_sensible_w: model.on_cycle_sensible_w(),
                },
            )?;
            if full.served_sensible_w > 0.0 {
                return Ok(DynamicHeaterDecision {
                    hp_on: true,
                    er_on: false,
                    plr: 1.0,
                    er_thermal_w: 0.0,
                    held_off: false,
                });
            }
            return Ok(DynamicHeaterDecision {
                held_off: true,
                ..off
            });
        }
        if inputs.er_allowed && self.backup_capacity_w > 0.0 {
            let er_model = hares_physics::duct_model::LinearAirstreamModel {
                full_on_sensible_w: self.backup_capacity_w + inputs.fan_full_w,
                full_on_latent_w: 0.0,
            };
            let outcome = stage.invert_ideal(conditions, context, &er_model, request_w, &[])?;
            if let Some(solution) = outcome.solution
                && solution.forward.served_sensible_w > 0.0
            {
                let plr = solution.part_load_ratio;
                return Ok(DynamicHeaterDecision {
                    hp_on: false,
                    er_on: true,
                    plr,
                    er_thermal_w: plr * self.backup_capacity_w,
                    held_off: false,
                });
            }
            if outcome.best_delivery_w > 0.0
                && let Some(solution) = stage
                    .invert_ideal(conditions, context, &er_model, outcome.best_delivery_w, &[])?
                    .solution
                && solution.forward.served_sensible_w > 0.0
            {
                let plr = solution.part_load_ratio;
                return Ok(DynamicHeaterDecision {
                    hp_on: false,
                    er_on: true,
                    plr,
                    er_thermal_w: plr * self.backup_capacity_w,
                    held_off: false,
                });
            }
            let full = stage.forward(
                conditions,
                Some(context),
                &DuctOperation {
                    part_load_ratio: 1.0,
                    runtime_fraction: 1.0,
                    airstream_sensible_w: er_model.average_sensible_w(1.0),
                    airstream_latent_w: 0.0,
                    on_cycle_sensible_w: er_model.on_cycle_sensible_w(),
                },
            )?;
            if full.served_sensible_w > 0.0 {
                return Ok(DynamicHeaterDecision {
                    hp_on: false,
                    er_on: true,
                    plr: 1.0,
                    er_thermal_w: self.backup_capacity_w,
                    held_off: false,
                });
            }
            return Ok(DynamicHeaterDecision {
                held_off: true,
                ..off
            });
        }
        Ok(DynamicHeaterDecision {
            held_off: request_w > 0.0,
            ..off
        })
    }

    /// Net served sensible heat at full compressor operation for an
    /// interpolated variable-speed bracket, evaluated through the same stage
    /// model and forward duct path as the ideal solver. Returns `None` for a
    /// static fallback so the caller keeps the curve-corrected selection.
    pub(super) fn dynamic_hp_full_served_w(
        &self,
        env: &EnvironmentState,
        step_defrost: Option<StepDefrost>,
        speed_index: usize,
        speed_frac: f64,
    ) -> crate::Result<Option<f64>> {
        let inputs =
            self.dynamic_heater_inputs(env, step_defrost, speed_index, speed_frac, true, false);
        match self
            .hvac
            .resolve_dynamic_duct_at_capacity(env, inputs.fan_capacity_w)?
        {
            DynamicDuctResolution::StaticFallback { .. } => Ok(None),
            DynamicDuctResolution::Dynamic {
                stage,
                conditions,
                context,
            } => {
                let model = HeaterDuctModel::new(
                    &self.hvac,
                    inputs.speed_index,
                    inputs.hp_full_w,
                    inputs.hp_cap_w,
                    inputs.fan_full_w,
                    inputs.continuous_defrost_w,
                    inputs.discrete_defrost_w,
                    inputs.latent_fraction,
                );
                let forward = stage.forward(
                    &conditions,
                    Some(&context),
                    &DuctOperation {
                        part_load_ratio: 1.0,
                        runtime_fraction: model.runtime_fraction_at(1.0),
                        airstream_sensible_w: model.average_sensible_w(1.0),
                        airstream_latent_w: model.average_latent_w(1.0),
                        on_cycle_sensible_w: model.on_cycle_sensible_w(),
                    },
                )?;
                Ok(Some(forward.served_sensible_w))
            }
        }
    }

    /// Select the variable-speed bracket for a dynamic ideal request. The
    /// curve-corrected selector supplies the starting bracket, then each
    /// bracket is partitioned at its response extrema so the lowest full-load
    /// root is selected even when duct-driven infiltration makes the response
    /// non-monotonic. The inverse and commit evaluate the same bracket.
    pub(super) fn dynamic_heater_speed_selection(
        &self,
        env: &EnvironmentState,
        step_defrost: Option<StepDefrost>,
        zone_temp_c: f64,
        request_w: f64,
        fallback: SpeedSelection,
        hp_allowed: bool,
    ) -> SpeedSelection {
        if self.hvac.config.speed_control_mode != SpeedControlMode::VariableSpeedIdeal {
            return fallback;
        }
        let source_temp_c = self.source_temp.compute(env);
        let (raw, _) =
            self.hvac
                .curve_corrected_selection(true, request_w, zone_temp_c, source_temp_c, 1.0);
        if !hp_allowed || request_w <= f64::EPSILON {
            return raw;
        }
        let max_index = self
            .hvac
            .config
            .heating_capacities_w
            .len()
            .saturating_sub(1);
        if max_index == 0 {
            return raw;
        }
        let mut low_index = raw.speed_index.min(max_index - 1);
        if raw.speed_frac > 0.0 {
            if raw.speed_frac >= 1.0 {
                low_index += 1;
            }
        } else if raw.part_load_ratio < 1.0 {
            let Ok(Some(full_low)) =
                self.dynamic_hp_full_served_w(env, step_defrost, low_index, 0.0)
            else {
                return raw;
            };
            if full_low >= request_w {
                return raw;
            }
        }

        let tolerance = 1e-11_f64.max(1e-13 * request_w.abs());
        let selection_at = |speed_index: usize, speed_frac: f64| {
            if speed_frac >= 1.0 {
                SpeedSelection {
                    speed_index: speed_index + 1,
                    speed_frac: 0.0,
                    part_load_ratio: 1.0,
                }
            } else {
                SpeedSelection {
                    speed_index,
                    speed_frac: speed_frac.clamp(0.0, 1.0),
                    part_load_ratio: 1.0,
                }
            }
        };
        loop {
            if low_index >= max_index {
                return SpeedSelection {
                    speed_index: max_index,
                    speed_frac: 0.0,
                    part_load_ratio: 1.0,
                };
            }
            let low_served = match self.dynamic_hp_full_served_w(env, step_defrost, low_index, 0.0)
            {
                Ok(Some(value)) => value,
                _ => return raw,
            };
            if low_served >= request_w {
                return selection_at(low_index, 0.0);
            }
            let high_served = match self.dynamic_hp_full_served_w(env, step_defrost, low_index, 1.0)
            {
                Ok(Some(value)) => value,
                _ => return raw,
            };
            let mut served_at = |speed_frac: f64| {
                self.dynamic_hp_full_served_w(env, step_defrost, low_index, speed_frac)
                    .map(|served| served.unwrap_or(f64::NAN))
            };
            let mut extrema = [0.0_f64; 16];
            let mut breakpoints = [0.0_f64; 1];
            let mut breakpoint_count = 0usize;
            if let Some(kink) = self.dynamic_speed_imbalance_breakpoint(env, low_index, request_w) {
                breakpoints[0] = kink;
                breakpoint_count = 1;
            }
            let extrema_count =
                match derivative_extrema(served_at, &breakpoints[..breakpoint_count], &mut extrema)
                {
                    Ok(count) => count,
                    Err(_) => return raw,
                };
            let mut points = [0.0_f64; 19];
            points[0] = 0.0;
            points[1] = 1.0;
            points[2..2 + extrema_count].copy_from_slice(&extrema[..extrema_count]);
            let mut point_count = 2 + extrema_count;
            if breakpoint_count > 0 {
                points[point_count] = breakpoints[0];
                point_count += 1;
            }
            let point_count = sort_and_dedup(&mut points[..point_count]);
            let mut served_values = [0.0_f64; 19];
            for (index, &x) in points[..point_count].iter().enumerate() {
                served_values[index] = if x == 0.0 {
                    low_served
                } else if x == 1.0 {
                    high_served
                } else {
                    match served_at(x) {
                        Ok(value) if value.is_finite() => value,
                        _ => return raw,
                    }
                };
            }
            let root = match find_lowest_partition_root(
                &points[..point_count],
                &served_values[..point_count],
                request_w,
                tolerance,
                tolerance,
                &mut served_at,
            ) {
                Ok(root) => root,
                Err(_) => return raw,
            };
            if let Some((root, _)) = root {
                return selection_at(low_index, root);
            }
            low_index += 1;
        }
    }

    /// Closed-form speed-bracket fraction where the full-load duct imbalance
    /// matches the baseline mechanical imbalance, isolating the
    /// mechanical-imbalance crossover kink in the variable-speed response.
    pub(super) fn dynamic_speed_imbalance_breakpoint(
        &self,
        env: &EnvironmentState,
        low_index: usize,
        request_w: f64,
    ) -> Option<f64> {
        let DynamicDuctBase::Dynamic(model) = self.hvac.resolve_dynamic_duct_base(env).ok()? else {
            return None;
        };
        let context = model.context;
        let baseline_imbalance =
            (context.mechanical_supply_m3_s - context.mechanical_exhaust_m3_s).abs();
        let plf = self.hvac.part_load_factor_at(1.0, low_index);
        let runtime_fraction = if plf > 0.0 {
            (1.0 / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        if baseline_imbalance <= 0.0 || runtime_fraction <= 0.0 {
            return None;
        }
        let target_imbalance = baseline_imbalance / runtime_fraction;
        let low_capacity = self.stage_nominal_capacity_w(low_index, 0.0);
        let high_capacity = self.stage_nominal_capacity_w(low_index, 1.0);
        let rho = model.conditions.outdoor_air_density_kg_m3;
        let k_low = model
            .geometry
            .duct_imbalance_m3_s_at_capacity(low_capacity, rho);
        let k_high = model
            .geometry
            .duct_imbalance_m3_s_at_capacity(high_capacity, rho);
        let slope = k_high - k_low;
        if slope.abs() <= f64::EPSILON {
            return None;
        }
        let fraction = (target_imbalance - k_low) / slope;
        let valid = fraction.is_finite() && fraction > 0.0 && fraction < 1.0;
        if !valid || request_w <= f64::EPSILON {
            return None;
        }
        Some(fraction)
    }

    pub(super) fn resolve_dynamic_heater_ideal(
        &self,
        env: &EnvironmentState,
        step_defrost: Option<StepDefrost>,
        staging: DynamicHeaterStaging,
        request_w: f64,
    ) -> crate::Result<Option<DynamicHeaterOutcome>> {
        if !self.hvac.dynamic_ducts_active() || !self.use_ideal || request_w <= f64::EPSILON {
            return Ok(None);
        }
        let inputs = self.dynamic_heater_inputs(
            env,
            step_defrost,
            staging.speed_index,
            staging.speed_frac,
            staging.hp_allowed,
            staging.er_allowed,
        );
        match self
            .hvac
            .resolve_dynamic_duct_at_capacity(env, inputs.fan_capacity_w)?
        {
            DynamicDuctResolution::StaticFallback {
                served_fraction, ..
            } => Ok(Some(DynamicHeaterOutcome::StaticFallback {
                served_fraction,
            })),
            resolution @ DynamicDuctResolution::Dynamic { .. } => {
                let request = self.hvac.pre_dse_capacity_w(request_w);
                self.solve_dynamic_heater_decision(&resolution, inputs, request)
                    .map(|decision| Some(DynamicHeaterOutcome::Dynamic(decision)))
            }
        }
    }

    /// Defrost heat and electric components at a dynamic decision's operating
    /// point, evaluated through the same availability model as the commit.
    pub(super) fn dynamic_defrost_delivery(
        &self,
        env: &EnvironmentState,
        inputs: DynamicHeaterInputs,
        step_defrost: Option<StepDefrost>,
        plr: f64,
    ) -> StepDefrostDelivery {
        let zone_temp_c = self
            .hvac
            .config
            .zone_id
            .and_then(|zone| env.zones.iter().find(|z| z.id == zone))
            .map_or(20.0, |zone| zone.temperature_c);
        let source_temp_c = self.source_temp.compute(env);
        let num_speeds = self.hvac.config.heating_capacities_w.len().max(1);
        let stage_capacity_w = self.stage_nominal_capacity_w(inputs.speed_index, inputs.speed_frac);
        let cap_eval = self.hvac.interpolated_biquadratic(
            inputs.speed_index * 2,
            self.hvac.curve_interpolation_frac(inputs.speed_frac),
            num_speeds,
            zone_temp_c,
            source_temp_c,
            1.0,
        );
        let steady_capacity_w = (stage_capacity_w * cap_eval.flow_adjusted).max(0.0);
        let dt_min = env.time_step_secs().max(0.0) / 60.0;
        let mut startup = self.hvac.runtime.startup;
        let startup_mult = startup.capacity_multiplier(true, dt_min);
        let power_capacity_w = (steady_capacity_w * startup_mult * plr)
            .min(steady_capacity_w * self.hvac.control.max_capacity_fraction);
        let plf = self.hvac.part_load_factor_at(plr, inputs.speed_index);
        let runtime_fraction = if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let stage_eir = if matches!(
            self.hvac.config.speed_control_mode,
            SpeedControlMode::MultiSpeedInterpolated | SpeedControlMode::VariableSpeedIdeal
        ) {
            self.hvac
                .interpolated_eir(inputs.speed_index, inputs.speed_frac)
        } else {
            self.hvac.eir_at_stage(inputs.speed_index)
        };
        let eir_eval = self.hvac.interpolated_biquadratic(
            inputs.speed_index * 2 + 1,
            self.hvac.curve_interpolation_frac(inputs.speed_frac),
            num_speeds,
            zone_temp_c,
            source_temp_c,
            1.0,
        );
        let eir_ratio = if plf > 0.0 {
            eir_eval.flow_adjusted / plf
        } else {
            eir_eval.flow_adjusted
        };
        self.step_defrost_delivery(&HpOperatingPoint {
            capacity_w: (inputs.hp_full_w * plr).min(inputs.hp_cap_w).max(0.0),
            power_capacity_w,
            stage_eir,
            eir_ratio,
            part_load_ratio: plr,
            runtime_fraction,
            defrost: step_defrost,
            speed_index: inputs.speed_index,
            speed_frac: inputs.speed_frac,
            discrete: None,
        })
    }

    /// Whether a dynamic decision still delivers after the power limit sheds
    /// backup and scales the remaining components. The final operation uses
    /// the same load, voltage, defrost, and resistance composition as the
    /// committing step before evaluating the exact duct forward model.
    pub(super) fn dynamic_decision_delivers(
        &self,
        env: &EnvironmentState,
        resolution: &DynamicDuctResolution,
        inputs: DynamicHeaterInputs,
        step_defrost: Option<StepDefrost>,
        decision: DynamicHeaterDecision,
    ) -> bool {
        if decision.held_off || (!decision.hp_on && !decision.er_on) {
            return false;
        }
        let DynamicDuctResolution::Dynamic {
            stage,
            conditions,
            context,
        } = resolution
        else {
            return false;
        };
        let model = HeaterDuctModel::new(
            &self.hvac,
            inputs.speed_index,
            inputs.hp_full_w,
            inputs.hp_cap_w,
            inputs.fan_full_w,
            inputs.continuous_defrost_w,
            inputs.discrete_defrost_w,
            inputs.latent_fraction,
        );
        let defrost = if decision.hp_on {
            self.dynamic_defrost_delivery(env, inputs, step_defrost, decision.plr)
        } else {
            StepDefrostDelivery::default()
        };
        let fan_heat_w = inputs.fan_full_w * decision.plr;
        let backup_survives = decision.er_on
            && self.backup_survives_power_limit(env, decision.er_thermal_w, fan_heat_w, defrost);
        let (motor_multiplier, fan_multiplier, resistive_multiplier) =
            self.voltage_response_multipliers(env);
        let effective_load = self.compressor_load_fraction();
        let nonbackup_electric_w = defrost.motor_electric_w * effective_load * motor_multiplier
            + defrost.continuous_resistive_electric_w * effective_load * resistive_multiplier
            + defrost.resistive_electric_w * resistive_multiplier
            + fan_heat_w * effective_load * fan_multiplier;
        let power_limit_ratio = if nonbackup_electric_w > self.ctrl_power_limit_w {
            self.ctrl_power_limit_w / nonbackup_electric_w.max(f64::MIN_POSITIVE)
        } else {
            1.0
        };
        let modulated_scale = effective_load * power_limit_ratio;
        let backup_heat_w = if backup_survives {
            decision.er_thermal_w * resistive_multiplier
        } else {
            0.0
        };
        let backup_on_cycle_w = if !decision.hp_on && decision.plr > 0.0 {
            backup_heat_w / decision.plr
        } else {
            backup_heat_w
        };
        let runtime_fraction = if decision.hp_on {
            model.runtime_fraction_at(decision.plr)
        } else {
            decision.plr
        };
        let hp_average_w = model.hp_average_w(decision.plr);
        let hp_sensible_w = hp_average_w * (1.0 - inputs.latent_fraction);
        let latent_average_w = model.latent_average_w(decision.plr);
        let airstream_sensible_w = hp_sensible_w * modulated_scale
            + fan_heat_w * fan_multiplier * modulated_scale
            + runtime_fraction
                * inputs.continuous_defrost_w
                * resistive_multiplier
                * modulated_scale
            + inputs.discrete_defrost_w * resistive_multiplier * power_limit_ratio
            + backup_heat_w;
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let operation = DuctOperation {
            part_load_ratio: decision.plr,
            runtime_fraction: runtime_fraction * availability.fraction(),
            airstream_sensible_w: availability.served(airstream_sensible_w),
            airstream_latent_w: availability.served(latent_average_w * modulated_scale),
            on_cycle_sensible_w: model.hp_average_w(1.0)
                * (1.0 - inputs.latent_fraction)
                * modulated_scale
                + inputs.fan_full_w * fan_multiplier * modulated_scale
                + inputs.continuous_defrost_w * resistive_multiplier * modulated_scale
                + inputs.discrete_defrost_w * resistive_multiplier * power_limit_ratio
                + backup_on_cycle_w,
        };
        stage
            .forward(conditions, Some(context), &operation)
            .is_ok_and(|forward| forward.served_sensible_w > 0.0)
    }

    /// Project a planned cycling or forced control through the committed
    /// forward composition and report whether it delivers net heat. Positive
    /// static fallback returns `None` so the caller's established static
    /// availability and power-limit predicate remains authoritative.
    pub(super) fn dynamic_projected_control_delivers(
        &self,
        env: &EnvironmentState,
        control: DynamicHeaterDecision,
        speed_index: usize,
        speed_frac: f64,
    ) -> Option<bool> {
        if !control.hp_on && !control.er_on {
            return Some(false);
        }
        let plr = control.plr.clamp(0.0, 1.0);
        if plr <= 0.0 && !control.er_on {
            return Some(false);
        }
        let step_defrost = self.step_defrost(env, env.time_step_secs().max(0.0));
        let inputs = self.dynamic_heater_inputs(
            env,
            step_defrost,
            speed_index,
            speed_frac,
            control.hp_on,
            control.er_on,
        );
        let resolution = match self
            .hvac
            .resolve_dynamic_duct_at_capacity(env, inputs.fan_capacity_w)
        {
            Ok(resolution) => resolution,
            Err(_) => return Some(false),
        };
        match resolution {
            DynamicDuctResolution::StaticFallback {
                served_fraction, ..
            } => (served_fraction <= 0.0).then_some(false),
            resolution @ DynamicDuctResolution::Dynamic { .. } => {
                let decision = DynamicHeaterDecision {
                    plr,
                    er_thermal_w: if control.er_on {
                        control.er_thermal_w.max(0.0)
                    } else {
                        0.0
                    },
                    held_off: false,
                    ..control
                };
                Some(self.dynamic_decision_delivers(
                    env,
                    &resolution,
                    inputs,
                    step_defrost,
                    decision,
                ))
            }
        }
    }

    /// Live dynamic-duct delivery predicate for an ideal heating request.
    pub(super) fn dynamic_heating_delivers(
        &self,
        env: &EnvironmentState,
        requested_w: f64,
        resolution: &DynamicDuctResolution,
        inputs: DynamicHeaterInputs,
        step_defrost: Option<StepDefrost>,
    ) -> bool {
        if requested_w <= 1.0 || self.ctrl_power_limit_w <= 0.0 {
            return false;
        }
        let request = self.hvac.pre_dse_capacity_w(requested_w);
        match self.solve_dynamic_heater_decision(resolution, inputs, request) {
            Ok(decision) => {
                self.dynamic_decision_delivers(env, resolution, inputs, step_defrost, decision)
            }
            Err(_) => false,
        }
    }

    /// Resolve the selected-stage duct model for the committed step and
    /// return its net physical delivery. Missing context and invalid stage
    /// geometry fail closed through the typed error.
    pub(super) fn compute_step_dynamic_delivery(
        &self,
        env: &EnvironmentState,
        step: &HeaterStep,
    ) -> crate::Result<Option<DynamicDuctDelivery>> {
        let dynamic_resolution = if self.hvac.dynamic_ducts_active() {
            let hp_control_active = matches!(
                self.operating_mode,
                OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
            );
            let stage_capacity_w = self.dynamic_fan_capacity_w(
                self.hvac.runtime.last_speed_index,
                self.hvac.runtime.last_speed_frac,
                hp_control_active,
            );
            Some(
                self.hvac
                    .resolve_dynamic_duct_at_capacity(env, stage_capacity_w)?,
            )
        } else {
            None
        };
        let dynamic_delivery = match &dynamic_resolution {
            Some(DynamicDuctResolution::StaticFallback {
                served_fraction,
                duct_loss_fraction,
            }) => {
                let sensible_airstream = (step.thermal_output_w - step.latent_gain_w).max(0.0);
                let latent_airstream = step.latent_gain_w.max(0.0);
                Some(DynamicDuctDelivery {
                    served_sensible_w: sensible_airstream * served_fraction,
                    served_latent_w: latent_airstream * served_fraction,
                    duct_zone_sensible_w: sensible_airstream * duct_loss_fraction,
                    duct_zone_latent_w: latent_airstream * duct_loss_fraction,
                    infiltration_sensible_w: 0.0,
                    duct_loss_w: directional_duct_loss_w(
                        step.thermal_output_w
                            - (sensible_airstream + latent_airstream) * served_fraction,
                    ),
                    held_off: false,
                })
            }
            Some(DynamicDuctResolution::Dynamic {
                stage,
                conditions,
                context,
            }) => {
                if step.thermal_output_w <= 0.0 {
                    Some(DynamicDuctDelivery {
                        held_off: true,
                        ..DynamicDuctDelivery::default()
                    })
                } else {
                    let plr = self.hvac.runtime.duty_cycle.clamp(0.0, 1.0);
                    let hp_mode = matches!(
                        self.operating_mode,
                        OperatingMode::HeatingHP | OperatingMode::HeatingHPAndER
                    );
                    let runtime_fraction = if hp_mode {
                        let plf = self.hvac.runtime.plf_state;
                        if plf > 0.0 {
                            (plr / plf).clamp(0.0, 1.0)
                        } else {
                            1.0
                        }
                    } else {
                        plr
                    };
                    let airstream_sensible = (step.thermal_output_w - step.latent_gain_w).max(0.0);
                    let airstream_latent = step.latent_gain_w.max(0.0);
                    let operation = hares_physics::duct_model::DuctOperation {
                        part_load_ratio: plr,
                        runtime_fraction: runtime_fraction
                            * BusAvailability::of(&env.grid, self.electrical_bus_id()).fraction(),
                        airstream_sensible_w: airstream_sensible,
                        airstream_latent_w: airstream_latent,
                        on_cycle_sensible_w: step.on_cycle_sensible_w,
                    };
                    let forward = stage.forward(conditions, Some(context), &operation)?;
                    // A heating step whose duct moisture exchange outweighs
                    // the sensible heat it delivers has no net heating output;
                    // hold it off rather than publish a negative heating
                    // thermal output and negative EBM capacity.
                    let held_off = dynamic_heating_delivery_holds_off(
                        forward.served_sensible_w,
                        forward.served_latent_w,
                    );
                    let delivery = if held_off {
                        DynamicDuctDelivery {
                            held_off: true,
                            ..DynamicDuctDelivery::default()
                        }
                    } else {
                        dynamic_delivery_from_forward(&forward, step.thermal_output_w, false)
                    };
                    Some(delivery)
                }
            }
            None => None,
        };
        Ok(dynamic_delivery)
    }
}

#[cfg(test)]
mod tests {
    use hares_physics::duct_model::bisect_bracketed_root;

    #[test]
    fn full_load_root_bisection_handles_both_response_directions() {
        let response = |x: f64| (x - 0.25) * (x - 0.75);
        let target = 0.02;
        let expected = (1.0 - libm::sqrt(0.33)) / 2.0;
        let (descending, _) =
            bisect_bracketed_root(target, 0.0, 0.25, response(0.0), 1.0e-12, &mut |x| {
                Ok(response(x))
            })
            .expect("the descending bracket contains a root");
        assert!(
            (descending - expected).abs() < 1.0e-9,
            "descending root must be {expected}, got {descending}"
        );

        let (ascending, _) =
            bisect_bracketed_root(target, 0.75, 1.0, response(0.75), 1.0e-12, &mut |x| {
                Ok(response(x))
            })
            .expect("the ascending bracket contains a root");
        let expected = 1.0 - expected;
        assert!(
            (ascending - expected).abs() < 1.0e-9,
            "ascending root must be {expected}, got {ascending}"
        );
    }
}
