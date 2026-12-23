//! Dynamic ducted cooling inversion for the DX cooling core.
//!
//! The static and unity cooling paths keep `ideal_cooling.rs`'s
//! `BracketBlend` arithmetic unchanged. When the shared duct distribution
//! resolves a live dynamic model, this module inverts the signed net
//! conditioned-zone sensible demand directly through the coupled duct
//! forward equations, carrying per-stage nominal airflow and cubic blower
//! power from the cached stage evaluation.

use hares_physics::duct_model::{
    DuctAirstreamModel, DuctConditions, DuctForwardResult, DuctOperation, DuctSensibleResponse,
    DuctStepContext, PreparedDuctStage, find_lowest_partition_root, plf_sensible_critical_points,
    sort_and_dedup,
};
use hares_types::{EnvironmentState, HaresError};

use super::super::HvacEquipment;
use super::super::ideal_cooling::{
    BracketBlend, IdealCoolingInputs, IdealCoolingMode, IdealCoolingOutcome, IdealCoolingSolution,
    IdealCoolingStage, bracket_breakpoints, bracket_stage_at as blend_bracket_stage,
    solve_ideal_cooling,
};
use super::{CoolingCore, IdealStageEvaluation};
use crate::hvac::duct_distribution::{
    DynamicDuctBase, DynamicDuctModel, derivative_extrema, dynamic_cooling_delivery_holds_off,
};

/// Signed request magnitude used for reachability previews: far below any
/// physical cooling delivery so `invert_ideal` returns the reachable extreme
/// instead of a zero-request root.
pub(super) const REACHABILITY_REQUEST_W: f64 = -1.0e15;
const ROOT_TOLERANCE: f64 = 1e-12;
const MAX_CRITICAL_POINTS: usize = 16;
const MAX_PARTITION_POINTS: usize = 24;

/// Corrected static ASHRAE 152 fallback selected when the live context has no
/// mechanical-flow direction. The cooling step distributes through these
/// fractions instead of the dynamic forward model.
#[derive(Clone, Copy, Debug)]
pub(super) struct StaticDuctFallback {
    pub served_fraction: f64,
    pub duct_loss_fraction: f64,
}

/// Result of the dynamic-duct ideal cooling evaluation.
#[derive(Clone, Copy, Debug)]
pub(super) struct DynamicCoolingEvaluation {
    pub outcome: IdealCoolingOutcome,
    pub fallback: Option<StaticDuctFallback>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CoolingStage {
    capacity_w: f64,
    shr: f64,
    blower_fan_w: f64,
    flow_m3_s: f64,
}

fn stage_at(eval: &IdealStageEvaluation, index: usize) -> CoolingStage {
    CoolingStage {
        capacity_w: eval.stages[index].capacity_w,
        shr: eval.stages[index].shr,
        blower_fan_w: eval.stages[index].blower_fan_w,
        flow_m3_s: eval.flow_m3_s[index],
    }
}

fn bracket_stage_at(
    blend: BracketBlend,
    eval: &IdealStageEvaluation,
    lo: usize,
    frac: f64,
) -> CoolingStage {
    let bracket = (eval.stages[lo], eval.stages[lo + 1]);
    let blended = blend_bracket_stage(blend, bracket, frac);
    CoolingStage {
        capacity_w: blended.capacity_w,
        shr: blended.shr,
        blower_fan_w: blended.blower_fan_w,
        flow_m3_s: (1.0 - frac) * eval.flow_m3_s[lo] + frac * eval.flow_m3_s[lo + 1],
    }
}

/// PLR/RTF cycling model for one cooling stage under the coupled duct model.
struct CoolingCycleModel<'a> {
    hvac: &'a HvacEquipment,
    stage: CoolingStage,
    stage_index: usize,
    capacity_slope: f64,
    capacity_ceiling: f64,
    economizer_full_w: f64,
    oa_fan_full_w: f64,
}

impl<'a> CoolingCycleModel<'a> {
    fn new(
        hvac: &'a HvacEquipment,
        stage: CoolingStage,
        stage_index: usize,
        startup_multiplier: f64,
        capacity_ceiling: f64,
        economizer_full_w: f64,
        oa_fan_full_w: f64,
    ) -> Self {
        Self {
            hvac,
            stage,
            stage_index,
            capacity_slope: (startup_multiplier * stage.capacity_w).max(0.0),
            capacity_ceiling: capacity_ceiling.max(0.0),
            economizer_full_w,
            oa_fan_full_w,
        }
    }

    fn pre_startup_coil_capacity_w(&self, plr: f64) -> f64 {
        (self.capacity_slope * plr)
            .min(self.capacity_ceiling)
            .max(0.0)
    }

    fn economizer_effective_w(&self, plr: f64) -> f64 {
        self.economizer_full_w * plr
    }

    fn coil_capacity_w(&self, plr: f64) -> f64 {
        (self.pre_startup_coil_capacity_w(plr) - self.economizer_effective_w(plr)).max(0.0)
    }

    fn economizer_applied_w(&self, plr: f64) -> f64 {
        self.pre_startup_coil_capacity_w(plr) - self.coil_capacity_w(plr)
    }

    fn fan_average_w(&self, plr: f64) -> f64 {
        (self.stage.blower_fan_w + self.oa_fan_full_w) * plr
    }

    fn average_sensible_at(&self, plr: f64) -> f64 {
        let coil = self.coil_capacity_w(plr);
        let econ = self.economizer_applied_w(plr);
        -(self.stage.shr.clamp(0.0, 1.0) * coil + econ) + self.fan_average_w(plr)
    }

    fn average_latent_at(&self, plr: f64) -> f64 {
        let coil = self.coil_capacity_w(plr);
        -(1.0 - self.stage.shr.clamp(0.0, 1.0)) * coil
    }

    fn runtime_fraction_at(&self, plr: f64) -> f64 {
        let plf = self.hvac.part_load_factor_at(plr, self.stage_index);
        if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        }
    }

    fn breakpoints(&self) -> ([f64; 4], usize) {
        let mut points = [0.0_f64; 4];
        let mut count = 0usize;
        if self.capacity_slope > 0.0 {
            let cap_crossing = self.capacity_ceiling / self.capacity_slope;
            if cap_crossing.is_finite() && cap_crossing > 0.0 && cap_crossing < 1.0 {
                points[count] = cap_crossing;
                count += 1;
            }
            if self.economizer_full_w > 0.0 {
                let econ_crossing = self.capacity_ceiling / self.economizer_full_w;
                if econ_crossing.is_finite() && econ_crossing > 0.0 && econ_crossing < 1.0 {
                    points[count] = econ_crossing;
                    count += 1;
                }
            }
        }
        (points, count)
    }

    fn identity_runtime_cycle(&self) -> bool {
        let (plf_min, plf_max) = self.hvac.resolved_plf_bounds(self.stage_index);
        self.hvac.config.eir_plr_coefficients.is_none()
            && self
                .hvac
                .runtime
                .plf_cooling_degradation_coeff
                .clamp(0.0, 1.0)
                == 0.0
            && plf_min <= 1.0
            && plf_max >= 1.0
    }

    /// Derivative of the average sensible airstream heat with respect to
    /// `plr` on the smooth affine segment containing `mid` (the runtime
    /// coefficient is zero because cooling output does not depend on the
    /// runtime fraction).
    fn airstream_plr_slope_at(&self, mid: f64) -> f64 {
        let pre_mid = (self.capacity_slope * mid)
            .min(self.capacity_ceiling)
            .max(0.0);
        let pre_slope = if self.capacity_slope * mid <= self.capacity_ceiling {
            self.capacity_slope
        } else {
            0.0
        };
        let econ_mid = self.economizer_full_w * mid;
        let coil_slope = if pre_mid > econ_mid {
            pre_slope - self.economizer_full_w
        } else {
            0.0
        };
        let shr = self.stage.shr.clamp(0.0, 1.0);
        -pre_slope + (1.0 - shr) * coil_slope + self.stage.blower_fan_w + self.oa_fan_full_w
    }

    fn airstream_latent_plr_slope_at(&self, mid: f64) -> f64 {
        let pre_mid = (self.capacity_slope * mid)
            .min(self.capacity_ceiling)
            .max(0.0);
        let pre_slope = if self.capacity_slope * mid <= self.capacity_ceiling {
            self.capacity_slope
        } else {
            0.0
        };
        let econ_mid = self.economizer_full_w * mid;
        let coil_slope = if pre_mid > econ_mid {
            pre_slope - self.economizer_full_w
        } else {
            0.0
        };
        -(1.0 - self.stage.shr.clamp(0.0, 1.0)) * coil_slope
    }

    fn sensible_segment(&self, mid: f64) -> (f64, f64) {
        (self.airstream_plr_slope_at(mid), 0.0)
    }

    fn latent_segment(&self, mid: f64) -> (f64, f64) {
        (self.airstream_latent_plr_slope_at(mid), 0.0)
    }

    fn forward_at(
        &self,
        prepared: &PreparedDuctStage,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        plr: f64,
    ) -> Result<DuctForwardResult, HaresError> {
        let operation = DuctOperation {
            part_load_ratio: plr,
            runtime_fraction: self.runtime_fraction_at(plr),
            airstream_sensible_w: self.average_sensible_at(plr),
            airstream_latent_w: self.average_latent_at(plr),
            on_cycle_sensible_w: self.average_sensible_at(1.0),
        };
        prepared.forward(conditions, Some(context), &operation)
    }
}

impl DuctAirstreamModel for CoolingCycleModel<'_> {
    fn on_cycle_sensible_w(&self) -> f64 {
        self.average_sensible_at(1.0)
    }

    fn average_sensible_w(&self, plr: f64) -> f64 {
        self.average_sensible_at(plr)
    }

    fn average_latent_w(&self, plr: f64) -> f64 {
        self.average_latent_at(plr)
    }

    fn runtime_fraction(&self, plr: f64) -> f64 {
        self.runtime_fraction_at(plr)
    }

    fn sensible_critical_points(
        &self,
        response: &DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, HaresError> {
        let (breakpoints, count) = self.breakpoints();
        let plf_coefficients = self.hvac.resolved_plf_coefficients(self.stage_index);
        let (plf_min, plf_max) = self.hvac.resolved_plf_bounds(self.stage_index);
        let segment = |mid: f64| (self.airstream_plr_slope_at(mid), 0.0);
        plf_sensible_critical_points(
            response,
            plf_coefficients,
            plf_min,
            plf_max,
            &breakpoints[..count],
            &segment,
            out,
        )
    }

    fn linear_unity_cycle_sensible_w(&self) -> Option<f64> {
        if self.identity_runtime_cycle()
            && self.capacity_slope > 0.0
            && self.capacity_slope <= self.capacity_ceiling
            && self.economizer_full_w == 0.0
        {
            Some(self.average_sensible_at(1.0))
        } else {
            None
        }
    }
}

struct BracketEvaluator<'a> {
    hvac: &'a HvacEquipment,
    model: DynamicDuctModel,
    eval: &'a IdealStageEvaluation,
    lo: usize,
    blend: BracketBlend,
    startup: f64,
    cap_pre_startup: f64,
    economizer_full_w: f64,
    oa_fan_full_w: f64,
    forced_unity_plf: bool,
}

#[derive(Clone, Copy, Debug)]
struct BracketSearchOutcome {
    root: Option<IdealCoolingSolution>,
    best_solution: Option<IdealCoolingSolution>,
    max_sensible_w: f64,
}

#[derive(Clone, Copy, Debug)]
struct NetCoolingCandidate {
    solution: IdealCoolingSolution,
    binding_w: f64,
}

fn cooling_binding_w(forward: &DuctForwardResult) -> f64 {
    forward
        .served_sensible_w
        .max(forward.served_sensible_w + forward.served_latent_w)
}

impl BracketEvaluator<'_> {
    fn stage_at(&self, frac: f64) -> CoolingStage {
        bracket_stage_at(self.blend, self.eval, self.lo, frac)
    }

    fn evaluate_forward(&self, frac: f64) -> Result<Option<DuctForwardResult>, HaresError> {
        let f = frac.clamp(0.0, 1.0);
        let stage = self.stage_at(f);
        if stage.flow_m3_s <= 0.0 || stage.capacity_w <= 0.0 {
            return Ok(None);
        }
        let prepared = self.model.geometry.prepare_for_flow_m3_s(stage.flow_m3_s)?;
        let pre_startup_capacity = stage.capacity_w.min(self.cap_pre_startup).max(0.0);
        let capacity_pre_econ = self.startup * pre_startup_capacity;
        let coil_capacity = (capacity_pre_econ - self.economizer_full_w).max(0.0);
        let econ_applied = capacity_pre_econ - coil_capacity;
        let shr = stage.shr.clamp(0.0, 1.0);
        let fan_full = stage.blower_fan_w + self.oa_fan_full_w;
        let airstream_sensible = -(shr * coil_capacity + econ_applied) + fan_full;
        let airstream_latent = -(1.0 - shr) * coil_capacity;
        let stage_index = if f >= 1.0 - ROOT_TOLERANCE {
            self.lo + 1
        } else {
            self.lo
        };
        let runtime_fraction = if self.forced_unity_plf {
            1.0
        } else {
            let plf = self.hvac.part_load_factor_at(1.0, stage_index);
            if plf > 0.0 {
                (1.0 / plf).clamp(0.0, 1.0)
            } else {
                1.0
            }
        };
        let operation = DuctOperation {
            part_load_ratio: 1.0,
            runtime_fraction,
            airstream_sensible_w: airstream_sensible,
            airstream_latent_w: airstream_latent,
            on_cycle_sensible_w: airstream_sensible,
        };
        prepared
            .forward(
                &self.model.conditions,
                Some(&self.model.context),
                &operation,
            )
            .map(Some)
    }

    fn evaluate_net_sensible(&self, frac: f64) -> Result<f64, HaresError> {
        Ok(self
            .evaluate_forward(frac)?
            .map_or(0.0, |forward| forward.served_sensible_w))
    }

    fn solution_at(&self, frac: f64, net_sensible_w: f64) -> IdealCoolingSolution {
        let f = frac.clamp(0.0, 1.0);
        let stage = self.stage_at(f);
        let total_before_startup = if self.startup > 0.0 {
            stage.capacity_w.min(self.cap_pre_startup).max(0.0)
        } else {
            0.0
        };
        let (speed_index, speed_frac) = if f >= 1.0 - ROOT_TOLERANCE {
            (self.lo + 1, 0.0)
        } else if f <= ROOT_TOLERANCE {
            (self.lo, 0.0)
        } else {
            (self.lo, f)
        };
        IdealCoolingSolution {
            speed_index,
            speed_frac,
            part_load_ratio: 1.0,
            total_before_startup_w: total_before_startup,
            blower_full_on_w: stage.blower_fan_w,
            net_sensible_w: (-net_sensible_w).max(0.0),
        }
    }

    fn base_partition(&self) -> ([f64; MAX_PARTITION_POINTS], usize) {
        let mut points = [0.0_f64; MAX_PARTITION_POINTS];
        let mut count = 2usize;
        points[0] = 0.0;
        points[1] = 1.0;
        let (breakpoints, bp_count) = bracket_breakpoints(
            self.bracket_stages(),
            self.cap_pre_startup,
            self.startup,
            self.economizer_full_w,
        );
        for &point in breakpoints[..bp_count].iter() {
            if point.is_finite() && point > 0.0 && point < 1.0 && count < MAX_PARTITION_POINTS {
                points[count] = point;
                count += 1;
            }
        }
        if let Some(kink) = self.imbalance_breakpoint()
            && count < MAX_PARTITION_POINTS
        {
            points[count] = kink;
            count += 1;
        }
        (points, sort_and_dedup(&mut points[..count]))
    }

    fn bracket_stages(&self) -> (IdealCoolingStage, IdealCoolingStage) {
        (self.eval.stages[self.lo], self.eval.stages[self.lo + 1])
    }

    /// Closed-form speed-bracket fraction where the runtime-weighted duct
    /// imbalance matches the baseline mechanical imbalance, isolating the
    /// mechanical-imbalance crossover kink in the variable-speed response.
    fn imbalance_breakpoint(&self) -> Option<f64> {
        let context = &self.model.context;
        let baseline_imbalance =
            (context.mechanical_supply_m3_s - context.mechanical_exhaust_m3_s).abs();
        let runtime = if self.forced_unity_plf {
            1.0
        } else {
            let plf = self.hvac.part_load_factor_at(1.0, self.lo);
            if plf > 0.0 {
                (1.0 / plf).clamp(0.0, 1.0)
            } else {
                1.0
            }
        };
        if baseline_imbalance <= 0.0 || runtime <= 0.0 {
            return None;
        }
        let target_imbalance = baseline_imbalance / runtime;
        let rho = self.model.conditions.outdoor_air_density_kg_m3;
        let k_low = self
            .model
            .geometry
            .duct_imbalance_m3_s_at_flow(self.eval.flow_m3_s[self.lo], rho);
        let k_high = self
            .model
            .geometry
            .duct_imbalance_m3_s_at_flow(self.eval.flow_m3_s[self.lo + 1], rho);
        let slope = k_high - k_low;
        if slope.abs() <= f64::EPSILON {
            return None;
        }
        let fraction = (target_imbalance - k_low) / slope;
        (fraction.is_finite() && fraction > 0.0 && fraction < 1.0).then_some(fraction)
    }

    fn with_extrema(
        &self,
        points: &mut [f64; MAX_PARTITION_POINTS],
        count: usize,
    ) -> Result<usize, HaresError> {
        let mut extrema = [0.0_f64; MAX_CRITICAL_POINTS];
        let extrema_count = derivative_extrema(
            |f| self.evaluate_net_sensible(f),
            &points[..count],
            &mut extrema,
        )?;
        let mut total = count;
        for &point in extrema[..extrema_count].iter() {
            if total >= points.len() {
                return Err(HaresError::Physics(
                    "cooling bracket solver exceeded partition buffer capacity".to_string(),
                ));
            }
            points[total] = point;
            total += 1;
        }
        Ok(sort_and_dedup(&mut points[..total]))
    }

    fn net_cooling_candidate(&self) -> Result<Option<NetCoolingCandidate>, HaresError> {
        let (mut points, count) = self.base_partition();
        let mut extrema = [0.0_f64; MAX_CRITICAL_POINTS];
        let extrema_count = derivative_extrema(
            |f| {
                self.evaluate_forward(f)
                    .map(|forward| forward.map_or(0.0, |forward| cooling_binding_w(&forward)))
            },
            &points[..count],
            &mut extrema,
        )?;
        let mut total = count;
        for &point in extrema[..extrema_count].iter() {
            if total >= points.len() {
                return Err(HaresError::Physics(
                    "cooling bracket reachability exceeded partition buffer capacity".to_string(),
                ));
            }
            points[total] = point;
            total += 1;
        }
        let count = sort_and_dedup(&mut points[..total]);
        let mut best: Option<NetCoolingCandidate> = None;
        for &point in &points[..count] {
            let Some(forward) = self.evaluate_forward(point)? else {
                continue;
            };
            if dynamic_cooling_delivery_holds_off(
                forward.served_sensible_w,
                forward.served_latent_w,
            ) {
                continue;
            }
            let binding_w = cooling_binding_w(&forward);
            if best.is_none_or(|current| binding_w < current.binding_w) {
                best = Some(NetCoolingCandidate {
                    solution: self.solution_at(point, forward.served_sensible_w),
                    binding_w,
                });
            }
        }
        Ok(best)
    }

    fn search(&self, request_w: Option<f64>) -> Result<BracketSearchOutcome, HaresError> {
        let (mut points, count) = self.base_partition();
        let mut ys = [0.0_f64; MAX_PARTITION_POINTS];
        for index in 0..count {
            ys[index] = self.evaluate_net_sensible(points[index])?;
        }
        let request = request_w.filter(|&value| value.is_finite() && value > f64::EPSILON);
        if let Some(request_w) = request {
            let target = -request_w;
            let tol = 1.0e-9 * request_w.max(1.0);
            if let Some((root_f, root_y)) =
                self.find_root(&points[..count], &ys[..count], target, tol)?
            {
                return Ok(BracketSearchOutcome {
                    root: Some(self.solution_at(root_f, root_y)),
                    best_solution: None,
                    max_sensible_w: request_w,
                });
            }
            // Interior extrema may make the bracket non-monotonic or hold its
            // maximum between breakpoints; add them and scan again.
            let count = self.with_extrema(&mut points, count)?;
            for index in 0..count {
                ys[index] = self.evaluate_net_sensible(points[index])?;
            }
            if let Some((root_f, root_y)) =
                self.find_root(&points[..count], &ys[..count], target, tol)?
            {
                return Ok(BracketSearchOutcome {
                    root: Some(self.solution_at(root_f, root_y)),
                    best_solution: None,
                    max_sensible_w: request_w,
                });
            }
            let best = self.best_point(&points[..count], &ys[..count]);
            return Ok(BracketSearchOutcome {
                root: None,
                best_solution: best
                    .filter(|(_, net)| *net < 0.0)
                    .map(|(f, net)| self.solution_at(f, net)),
                max_sensible_w: best.map_or(0.0, |(_, net)| (-net).max(0.0)),
            });
        }
        let count = self.with_extrema(&mut points, count)?;
        for index in 0..count {
            ys[index] = self.evaluate_net_sensible(points[index])?;
        }
        let best = self.best_point(&points[..count], &ys[..count]);
        Ok(BracketSearchOutcome {
            root: None,
            best_solution: None,
            max_sensible_w: best.map_or(0.0, |(_, net)| (-net).max(0.0)),
        })
    }

    fn find_root(
        &self,
        points: &[f64],
        ys: &[f64],
        target: f64,
        tol: f64,
    ) -> Result<Option<(f64, f64)>, HaresError> {
        let root_tolerance = 1e-12_f64.max(1e-11 * target.abs());
        find_lowest_partition_root(points, ys, target, tol, root_tolerance, &mut |f| {
            self.evaluate_net_sensible(f)
        })
    }

    fn best_point(&self, points: &[f64], ys: &[f64]) -> Option<(f64, f64)> {
        let mut best: Option<(f64, f64)> = None;
        for index in 0..points.len() {
            let y = ys[index];
            if !y.is_finite() {
                continue;
            }
            if best.is_none_or(|(_, current)| y < current) {
                best = Some((points[index], y));
            }
        }
        best
    }
}

struct CycleSearchOutcome {
    root: Option<IdealCoolingSolution>,
    best_delivery_w: f64,
    max_sensible_w: f64,
}

#[derive(Clone, Copy)]
struct CycleSolveParams {
    stage: CoolingStage,
    stage_index: usize,
    startup: f64,
    capacity_ceiling: f64,
    economizer_full_w: f64,
    oa_fan_full_w: f64,
}

impl CoolingCore {
    fn solve_dynamic_cycle(
        &self,
        model: &DynamicDuctModel,
        params: CycleSolveParams,
        request_w: Option<f64>,
    ) -> Result<CycleSearchOutcome, HaresError> {
        let CycleSolveParams {
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        } = params;
        if stage.flow_m3_s <= 0.0 || stage.capacity_w <= 0.0 {
            return Ok(CycleSearchOutcome {
                root: None,
                best_delivery_w: 0.0,
                max_sensible_w: 0.0,
            });
        }
        let prepared = model.geometry.prepare_for_flow_m3_s(stage.flow_m3_s)?;
        let cycle_model = CoolingCycleModel::new(
            &self.hvac,
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        );
        let (mut breakpoints, breakpoint_count) = cycle_model.breakpoints();
        breakpoints[..breakpoint_count].sort_unstable_by(f64::total_cmp);
        let signed_request = request_w
            .filter(|&value| value.is_finite() && value > f64::EPSILON)
            .map_or(REACHABILITY_REQUEST_W, |value| -value);
        let outcome = prepared.invert_ideal(
            &model.conditions,
            &model.context,
            &cycle_model,
            signed_request,
            &breakpoints[..breakpoint_count],
        )?;
        let build_solution = |plr: f64, net_sensible_w: f64| -> IdealCoolingSolution {
            let t_pre = cycle_model.pre_startup_coil_capacity_w(plr);
            IdealCoolingSolution {
                speed_index: 0,
                speed_frac: 0.0,
                part_load_ratio: plr,
                total_before_startup_w: if startup > 0.0 { t_pre / startup } else { 0.0 },
                blower_full_on_w: stage.blower_fan_w,
                net_sensible_w,
            }
        };
        let mut root = None;
        let mut max_sensible_w = (-outcome.best_delivery_w).max(0.0);
        if request_w.is_some()
            && let Some(solution) = outcome.solution
        {
            let magnitude = -solution.forward.served_sensible_w;
            if magnitude > 0.0 {
                root = Some(build_solution(solution.part_load_ratio, magnitude));
                max_sensible_w = magnitude;
            }
        }
        Ok(CycleSearchOutcome {
            root,
            best_delivery_w: outcome.best_delivery_w,
            max_sensible_w,
        })
    }

    fn solve_cycle_net_cooling_candidate(
        &self,
        model: &DynamicDuctModel,
        params: CycleSolveParams,
    ) -> Result<Option<NetCoolingCandidate>, HaresError> {
        let CycleSolveParams {
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        } = params;
        if stage.flow_m3_s <= 0.0 || stage.capacity_w <= 0.0 {
            return Ok(None);
        }
        let prepared = model.geometry.prepare_for_flow_m3_s(stage.flow_m3_s)?;
        let cycle_model = CoolingCycleModel::new(
            &self.hvac,
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        );
        let (mut breakpoints, breakpoint_count) = cycle_model.breakpoints();
        breakpoints[..breakpoint_count].sort_unstable_by(f64::total_cmp);
        let mut critical = [0.0_f64; MAX_CRITICAL_POINTS];
        let plf_coefficients = self.hvac.resolved_plf_coefficients(stage_index);
        let (plf_min, plf_max) = self.hvac.resolved_plf_bounds(stage_index);
        let total_response = prepared.net_total_response(&model.conditions, &model.context)?;
        let (sensible_scale, latent_scale) = prepared.airstream_scales();
        let total_segment = |mid: f64| {
            let (sensible_plr, sensible_runtime) = cycle_model.sensible_segment(mid);
            let (latent_plr, latent_runtime) = cycle_model.latent_segment(mid);
            (
                sensible_scale * sensible_plr + latent_scale * latent_plr,
                sensible_scale * sensible_runtime + latent_scale * latent_runtime,
            )
        };
        let critical_count = plf_sensible_critical_points(
            &total_response,
            plf_coefficients,
            plf_min,
            plf_max,
            &breakpoints[..breakpoint_count],
            &total_segment,
            &mut critical,
        )?;
        let mut points = [0.0_f64; MAX_PARTITION_POINTS];
        points[0] = 0.0;
        points[1] = 1.0;
        let mut count = 2usize;
        for &point in breakpoints[..breakpoint_count]
            .iter()
            .chain(critical[..critical_count].iter())
        {
            if point.is_finite() && point > 0.0 && point < 1.0 && count < MAX_PARTITION_POINTS {
                points[count] = point;
                count += 1;
            }
        }
        let count = sort_and_dedup(&mut points[..count]);
        let mut constrained = [0.0_f64; MAX_CRITICAL_POINTS];
        let constrained_count = derivative_extrema(
            |plr| {
                cycle_model
                    .forward_at(&prepared, &model.conditions, &model.context, plr)
                    .map(|forward| cooling_binding_w(&forward))
            },
            &points[..count],
            &mut constrained,
        )?;
        let mut best: Option<NetCoolingCandidate> = None;
        {
            let mut consider = |plr: f64| -> Result<(), HaresError> {
                let forward =
                    cycle_model.forward_at(&prepared, &model.conditions, &model.context, plr)?;
                if dynamic_cooling_delivery_holds_off(
                    forward.served_sensible_w,
                    forward.served_latent_w,
                ) {
                    return Ok(());
                }
                let binding_w = cooling_binding_w(&forward);
                if best.is_none_or(|current| binding_w < current.binding_w) {
                    let t_pre = cycle_model.pre_startup_coil_capacity_w(plr);
                    best = Some(NetCoolingCandidate {
                        solution: IdealCoolingSolution {
                            speed_index: 0,
                            speed_frac: 0.0,
                            part_load_ratio: plr,
                            total_before_startup_w: if startup > 0.0 {
                                t_pre / startup
                            } else {
                                0.0
                            },
                            blower_full_on_w: stage.blower_fan_w,
                            net_sensible_w: (-forward.served_sensible_w).max(0.0),
                        },
                        binding_w,
                    });
                }
                Ok(())
            };
            for &plr in &points[..count] {
                consider(plr)?;
            }
            for &plr in &constrained[..constrained_count] {
                consider(plr)?;
            }
        }
        Ok(best)
    }

    fn solve_cycle_saturation_solution(
        &self,
        model: &DynamicDuctModel,
        params: CycleSolveParams,
        best_delivery_w: f64,
    ) -> Result<Option<IdealCoolingSolution>, HaresError> {
        let CycleSolveParams {
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        } = params;
        if best_delivery_w >= 0.0 {
            return Ok(None);
        }
        if stage.flow_m3_s <= 0.0 || stage.capacity_w <= 0.0 {
            return Ok(None);
        }
        let prepared = model.geometry.prepare_for_flow_m3_s(stage.flow_m3_s)?;
        let cycle_model = CoolingCycleModel::new(
            &self.hvac,
            stage,
            stage_index,
            startup,
            capacity_ceiling,
            economizer_full_w,
            oa_fan_full_w,
        );
        let (mut breakpoints, breakpoint_count) = cycle_model.breakpoints();
        breakpoints[..breakpoint_count].sort_unstable_by(f64::total_cmp);
        let outcome = prepared.invert_ideal(
            &model.conditions,
            &model.context,
            &cycle_model,
            best_delivery_w,
            &breakpoints[..breakpoint_count],
        )?;
        let Some(solution) = outcome.solution else {
            return Ok(None);
        };
        let magnitude = -solution.forward.served_sensible_w;
        if magnitude <= 0.0 {
            return Ok(None);
        }
        let t_pre = cycle_model.pre_startup_coil_capacity_w(solution.part_load_ratio);
        Ok(Some(IdealCoolingSolution {
            speed_index: 0,
            speed_frac: 0.0,
            part_load_ratio: solution.part_load_ratio,
            total_before_startup_w: if startup > 0.0 { t_pre / startup } else { 0.0 },
            blower_full_on_w: stage.blower_fan_w,
            net_sensible_w: magnitude,
        }))
    }
}

/// Inputs to the dynamic-ducted cooling inversion.
pub(super) struct DynamicCoolingInputs<'a> {
    pub eval: &'a IdealStageEvaluation,
    pub mode: IdealCoolingMode,
    /// Positive net sensible cooling demand; zero or non-positive selects
    /// the reachability preview.
    pub request_w: f64,
    pub startup_multiplier: f64,
    pub economizer_credit_w: f64,
    pub oa_fan_power_w: f64,
    pub max_capacity_fraction: f64,
}

/// Inputs to the dynamic-ducted net-cooling reachability search.
pub(super) struct DynamicReachabilityInputs<'a> {
    pub eval: &'a IdealStageEvaluation,
    pub mode: IdealCoolingMode,
    pub startup_multiplier: f64,
    pub economizer_credit_w: f64,
    pub oa_fan_power_w: f64,
    pub max_capacity_fraction: f64,
}

/// Find an admissible operating point whose served sensible and total enthalpy
/// delivery are both cooling under the live dynamic duct model.
///
/// Returns `None` when dynamic ducts are inactive, the inputs are invalid, or
/// no candidate operating point delivers net cooling. Static fallback is left
/// to the caller's existing sensible reachability path.
pub(super) fn find_dynamic_net_cooling_solution(
    core: &CoolingCore,
    env: &EnvironmentState,
    inputs: DynamicReachabilityInputs<'_>,
) -> Result<Option<IdealCoolingSolution>, HaresError> {
    let DynamicReachabilityInputs {
        eval,
        mode,
        startup_multiplier,
        economizer_credit_w,
        oa_fan_power_w,
        max_capacity_fraction,
    } = inputs;
    if !core.hvac.dynamic_ducts_active() {
        return Ok(None);
    }
    let DynamicDuctBase::Dynamic(model) = core.hvac.resolve_dynamic_duct_base(env)? else {
        return Ok(None);
    };
    let invalid_bounds = !(max_capacity_fraction.is_finite()
        && max_capacity_fraction >= 0.0
        && startup_multiplier.is_finite()
        && startup_multiplier >= 0.0
        && economizer_credit_w.is_finite()
        && oa_fan_power_w.is_finite());
    if eval.count == 0 || invalid_bounds {
        return Ok(None);
    }
    let stage0 = stage_at(eval, 0);
    let cap_pre_startup = eval.max_capacity_w * max_capacity_fraction;
    let multi = matches!(
        mode,
        IdealCoolingMode::VariableSpeed | IdealCoolingMode::Discrete
    ) && eval.count > 1;
    let cycle_ceiling = if multi {
        startup_multiplier * cap_pre_startup
    } else {
        stage0.capacity_w * max_capacity_fraction
    };
    let cycle_params = CycleSolveParams {
        stage: stage0,
        stage_index: 0,
        startup: startup_multiplier,
        capacity_ceiling: cycle_ceiling,
        economizer_full_w: economizer_credit_w,
        oa_fan_full_w: oa_fan_power_w,
    };
    let mut best = core.solve_cycle_net_cooling_candidate(&model, cycle_params)?;
    if !multi {
        return Ok(best.map(|candidate| candidate.solution));
    }
    let blend = match mode {
        IdealCoolingMode::VariableSpeed => BracketBlend::IntensiveShr,
        IdealCoolingMode::Discrete => BracketBlend::CapacityWeightedShr,
        IdealCoolingMode::SingleSpeed => unreachable!(),
    };
    let forced_unity_plf = mode == IdealCoolingMode::Discrete;
    for lo in 0..eval.count - 1 {
        let evaluator = BracketEvaluator {
            hvac: &core.hvac,
            model,
            eval,
            lo,
            blend,
            startup: startup_multiplier,
            cap_pre_startup,
            economizer_full_w: economizer_credit_w,
            oa_fan_full_w: oa_fan_power_w,
            forced_unity_plf,
        };
        if let Some(candidate) = evaluator.net_cooling_candidate()?
            && best.is_none_or(|current| candidate.binding_w < current.binding_w)
        {
            best = Some(candidate);
        }
    }
    Ok(best.map(|candidate| candidate.solution))
}

/// Solve a dynamic-ducted cooling request against the live duct model.
///
/// Returns `None` when dynamic ducts are not active.
pub(super) fn evaluate_dynamic_ideal_cooling(
    core: &CoolingCore,
    env: &EnvironmentState,
    inputs: DynamicCoolingInputs<'_>,
) -> Result<Option<DynamicCoolingEvaluation>, HaresError> {
    let DynamicCoolingInputs {
        eval,
        mode,
        request_w,
        startup_multiplier,
        economizer_credit_w,
        oa_fan_power_w,
        max_capacity_fraction,
    } = inputs;
    if !core.hvac.dynamic_ducts_active() {
        return Ok(None);
    }
    let request = (request_w.is_finite() && request_w > f64::EPSILON).then_some(request_w);
    let base = core.hvac.resolve_dynamic_duct_base(env)?;
    match base {
        DynamicDuctBase::StaticFallback {
            served_fraction,
            duct_loss_fraction,
        } => {
            let pre_dse_request = if request.is_some() && served_fraction > 0.0 {
                request_w / served_fraction
            } else {
                0.0
            };
            let mut outcome = solve_ideal_cooling(&IdealCoolingInputs {
                stages: &eval.stages[..eval.count],
                mode,
                request_w: pre_dse_request,
                startup_multiplier,
                economizer_credit_w,
                oa_fan_power_w,
                max_capacity_fraction,
            });
            if let Some(solution) = outcome.solution.as_mut() {
                solution.net_sensible_w *= served_fraction;
            }
            outcome.max_net_sensible_w *= served_fraction;
            Ok(Some(DynamicCoolingEvaluation {
                outcome,
                fallback: Some(StaticDuctFallback {
                    served_fraction,
                    duct_loss_fraction,
                }),
            }))
        }
        DynamicDuctBase::Dynamic(model) => {
            let bounds = !(max_capacity_fraction.is_finite()
                && max_capacity_fraction >= 0.0
                && startup_multiplier.is_finite()
                && startup_multiplier >= 0.0
                && economizer_credit_w.is_finite()
                && oa_fan_power_w.is_finite());
            if eval.count == 0 || bounds {
                return Ok(Some(DynamicCoolingEvaluation {
                    outcome: IdealCoolingOutcome {
                        solution: None,
                        max_net_sensible_w: 0.0,
                    },
                    fallback: None,
                }));
            }
            let stage0 = stage_at(eval, 0);
            let ladder_max_capacity_w = eval.max_capacity_w;
            let cap_pre_startup = ladder_max_capacity_w * max_capacity_fraction;
            let multi = matches!(
                mode,
                IdealCoolingMode::VariableSpeed | IdealCoolingMode::Discrete
            ) && eval.count > 1;
            let cycle_ceiling = if multi {
                startup_multiplier * cap_pre_startup
            } else {
                stage0.capacity_w * max_capacity_fraction
            };
            let cycle_params = CycleSolveParams {
                stage: stage0,
                stage_index: 0,
                startup: startup_multiplier,
                capacity_ceiling: cycle_ceiling,
                economizer_full_w: economizer_credit_w,
                oa_fan_full_w: oa_fan_power_w,
            };
            let cycle = core.solve_dynamic_cycle(&model, cycle_params, request)?;
            if let Some(solution) = cycle.root {
                return Ok(Some(DynamicCoolingEvaluation {
                    outcome: IdealCoolingOutcome {
                        solution: Some(solution),
                        max_net_sensible_w: solution.net_sensible_w.max(0.0),
                    },
                    fallback: None,
                }));
            }
            let single_speed_outcome = |cycle: CycleSearchOutcome,
                                        core: &CoolingCore|
             -> Result<IdealCoolingOutcome, HaresError> {
                if request.is_some() {
                    let sat = core.solve_cycle_saturation_solution(
                        &model,
                        cycle_params,
                        cycle.best_delivery_w,
                    )?;
                    Ok(IdealCoolingOutcome {
                        solution: sat,
                        max_net_sensible_w: cycle.max_sensible_w,
                    })
                } else {
                    Ok(IdealCoolingOutcome {
                        solution: None,
                        max_net_sensible_w: cycle.max_sensible_w,
                    })
                }
            };
            if !multi {
                return Ok(Some(DynamicCoolingEvaluation {
                    outcome: single_speed_outcome(cycle, core)?,
                    fallback: None,
                }));
            }
            let blend = match mode {
                IdealCoolingMode::VariableSpeed => BracketBlend::IntensiveShr,
                IdealCoolingMode::Discrete => BracketBlend::CapacityWeightedShr,
                IdealCoolingMode::SingleSpeed => unreachable!(),
            };
            let forced_unity_plf = mode == IdealCoolingMode::Discrete;
            if request.is_none() {
                let mut max_sensible_w = cycle.max_sensible_w;
                for lo in 0..eval.count - 1 {
                    let evaluator = BracketEvaluator {
                        hvac: &core.hvac,
                        model,
                        eval,
                        lo,
                        blend,
                        startup: startup_multiplier,
                        cap_pre_startup,
                        economizer_full_w: economizer_credit_w,
                        oa_fan_full_w: oa_fan_power_w,
                        forced_unity_plf,
                    };
                    let bracket = evaluator.search(None)?;
                    if bracket.max_sensible_w > max_sensible_w {
                        max_sensible_w = bracket.max_sensible_w;
                    }
                }
                return Ok(Some(DynamicCoolingEvaluation {
                    outcome: IdealCoolingOutcome {
                        solution: None,
                        max_net_sensible_w: max_sensible_w.max(0.0),
                    },
                    fallback: None,
                }));
            }
            let mut best_solution: Option<IdealCoolingSolution> = None;
            let mut best_max_sensible_w = cycle.max_sensible_w;
            let cycle_best_delivery_w = cycle.best_delivery_w;
            for lo in 0..eval.count - 1 {
                let evaluator = BracketEvaluator {
                    hvac: &core.hvac,
                    model,
                    eval,
                    lo,
                    blend,
                    startup: startup_multiplier,
                    cap_pre_startup,
                    economizer_full_w: economizer_credit_w,
                    oa_fan_full_w: oa_fan_power_w,
                    forced_unity_plf,
                };
                let bracket = evaluator.search(request)?;
                if let Some(solution) = bracket.root {
                    return Ok(Some(DynamicCoolingEvaluation {
                        outcome: IdealCoolingOutcome {
                            solution: Some(solution),
                            max_net_sensible_w: solution.net_sensible_w.max(0.0),
                        },
                        fallback: None,
                    }));
                }
                if bracket.max_sensible_w > best_max_sensible_w
                    && let Some(solution) = bracket.best_solution
                {
                    best_max_sensible_w = bracket.max_sensible_w;
                    best_solution = Some(solution);
                }
            }
            if best_solution.is_none() && best_max_sensible_w > 0.0 {
                best_solution = core.solve_cycle_saturation_solution(
                    &model,
                    cycle_params,
                    cycle_best_delivery_w,
                )?;
            }
            let solution = best_solution;
            Ok(Some(DynamicCoolingEvaluation {
                outcome: IdealCoolingOutcome {
                    max_net_sensible_w: best_max_sensible_w
                        .max(solution.as_ref().map_or(0.0, |s| s.net_sensible_w)),
                    solution,
                },
                fallback: None,
            }))
        }
    }
}
