//! Zero-allocation coupled duct forward and ideal-mode inverse physics.
//!
//! The model couples a supply/return duct pair, the upstream return plenum,
//! the served zone, an unconditioned duct zone, and the outdoor makeup and
//! envelope infiltration flows driven by mechanical and duct imbalance. All
//! evaluation is deterministic (`libm` transcendentals only), uses stack
//! storage, and fails closed with typed errors on invalid geometry, missing
//! airflow context, or non-finite inputs.

use hares_types::HaresError;

use crate::biquadratic::quadratic;
use crate::constants::{CP_DRY_AIR_J_KG_K, LATENT_HEAT_VAPORISATION_0C_J_KG};

/// Maximum number of caller breakpoints accepted by the general inverse.
const MAX_CALLER_BREAKPOINTS: usize = 30;
/// Maximum model-reported sensible response critical points.
const MAX_MODEL_CRITICAL_POINTS: usize = 16;
/// Caller breakpoints, both endpoints, the mechanical crossover, and model
/// critical points.
const MAX_PARTITION_POINTS: usize = MAX_CALLER_BREAKPOINTS + 3 + MAX_MODEL_CRITICAL_POINTS;
/// Maximum bisection iterations for a bracketed scalar root.
const MAX_BISECTION_ITERATIONS: usize = 80;

/// Direction classification of the dwelling's mechanical ventilation system.
///
/// `Unknown` marks a raw-parameter configuration whose supply/exhaust
/// direction cannot be established. The dynamic duct model fails closed on
/// `Unknown` because the mechanical imbalance equation needs a directional
/// baseline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MechanicalVentilationDirection {
    /// Balanced supply and exhaust flows.
    Balanced,
    /// Supply-only mechanical ventilation.
    Supply,
    /// Exhaust-only mechanical ventilation.
    Exhaust,
    /// Direction not established from configuration.
    #[default]
    Unknown,
}

/// Live per-step airflow context captured by the thermal solver and pushed
/// to ducted HVAC equipment before evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DuctStepContext {
    /// Fan-off envelope infiltration flow from the thermal solver (m^3/s).
    pub raw_infiltration_m3_s: f64,
    /// Baseline mechanical supply flow (m^3/s).
    pub mechanical_supply_m3_s: f64,
    /// Baseline mechanical exhaust flow (m^3/s).
    pub mechanical_exhaust_m3_s: f64,
    /// Direction classification of the mechanical ventilation system.
    pub mechanical_direction: MechanicalVentilationDirection,
}

impl DuctStepContext {
    /// Whether the context carries a known mechanical-flow direction.
    ///
    /// This only checks the configuration sentinel; numerical range checks
    /// belong to the forward and inverse model entry points, which validate
    /// the finite, non-negative flow values they consume.
    #[must_use]
    pub const fn has_known_direction(&self) -> bool {
        !matches!(
            self.mechanical_direction,
            MechanicalVentilationDirection::Unknown
        )
    }
}

/// Geometry and leakage definition of one full-on ducted airstream stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctStage {
    /// Full-on dry-air mass flow through the stage (kg/s).
    pub mass_flow_kg_s: f64,
    /// Supply duct conductance `UA_s` (W/K).
    pub supply_ua_w_k: f64,
    /// Return duct conductance `UA_r` (W/K).
    pub return_ua_w_k: f64,
    /// Supply leakage fraction `f_s` in `[0, 1)`.
    pub supply_leakage_frac: f64,
    /// Return leakage fraction `f_r` in `[0, 1)`.
    pub return_leakage_frac: f64,
    /// Full-on direct interzone mixing mass flow between the served and
    /// unvented duct zones (kg/s). Zero for vented or conditioned duct zones.
    pub interzone_mixing_kg_s: f64,
}

/// Live thermal and moisture state for the served zone, duct zone, and
/// outdoors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctConditions {
    /// Served conditioned-zone dry-bulb temperature (C).
    pub zone_temp_c: f64,
    /// Served conditioned-zone humidity ratio (kg/kg dry air).
    pub zone_humidity_ratio: f64,
    /// Unconditioned duct-zone dry-bulb temperature (C).
    pub duct_zone_temp_c: f64,
    /// Unconditioned duct-zone humidity ratio (kg/kg dry air).
    pub duct_zone_humidity_ratio: f64,
    /// Outdoor dry-bulb temperature (C).
    pub outdoor_temp_c: f64,
    /// Outdoor humidity ratio (kg/kg dry air).
    pub outdoor_humidity_ratio: f64,
    /// Outdoor moist-air density (kg dry air / m^3).
    pub outdoor_air_density_kg_m3: f64,
}

/// One timestep operating point of a ducted airstream stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctOperation {
    /// Part-load ratio in `[0, 1]`.
    pub part_load_ratio: f64,
    /// Fan runtime fraction `r = clamp(plr / plf(plr), 0, 1)`.
    pub runtime_fraction: f64,
    /// Average airstream sensible heat over the step from the coil, blower,
    /// in-series emergency resistance, and defrost terms (W). Signed:
    /// positive heating, negative cooling.
    pub airstream_sensible_w: f64,
    /// Average airstream latent heat over the step (W). Signed.
    pub airstream_latent_w: f64,
    /// Full-on signed sensible heat of the airstream at this stage (W).
    /// Used by the on-cycle return-plenum and duct-zone equations.
    pub on_cycle_sensible_w: f64,
}

/// Scalar composition of duct conduction, interzone mixing, and imbalance
/// infiltration with a model's part-load curves.
///
/// The general inverse supplies this composition to
/// [`DuctAirstreamModel::sensible_critical_points`] so the model can report
/// every part-load ratio where the served sensible response changes
/// monotonic direction without resorting to grid sampling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctSensibleResponse {
    /// Weight multiplying the model's average sensible airstream heat
    /// (`B_s - f_s`).
    pub airstream_scale: f64,
    /// Weight multiplying the runtime fraction from duct conduction and
    /// direct interzone mixing (W).
    pub runtime_coefficient: f64,
    /// Weight multiplying imbalance infiltration displacement
    /// `delta_q(runtime)` (W per m^3/s).
    pub infiltration_coefficient: f64,
    /// Fan-off envelope infiltration flow (m^3/s).
    pub raw_infiltration_m3_s: f64,
    /// Baseline mechanical supply flow (m^3/s).
    pub baseline_supply_m3_s: f64,
    /// Baseline mechanical exhaust flow (m^3/s).
    pub baseline_exhaust_m3_s: f64,
    /// Full-runtime duct imbalance flow magnitude (m^3/s).
    pub duct_imbalance_m3_s: f64,
    /// Whether duct imbalance adds to mechanical supply; `false` adds to
    /// mechanical exhaust.
    pub duct_imbalance_adds_to_supply: bool,
}

impl DuctSensibleResponse {
    /// Envelope infiltration flow displaced at runtime fraction
    /// `runtime_fraction`.
    #[must_use]
    pub fn delta_q(&self, runtime_fraction: f64) -> f64 {
        let x = runtime_fraction * self.duct_imbalance_m3_s;
        let (supply, exhaust) = if self.duct_imbalance_adds_to_supply {
            (self.baseline_supply_m3_s + x, self.baseline_exhaust_m3_s)
        } else {
            (self.baseline_supply_m3_s, self.baseline_exhaust_m3_s + x)
        };
        let baseline_max = self.baseline_supply_m3_s.max(self.baseline_exhaust_m3_s);
        let baseline_imbalance = (self.baseline_supply_m3_s - self.baseline_exhaust_m3_s).abs();
        let combined_max = supply.max(exhaust);
        let combined_imbalance = (supply - exhaust).abs();
        let term_combined = infiltration_term(self.raw_infiltration_m3_s, combined_imbalance);
        let term_baseline = infiltration_term(self.raw_infiltration_m3_s, baseline_imbalance);
        (combined_max - baseline_max) + term_combined - term_baseline
    }
}

/// Committed sensible, latent, and moisture results of the duct model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctForwardResult {
    /// Signed sensible heat delivered to the served zone by the airstream:
    /// `k * G_s(plr) + r * C_conduction` (W).
    pub airstream_sensible_w: f64,
    /// Signed sensible load on the served zone from duct-driven envelope
    /// infiltration (W).
    pub infiltration_sensible_w: f64,
    /// Signed sensible interzone mixing contribution to the served zone (W).
    pub mixing_sensible_w: f64,
    /// Net signed sensible heat delivered to the served zone (W).
    pub served_sensible_w: f64,
    /// Net signed latent heat delivered to the served zone (W).
    pub served_latent_w: f64,
    /// Runtime-weighted duct-zone sensible gain from ducts and return
    /// plenum, before outdoor makeup and interzone mixing (W).
    pub duct_zone_duct_sensible_w: f64,
    /// Signed sensible heat deposited into the duct zone from outdoor makeup
    /// when the duct zone is depressurized (W).
    pub duct_zone_outdoor_makeup_sensible_w: f64,
    /// Signed moisture deposited into the duct zone from outdoor makeup
    /// when the duct zone is depressurized (kg/s).
    pub duct_zone_outdoor_makeup_moisture_kg_s: f64,
    /// Net signed sensible gain deposited into the duct zone (W).
    pub duct_zone_sensible_w: f64,
    /// Net signed latent gain deposited into the duct zone (W).
    pub duct_zone_latent_w: f64,
    /// Envelope infiltration volume flow induced by mechanical and duct
    /// imbalance (m^3/s).
    pub duct_infiltration_m3_s: f64,
    /// Outdoor makeup volume flow into a depressurized duct zone (m^3/s).
    /// Zero when the duct zone is pressurized.
    pub duct_zone_outdoor_makeup_m3_s: f64,
    /// Latent heat equivalent of the served-zone infiltration moisture (W).
    pub infiltration_latent_w: f64,
}

/// Stage geometry prepared for repeated evaluation.
///
/// Preparation validates the stage and evaluates the two duct effectiveness
/// exponentials (`B_s` and `B_r`) exactly once, so inverse iterations and
/// multi-point queries never recompute them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreparedDuctStage {
    stage: DuctStage,
    b_s: f64,
    b_r: f64,
    k: f64,
}

impl DuctStage {
    /// Validate the stage and precompute its bypass factors.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] when any field is non-finite, the
    /// mass flow is non-positive, a conductance or mixing flow is negative,
    /// a leakage fraction falls outside `[0, 1)`, or `k = B_s - f_s` is not
    /// strictly positive.
    pub fn prepare(&self) -> Result<PreparedDuctStage, HaresError> {
        validate_stage(self)?;
        let cp_flow = self.mass_flow_kg_s * CP_DRY_AIR_J_KG_K;
        let b_s = libm::exp(-self.supply_ua_w_k / cp_flow);
        let b_r = libm::exp(-self.return_ua_w_k / cp_flow);
        let k = b_s - self.supply_leakage_frac;
        if !k.is_finite() || k <= 0.0 {
            return Err(HaresError::Physics(format!(
                "duct stage invalid: k = B_s - f_s must be positive, got B_s={b_s}, f_s={}, k={k}",
                self.supply_leakage_frac
            )));
        }
        Ok(PreparedDuctStage {
            stage: *self,
            b_s,
            b_r,
            k,
        })
    }
}

/// Airstream heat model for one ducted stage, consumed by the inverse solvers.
pub trait DuctAirstreamModel {
    /// Full-on on-cycle sensible airstream heat (W).
    fn on_cycle_sensible_w(&self) -> f64;

    /// Average sensible airstream heat (W) over the step at part-load ratio
    /// `plr`.
    fn average_sensible_w(&self, plr: f64) -> f64;

    /// Average latent airstream heat (W) over the step at part-load ratio
    /// `plr`.
    fn average_latent_w(&self, plr: f64) -> f64;

    /// Fan runtime fraction in `[0, 1]` at part-load ratio `plr`.
    ///
    /// Implementations must return a finite value in `[0, 1]` that is
    /// non-decreasing in `plr`; the inverse solver relies on monotonicity to
    /// locate the mechanical-imbalance crossover.
    fn runtime_fraction(&self, plr: f64) -> f64;

    /// Report every interior part-load ratio `(0, 1)` where the served
    /// sensible response is non-smooth or changes monotonic direction for
    /// the supplied stage response composition.
    ///
    /// The inverse solver partitions `[0, 1]` at these points together with
    /// the caller breakpoints and mechanical-imbalance crossover, then
    /// residual-certifies roots through the exact forward model. Implementations
    /// must report all extrema of the composed response without grid
    /// sampling; cycling models with a clamped linear or quadratic PLF and
    /// piecewise-affine airstream heat can call
    /// [`plf_sensible_critical_points`], and the unity linear-PLF form can
    /// call [`linear_plf_sensible_critical_points`].
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] when the supplied output slice cannot
    /// hold the model's critical points.
    fn sensible_critical_points(
        &self,
        response: &DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, HaresError>;

    /// Return the full-on sensible heat when this model is linear in runtime
    /// with unity PLF (`average_sensible_w(plr) == plr * Q_on` and
    /// `runtime_fraction(plr) == plr`), enabling the closed-form quadratic
    /// fast path. Defaults to `None`.
    fn linear_unity_cycle_sensible_w(&self) -> Option<f64> {
        None
    }
}

/// Linear cycling model with unity PLF.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearAirstreamModel {
    /// Full-on sensible airstream heat (W).
    pub full_on_sensible_w: f64,
    /// Full-on latent airstream heat (W).
    pub full_on_latent_w: f64,
}

impl DuctAirstreamModel for LinearAirstreamModel {
    fn on_cycle_sensible_w(&self) -> f64 {
        self.full_on_sensible_w
    }

    fn average_sensible_w(&self, plr: f64) -> f64 {
        plr * self.full_on_sensible_w
    }

    fn average_latent_w(&self, plr: f64) -> f64 {
        plr * self.full_on_latent_w
    }

    fn runtime_fraction(&self, plr: f64) -> f64 {
        plr
    }

    fn sensible_critical_points(
        &self,
        response: &DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, HaresError> {
        linear_plf_sensible_critical_points(response, self.full_on_sensible_w, 0.0, 1.0, 1.0, out)
    }

    fn linear_unity_cycle_sensible_w(&self) -> Option<f64> {
        Some(self.full_on_sensible_w)
    }
}

/// Committing operating point selected by the ideal-mode inverse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctInverseSolution {
    /// Selected part-load ratio in `[0, 1]`.
    pub part_load_ratio: f64,
    /// Fan runtime fraction at the selected point.
    pub runtime_fraction: f64,
    /// Forward result at the selected operating point.
    pub forward: DuctForwardResult,
}

/// Result of the unified ideal-mode duct inverse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctInverseOutcome {
    /// Selected solution matching the request, when an admissible root exists.
    pub solution: Option<DuctInverseSolution>,
    /// Delivery closest to the request sign reachable on the admissible range.
    pub best_delivery_w: f64,
    /// Runtime fraction of the concave stationary peak in `(0, 1)`, when the
    /// balanced linear response has one.
    pub concave_peak_runtime_fraction: Option<f64>,
    /// Delivery at the concave stationary peak, when one exists.
    pub concave_peak_delivery_w: Option<f64>,
}

/// Result of the cold-snap affine emergency-resistance backup inversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DuctErBackupOutcome {
    /// Supplemental emergency-resistance airstream sensible heat (W).
    pub er_sensible_w: f64,
    /// Committing forward result at the full-on heat pump point plus
    /// `er_sensible_w`.
    pub forward: DuctForwardResult,
    /// True when even full emergency resistance leaves net served delivery at
    /// or below zero, so the step must hold off delivery.
    pub held_off: bool,
}

impl PreparedDuctStage {
    /// Evaluate the coupled forward duct model at one operating point.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] for missing or invalid context, invalid
    /// operation fields, or non-finite conditions.
    pub fn forward(
        &self,
        conditions: &DuctConditions,
        context: Option<&DuctStepContext>,
        operation: &DuctOperation,
    ) -> Result<DuctForwardResult, HaresError> {
        validate_conditions(conditions)?;
        let context = validate_context(context)?;
        validate_part_load(operation.part_load_ratio)?;
        validate_runtime_fraction(operation.runtime_fraction)?;
        validate_finite("airstream_sensible_w", operation.airstream_sensible_w)?;
        validate_finite("airstream_latent_w", operation.airstream_latent_w)?;
        validate_finite("on_cycle_sensible_w", operation.on_cycle_sensible_w)?;
        let coefficients = self.coefficients(conditions, operation.on_cycle_sensible_w)?;
        Ok(self.forward_with_coefficients(conditions, context, operation, &coefficients))
    }

    /// Build the served sensible-plus-latent enthalpy response for a cycling
    /// model whose airstream total is supplied directly in watts.
    ///
    /// The returned response has unit airstream scale; the runtime and
    /// infiltration coefficients compose duct conduction, interzone mixing,
    /// and duct-imbalance outdoor infiltration sensible and latent enthalpy.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] for invalid conditions or context.
    pub fn net_total_response(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
    ) -> Result<DuctSensibleResponse, HaresError> {
        validate_conditions(conditions)?;
        let context = validate_context(Some(context))?;
        let coefficients = self.coefficients(conditions, 0.0)?;
        let cp = CP_DRY_AIR_J_KG_K;
        let latent_heat = LATENT_HEAT_VAPORISATION_0C_J_KG;
        let stage = &self.stage;
        let delta = conditions.duct_zone_temp_c - conditions.zone_temp_c;
        let mixing_total_w_per_runtime = stage.interzone_mixing_kg_s
            * (cp * delta
                + latent_heat
                    * (conditions.duct_zone_humidity_ratio - conditions.zone_humidity_ratio));
        let infiltration_total_w_per_m3_s = conditions.outdoor_air_density_kg_m3
            * (cp * (conditions.outdoor_temp_c - conditions.zone_temp_c)
                + latent_heat
                    * (conditions.outdoor_humidity_ratio - conditions.zone_humidity_ratio));
        Ok(DuctSensibleResponse {
            airstream_scale: 1.0,
            runtime_coefficient: coefficients.conduction_w + mixing_total_w_per_runtime,
            infiltration_coefficient: infiltration_total_w_per_m3_s,
            raw_infiltration_m3_s: context.raw_infiltration_m3_s,
            baseline_supply_m3_s: context.mechanical_supply_m3_s,
            baseline_exhaust_m3_s: context.mechanical_exhaust_m3_s,
            duct_imbalance_m3_s: (stage.supply_leakage_frac - stage.return_leakage_frac).abs()
                * stage.mass_flow_kg_s
                / conditions.outdoor_air_density_kg_m3,
            duct_imbalance_adds_to_supply: stage.return_leakage_frac > stage.supply_leakage_frac,
        })
    }

    /// Scale a model's full-on sensible and latent airstream heat to the
    /// served-zone airstream.
    #[must_use]
    pub fn airstream_scales(&self) -> (f64, f64) {
        (self.k, 1.0 - self.stage.supply_leakage_frac)
    }

    /// Solve the ideal-mode duct inverse for a signed served-zone net sensible
    /// request.
    ///
    /// Uses the exact closed-form quadratic response when the model is linear
    /// with unity PLF and the baseline mechanical ventilation is balanced;
    /// otherwise partitions `plr` at the caller breakpoints, the
    /// mechanical-imbalance crossover, and the model's analytically reported
    /// sensible critical points, then runs a residual-certified bracketed
    /// solve calling the same committing forward model. Callers may supply up
    /// to 30 additional response breakpoints in `(0, 1)`; fixed-stage cycling
    /// models report their own PLF clamp, runtime-saturation, capacity-cap,
    /// and mechanical-crossover boundaries through
    /// [`DuctAirstreamModel::sensible_critical_points`].
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] for invalid geometry, conditions,
    /// context, request, breakpoints, or model output.
    pub fn invert_ideal<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        request_sensible_w: f64,
        breakpoints: &[f64],
    ) -> Result<DuctInverseOutcome, HaresError> {
        validate_conditions(conditions)?;
        let context = validate_context(Some(context))?;
        validate_finite("request_sensible_w", request_sensible_w)?;
        validate_breakpoints(breakpoints)?;

        let q_on = model.on_cycle_sensible_w();
        validate_finite("on_cycle_sensible_w", q_on)?;
        let balanced_mechanical = context.mechanical_supply_m3_s == context.mechanical_exhaust_m3_s;
        if balanced_mechanical
            && let Some(linear_q_on) = model.linear_unity_cycle_sensible_w()
            && linear_q_on == q_on
        {
            return self.invert_balanced_linear(
                conditions,
                context,
                model,
                q_on,
                request_sensible_w,
            );
        }

        self.invert_general(
            conditions,
            context,
            model,
            q_on,
            request_sensible_w,
            breakpoints,
        )
    }

    /// Compute the cold-snap negative-delivery-safe affine emergency-resistance
    /// backup demand at full-on heat-pump operation.
    ///
    /// The returned resistance heat is clamped to `[0, er_capacity_w]`. When
    /// even `er_capacity_w` leaves net served sensible delivery at or below
    /// zero, the outcome holds off with `held_off = true` and zero resistance
    /// heat.
    ///
    /// # Errors
    ///
    /// Returns [`HaresError::Physics`] for invalid geometry, conditions,
    /// context, request, resistance capacity, or model output.
    pub fn invert_affine_er<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        request_sensible_w: f64,
        er_capacity_w: f64,
    ) -> Result<DuctErBackupOutcome, HaresError> {
        validate_conditions(conditions)?;
        let context = validate_context(Some(context))?;
        validate_finite("request_sensible_w", request_sensible_w)?;
        validate_finite("er_capacity_w", er_capacity_w)?;
        if er_capacity_w < 0.0 {
            return Err(HaresError::Physics(format!(
                "er_capacity_w must be non-negative, got {er_capacity_w}"
            )));
        }
        let hp_on_cycle_sensible_w = model.on_cycle_sensible_w();
        validate_finite("on_cycle_sensible_w", hp_on_cycle_sensible_w)?;
        let hp_full_sensible_w = model.average_sensible_w(1.0);
        let hp_full_latent_w = model.average_latent_w(1.0);
        validate_finite("average_sensible_w(1.0)", hp_full_sensible_w)?;
        validate_finite("average_latent_w(1.0)", hp_full_latent_w)?;

        let coefficients = self.coefficients(conditions, hp_on_cycle_sensible_w)?;
        let runtime_fraction = model.runtime_fraction(1.0);
        validate_runtime_fraction(runtime_fraction)?;
        let base_operation = DuctOperation {
            part_load_ratio: 1.0,
            runtime_fraction,
            airstream_sensible_w: hp_full_sensible_w,
            airstream_latent_w: hp_full_latent_w,
            on_cycle_sensible_w: hp_on_cycle_sensible_w,
        };
        let base_forward =
            self.forward_with_coefficients(conditions, context, &base_operation, &coefficients);

        let raw_request_w = (request_sensible_w - base_forward.served_sensible_w) / self.k;
        let er_sensible_w = raw_request_w.clamp(0.0, er_capacity_w);

        let with_er = self.forward_with_er(conditions, context, &base_operation, er_sensible_w)?;
        let held_off = request_sensible_w > 0.0 && {
            let at_capacity =
                self.forward_with_er(conditions, context, &base_operation, er_capacity_w)?;
            at_capacity.served_sensible_w <= 0.0
        };
        if held_off {
            return Ok(DuctErBackupOutcome {
                er_sensible_w: 0.0,
                forward: base_forward,
                held_off: true,
            });
        }
        Ok(DuctErBackupOutcome {
            er_sensible_w,
            forward: with_er,
            held_off: false,
        })
    }

    fn forward_with_er(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        base_operation: &DuctOperation,
        er_sensible_w: f64,
    ) -> Result<DuctForwardResult, HaresError> {
        let airstream_sensible_w = base_operation.airstream_sensible_w + er_sensible_w;
        let on_cycle_sensible_w = base_operation.on_cycle_sensible_w + er_sensible_w;
        validate_finite("airstream_sensible_w", airstream_sensible_w)?;
        validate_finite("on_cycle_sensible_w", on_cycle_sensible_w)?;
        let coefficients = self.coefficients(conditions, on_cycle_sensible_w)?;
        let operation = DuctOperation {
            airstream_sensible_w,
            on_cycle_sensible_w,
            ..*base_operation
        };
        Ok(self.forward_with_coefficients(conditions, context, &operation, &coefficients))
    }

    fn coefficients(
        &self,
        conditions: &DuctConditions,
        on_cycle_sensible_w: f64,
    ) -> Result<StageCoefficients, HaresError> {
        validate_finite("on_cycle_sensible_w", on_cycle_sensible_w)?;
        let cp = CP_DRY_AIR_J_KG_K;
        let cp_flow = self.stage.mass_flow_kg_s * cp;
        let delta = conditions.duct_zone_temp_c - conditions.zone_temp_c;
        let return_factor = (1.0 - self.b_r) + self.stage.return_leakage_frac;
        let delta_return_plenum = return_factor * delta;
        let supply_air_temp =
            conditions.zone_temp_c + delta_return_plenum + on_cycle_sensible_w / cp_flow;
        let conduction = cp_flow * ((1.0 - self.b_s) + self.k * return_factor) * delta;
        let duct_zone_on = (1.0 - self.b_s + self.stage.supply_leakage_frac)
            * cp_flow
            * (supply_air_temp - conditions.duct_zone_temp_c)
            + (1.0 - self.b_r) * cp_flow * (conditions.zone_temp_c - conditions.duct_zone_temp_c);
        Ok(StageCoefficients {
            delta,
            conduction_w: conduction,
            duct_zone_on_w: duct_zone_on,
        })
    }

    fn sensible_response(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        coefficients: &StageCoefficients,
    ) -> DuctSensibleResponse {
        let cp = CP_DRY_AIR_J_KG_K;
        let stage = &self.stage;
        let rho_out = conditions.outdoor_air_density_kg_m3;
        let runtime_coefficient =
            coefficients.conduction_w + stage.interzone_mixing_kg_s * cp * coefficients.delta;
        DuctSensibleResponse {
            airstream_scale: self.k,
            runtime_coefficient,
            infiltration_coefficient: rho_out
                * cp
                * (conditions.outdoor_temp_c - conditions.zone_temp_c),
            raw_infiltration_m3_s: context.raw_infiltration_m3_s,
            baseline_supply_m3_s: context.mechanical_supply_m3_s,
            baseline_exhaust_m3_s: context.mechanical_exhaust_m3_s,
            duct_imbalance_m3_s: (stage.supply_leakage_frac - stage.return_leakage_frac).abs()
                * stage.mass_flow_kg_s
                / rho_out,
            duct_imbalance_adds_to_supply: stage.return_leakage_frac > stage.supply_leakage_frac,
        }
    }

    fn forward_with_coefficients(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        operation: &DuctOperation,
        coefficients: &StageCoefficients,
    ) -> DuctForwardResult {
        let cp = CP_DRY_AIR_J_KG_K;
        let latent_heat = LATENT_HEAT_VAPORISATION_0C_J_KG;
        let stage = &self.stage;
        let mass_flow = stage.mass_flow_kg_s;
        let f_s = stage.supply_leakage_frac;
        let f_r = stage.return_leakage_frac;
        let runtime = operation.runtime_fraction;
        let delta = coefficients.delta;

        let airstream_sensible_w =
            self.k * operation.airstream_sensible_w + runtime * coefficients.conduction_w;
        let airstream_latent_w = (1.0 - f_s) * operation.airstream_latent_w;
        let duct_zone_duct_sensible_w = runtime * coefficients.duct_zone_on_w;
        let duct_zone_duct_latent_w = f_s
            * (operation.airstream_latent_w
                + runtime
                    * mass_flow
                    * latent_heat
                    * (conditions.zone_humidity_ratio - conditions.duct_zone_humidity_ratio));

        let rho_out = conditions.outdoor_air_density_kg_m3;
        let response = self.sensible_response(conditions, context, coefficients);
        let duct_imbalance_flow = runtime * response.duct_imbalance_m3_s;
        let delta_q = response.delta_q(runtime);
        let infiltration_sensible_w =
            rho_out * delta_q * cp * (conditions.outdoor_temp_c - conditions.zone_temp_c);
        let infiltration_moisture_kg_s = rho_out
            * delta_q
            * (conditions.outdoor_humidity_ratio - conditions.zone_humidity_ratio);
        let infiltration_latent_w = latent_heat * infiltration_moisture_kg_s;

        let (duct_zone_outdoor_makeup_m3_s, makeup_sensible_w, makeup_moisture_kg_s) = if f_r > f_s
        {
            let makeup_flow = duct_imbalance_flow;
            let sensible = rho_out
                * makeup_flow
                * cp
                * (conditions.outdoor_temp_c - conditions.duct_zone_temp_c);
            let moisture = rho_out
                * makeup_flow
                * (conditions.outdoor_humidity_ratio - conditions.duct_zone_humidity_ratio);
            (makeup_flow, sensible, moisture)
        } else {
            (0.0, 0.0, 0.0)
        };
        let makeup_latent_w = latent_heat * makeup_moisture_kg_s;

        let mixing_sensible_w = runtime * stage.interzone_mixing_kg_s * cp * delta;
        let mixing_moisture_kg_s = runtime
            * stage.interzone_mixing_kg_s
            * (conditions.duct_zone_humidity_ratio - conditions.zone_humidity_ratio);
        let mixing_latent_w = latent_heat * mixing_moisture_kg_s;

        let served_sensible_w = airstream_sensible_w + infiltration_sensible_w + mixing_sensible_w;
        let served_latent_w = airstream_latent_w + infiltration_latent_w + mixing_latent_w;
        let duct_zone_sensible_w =
            duct_zone_duct_sensible_w + makeup_sensible_w - mixing_sensible_w;
        let duct_zone_latent_w = duct_zone_duct_latent_w + makeup_latent_w - mixing_latent_w;

        DuctForwardResult {
            airstream_sensible_w,
            infiltration_sensible_w,
            mixing_sensible_w,
            served_sensible_w,
            served_latent_w,
            duct_zone_duct_sensible_w,
            duct_zone_outdoor_makeup_sensible_w: makeup_sensible_w,
            duct_zone_outdoor_makeup_moisture_kg_s: makeup_moisture_kg_s,
            duct_zone_sensible_w,
            duct_zone_latent_w,
            duct_infiltration_m3_s: delta_q,
            duct_zone_outdoor_makeup_m3_s,
            infiltration_latent_w,
        }
    }

    fn invert_balanced_linear<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        q_on: f64,
        request_sensible_w: f64,
    ) -> Result<DuctInverseOutcome, HaresError> {
        let coefficients = self.coefficients(conditions, q_on)?;
        let mix_coefficient =
            self.stage.interzone_mixing_kg_s * CP_DRY_AIR_J_KG_K * coefficients.delta;
        let a = self.k * q_on + coefficients.conduction_w + mix_coefficient;
        let cp = CP_DRY_AIR_J_KG_K;
        let b_out = conditions.outdoor_air_density_kg_m3
            * cp
            * (conditions.outdoor_temp_c - conditions.zone_temp_c);
        let k = (self.stage.supply_leakage_frac - self.stage.return_leakage_frac).abs()
            * self.stage.mass_flow_kg_s
            / conditions.outdoor_air_density_kg_m3;
        let q_inf = context.raw_infiltration_m3_s;
        let response = BalancedLinearResponse { a, b_out, k, q_inf };

        let mut roots = [0.0_f64; 2];
        let root_count = balanced_roots(&response, request_sensible_w, &mut roots);
        let mut solution_r: Option<f64> = None;
        for &candidate in roots.iter().take(root_count) {
            let Some(r) = admissible_part_load(candidate) else {
                continue;
            };
            let forward =
                self.evaluate_model_at_runtime(conditions, context, model, q_on, r, &coefficients)?;
            if within_residual(forward.served_sensible_w, request_sensible_w) {
                solution_r = Some(match solution_r {
                    Some(current) if current <= r => current,
                    _ => r,
                });
            }
        }

        let stationary_r = response.stationary_runtime_fraction();
        let concave_peak_runtime_fraction = stationary_r.filter(|_| response.b_out < 0.0);
        let concave_peak_delivery_w =
            concave_peak_runtime_fraction.map(|r| response.delivery_at(r));

        let solution = match solution_r {
            Some(r) => {
                let forward = self.evaluate_model_at_runtime(
                    conditions,
                    context,
                    model,
                    q_on,
                    r,
                    &coefficients,
                )?;
                Some(DuctInverseSolution {
                    part_load_ratio: r,
                    runtime_fraction: r,
                    forward,
                })
            }
            None => None,
        };

        let best_delivery_w = match solution {
            Some(ref solved) => solved.forward.served_sensible_w,
            None => {
                let mut best = response.delivery_at(0.0);
                let full_on = response.delivery_at(1.0);
                best = select_better_delivery(best, full_on, request_sensible_w);
                if let Some(r) = stationary_r {
                    let value = response.delivery_at(r);
                    best = select_better_delivery(best, value, request_sensible_w);
                }
                best
            }
        };

        Ok(DuctInverseOutcome {
            solution,
            best_delivery_w,
            concave_peak_runtime_fraction,
            concave_peak_delivery_w,
        })
    }

    fn invert_general<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        q_on: f64,
        request_sensible_w: f64,
        breakpoints: &[f64],
    ) -> Result<DuctInverseOutcome, HaresError> {
        let coefficients = self.coefficients(conditions, q_on)?;
        let response = self.sensible_response(conditions, context, &coefficients);

        let mut points = [0.0_f64; MAX_PARTITION_POINTS];
        let mut point_count = 0_usize;
        points[0] = 0.0;
        points[1] = 1.0;
        point_count += 2;
        for &breakpoint in breakpoints {
            points[point_count] = breakpoint;
            point_count += 1;
        }
        if response.duct_imbalance_m3_s > 0.0 {
            let baseline_imbalance =
                (context.mechanical_supply_m3_s - context.mechanical_exhaust_m3_s).abs();
            if baseline_imbalance > 0.0
                && let Some(crossover) =
                    runtime_crossover_plr(model, baseline_imbalance / response.duct_imbalance_m3_s)?
            {
                points[point_count] = crossover;
                point_count += 1;
            }
        }
        let mut model_points = [0.0_f64; MAX_MODEL_CRITICAL_POINTS];
        let model_point_count = model.sensible_critical_points(&response, &mut model_points)?;
        if model_point_count > model_points.len() {
            return Err(HaresError::Physics(format!(
                "duct model returned {model_point_count} sensible critical points, capacity is {}",
                model_points.len()
            )));
        }
        for &point in model_points.iter().take(model_point_count) {
            if !point.is_finite() || point <= 0.0 || point >= 1.0 {
                return Err(HaresError::Physics(format!(
                    "duct model sensible critical point must be finite and strictly between 0 and 1, got {point}"
                )));
            }
            points[point_count] = point;
            point_count += 1;
        }
        point_count = sort_and_dedup(&mut points[..point_count]);

        let mut point_y = [0.0_f64; MAX_PARTITION_POINTS];
        let mut best = f64::NAN;
        let mut eval = |plr: f64| {
            self.evaluate_model_at_part_load(conditions, context, model, q_on, plr, &coefficients)
        };
        for index in 0..point_count {
            let forward = eval(points[index])?;
            point_y[index] = forward.served_sensible_w;
            best = update_extreme(best, forward.served_sensible_w, request_sensible_w);
        }

        let mut solution: Option<DuctInverseSolution> = None;
        for index in 0..point_count {
            let x = points[index];
            let y = point_y[index];
            if within_residual(y, request_sensible_w) {
                let forward = eval(x)?;
                if within_residual(forward.served_sensible_w, request_sensible_w) {
                    solution = Some(DuctInverseSolution {
                        part_load_ratio: x,
                        runtime_fraction: model.runtime_fraction(x),
                        forward,
                    });
                    break;
                }
            }
            let Some(&next_x) = points.get(index + 1) else {
                continue;
            };
            let next_y = point_y[index + 1];
            if next_x > x
                && (y - request_sensible_w) * (next_y - request_sensible_w) < 0.0
                && let Some((root_plr, root_forward)) =
                    bisect_root(request_sensible_w, x, next_x, y, next_y, &mut eval)?
            {
                solution = Some(DuctInverseSolution {
                    part_load_ratio: root_plr,
                    runtime_fraction: model.runtime_fraction(root_plr),
                    forward: root_forward,
                });
                break;
            }
        }

        let best_delivery_w = match solution {
            Some(ref solved) => solved.forward.served_sensible_w,
            None => {
                if best.is_finite() {
                    best
                } else {
                    let forward = self.evaluate_model_at_part_load(
                        conditions,
                        context,
                        model,
                        q_on,
                        0.0,
                        &coefficients,
                    )?;
                    forward.served_sensible_w
                }
            }
        };

        Ok(DuctInverseOutcome {
            solution,
            best_delivery_w,
            concave_peak_runtime_fraction: None,
            concave_peak_delivery_w: None,
        })
    }

    fn evaluate_model_at_runtime<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        q_on: f64,
        runtime_fraction: f64,
        coefficients: &StageCoefficients,
    ) -> Result<DuctForwardResult, HaresError> {
        let sensible = runtime_fraction * q_on;
        let latent = model.average_latent_w(runtime_fraction);
        validate_finite("airstream_latent_w", latent)?;
        let operation = DuctOperation {
            part_load_ratio: runtime_fraction,
            runtime_fraction,
            airstream_sensible_w: sensible,
            airstream_latent_w: latent,
            on_cycle_sensible_w: q_on,
        };
        Ok(self.forward_with_coefficients(conditions, context, &operation, coefficients))
    }

    fn evaluate_model_at_part_load<M: DuctAirstreamModel>(
        &self,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        model: &M,
        q_on: f64,
        part_load_ratio: f64,
        coefficients: &StageCoefficients,
    ) -> Result<DuctForwardResult, HaresError> {
        let runtime_fraction = model.runtime_fraction(part_load_ratio);
        validate_runtime_fraction(runtime_fraction)?;
        let sensible = model.average_sensible_w(part_load_ratio);
        let latent = model.average_latent_w(part_load_ratio);
        validate_finite("average_sensible_w", sensible)?;
        validate_finite("average_latent_w", latent)?;
        let operation = DuctOperation {
            part_load_ratio,
            runtime_fraction,
            airstream_sensible_w: sensible,
            airstream_latent_w: latent,
            on_cycle_sensible_w: q_on,
        };
        Ok(self.forward_with_coefficients(conditions, context, &operation, coefficients))
    }
}

#[derive(Debug, Clone, Copy)]
struct StageCoefficients {
    delta: f64,
    conduction_w: f64,
    duct_zone_on_w: f64,
}

#[derive(Debug, Clone, Copy)]
struct BalancedLinearResponse {
    a: f64,
    b_out: f64,
    k: f64,
    q_inf: f64,
}

impl BalancedLinearResponse {
    fn delta_q(&self, runtime_fraction: f64) -> f64 {
        if self.k == 0.0 || runtime_fraction == 0.0 {
            return 0.0;
        }
        let x = runtime_fraction * self.k;
        if self.q_inf == 0.0 {
            x
        } else {
            x * x / (self.q_inf + x)
        }
    }

    fn delivery_at(&self, runtime_fraction: f64) -> f64 {
        self.a * runtime_fraction + self.b_out * self.delta_q(runtime_fraction)
    }

    fn stationary_runtime_fraction(&self) -> Option<f64> {
        if self.k <= 0.0 {
            return None;
        }
        let denominator = self.a + self.b_out * self.k;
        if denominator == 0.0 {
            return None;
        }
        let radicand = self.b_out * self.k / denominator;
        if radicand < 0.0 {
            return None;
        }
        let root = libm::sqrt(radicand);
        let r_star = (self.q_inf / self.k) * (root - 1.0);
        if r_star.is_finite() && r_star > 0.0 && r_star < 1.0 {
            Some(r_star)
        } else {
            None
        }
    }
}

/// Find every interior monotonicity boundary and local extremum of the
/// served sensible response for a cycling model whose part-load factor is
/// `clamp(c0 + c1 * plr + c2 * plr^2, plf_min, plf_max)` and whose average
/// sensible airstream heat is piecewise affine in `(plr, runtime_fraction)`.
///
/// `airstream_segment` returns `(dG_s/dplr, dG_s/dr)`, the partial
/// derivatives of the model's average sensible airstream heat on the smooth
/// affine segment containing the supplied interior point; `caller_breakpoints`
/// are the segment boundaries where that affine form changes. Every
/// non-smooth boundary (caller breakpoints, PLF clamp thresholds, runtime
/// saturation, and the mechanical-imbalance crossover) is isolated in closed
/// form, and on each smooth unsaturated sub-interval the derivative's cleared
/// numerator is a polynomial of degree at most eight whose real roots are
/// isolated analytically.
///
/// # Errors
///
/// Returns [`HaresError::Physics`] for non-finite or invalid model
/// parameters, or when `out` cannot hold all critical points.
pub fn plf_sensible_critical_points(
    response: &DuctSensibleResponse,
    plf_coefficients: [f64; 3],
    plf_min: f64,
    plf_max: f64,
    caller_breakpoints: &[f64],
    airstream_segment: &dyn Fn(f64) -> (f64, f64),
    out: &mut [f64],
) -> Result<usize, HaresError> {
    for (name, value) in [
        ("airstream_scale", response.airstream_scale),
        ("runtime_coefficient", response.runtime_coefficient),
        (
            "infiltration_coefficient",
            response.infiltration_coefficient,
        ),
        ("raw_infiltration_m3_s", response.raw_infiltration_m3_s),
        ("baseline_supply_m3_s", response.baseline_supply_m3_s),
        ("baseline_exhaust_m3_s", response.baseline_exhaust_m3_s),
        ("duct_imbalance_m3_s", response.duct_imbalance_m3_s),
    ] {
        validate_finite(name, value)?;
    }
    if response.raw_infiltration_m3_s < 0.0
        || response.baseline_supply_m3_s < 0.0
        || response.baseline_exhaust_m3_s < 0.0
        || response.duct_imbalance_m3_s < 0.0
    {
        return Err(HaresError::Physics(format!(
            "cycling response flows must be non-negative, got raw={}, supply={}, exhaust={}, duct_imbalance={}",
            response.raw_infiltration_m3_s,
            response.baseline_supply_m3_s,
            response.baseline_exhaust_m3_s,
            response.duct_imbalance_m3_s
        )));
    }
    for (index, coefficient) in plf_coefficients.iter().enumerate() {
        if !coefficient.is_finite() {
            return Err(HaresError::Physics(format!(
                "PLF coefficient {index} must be finite, got {coefficient}"
            )));
        }
    }
    if !plf_min.is_finite() || plf_min <= 0.0 || !plf_max.is_finite() || plf_max < plf_min {
        return Err(HaresError::Physics(format!(
            "PLF bounds must satisfy 0 < plf_min <= plf_max, got {plf_min} and {plf_max}"
        )));
    }

    const MAX_SOLVER_BOUNDS: usize = 32;
    let mut bounds = [0.0_f64; MAX_SOLVER_BOUNDS];
    let mut bound_count = 2_usize;
    bounds[0] = 0.0;
    bounds[1] = 1.0;

    for &breakpoint in caller_breakpoints {
        if !breakpoint.is_finite() {
            return Err(HaresError::Physics(format!(
                "airstream breakpoint must be finite, got {breakpoint}"
            )));
        }
        add_solver_bound(&mut bounds, &mut bound_count, breakpoint)?;
    }

    for threshold in [plf_min, plf_max] {
        for root in quadratic_real_roots(
            plf_coefficients[2],
            plf_coefficients[1],
            plf_coefficients[0] - threshold,
        )
        .into_iter()
        .flatten()
        {
            add_solver_bound(&mut bounds, &mut bound_count, root)?;
        }
    }

    for root in quadratic_real_roots(
        plf_coefficients[2],
        plf_coefficients[1] - 1.0,
        plf_coefficients[0],
    )
    .into_iter()
    .flatten()
    {
        add_solver_bound(&mut bounds, &mut bound_count, root)?;
    }
    add_solver_bound(&mut bounds, &mut bound_count, plf_min)?;
    add_solver_bound(&mut bounds, &mut bound_count, plf_max)?;

    let duct_imbalance = response.duct_imbalance_m3_s;
    let s = if response.duct_imbalance_adds_to_supply {
        1.0
    } else {
        -1.0
    };
    let d0 = response.baseline_supply_m3_s - response.baseline_exhaust_m3_s;
    if duct_imbalance > 0.0 {
        let kink_runtime = -d0 / (s * duct_imbalance);
        if kink_runtime > 0.0 && kink_runtime < 1.0 {
            for root in quadratic_real_roots(
                kink_runtime * plf_coefficients[2],
                kink_runtime * plf_coefficients[1] - 1.0,
                kink_runtime * plf_coefficients[0],
            )
            .into_iter()
            .flatten()
            {
                add_solver_bound(&mut bounds, &mut bound_count, root)?;
            }
            add_solver_bound(&mut bounds, &mut bound_count, kink_runtime * plf_min)?;
            add_solver_bound(&mut bounds, &mut bound_count, kink_runtime * plf_max)?;
        }
    }

    let bound_count = sort_and_dedup(&mut bounds[..bound_count]);

    let mut point_count = 0_usize;
    for &bound in bounds[1..bound_count].iter() {
        if bound < 1.0 {
            push_critical_point(out, &mut point_count, bound)?;
        }
    }

    let k = duct_imbalance;
    let q_inf = response.raw_infiltration_m3_s;
    for branch in 0..bound_count.saturating_sub(1) {
        let lo = bounds[branch];
        let hi = bounds[branch + 1];
        if hi <= lo {
            continue;
        }
        let mid = lo + 0.5 * (hi - lo);
        let raw_mid = quadratic(&plf_coefficients, mid);
        let plf_mid = raw_mid.clamp(plf_min, plf_max);
        if mid >= plf_mid {
            continue;
        }
        let p: CriticalPoly = if raw_mid <= plf_min {
            [plf_min, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        } else if raw_mid >= plf_max {
            [plf_max, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        } else {
            [
                plf_coefficients[0],
                plf_coefficients[1],
                plf_coefficients[2],
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
            ]
        };
        let p_prime = critical_poly_derivative(&p);
        let plr_poly = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let rprime_num = critical_poly_sub(&p, &critical_poly_mul(&plr_poly, &p_prime));

        let (airstream_plr_slope, airstream_runtime_slope) = airstream_segment(mid);
        validate_finite("airstream segment plr slope", airstream_plr_slope)?;
        validate_finite("airstream segment runtime slope", airstream_runtime_slope)?;
        let airstream_slope = response.airstream_scale * airstream_plr_slope;
        let runtime_base =
            response.runtime_coefficient + response.airstream_scale * airstream_runtime_slope;

        let runtime_mid = mid / plf_mid;
        let x_mid = runtime_mid * k;
        let diff_mid = d0 + s * x_mid;
        let (max_slope, sigma) = if k == 0.0 {
            (0.0, 1.0)
        } else if diff_mid > 0.0 {
            (if s > 0.0 { 1.0 } else { 0.0 }, 1.0)
        } else if diff_mid < 0.0 {
            (if s > 0.0 { 0.0 } else { 1.0 }, -1.0)
        } else {
            (1.0, s)
        };

        let polynomial = if k == 0.0 || q_inf == 0.0 {
            let runtime_linear = if q_inf == 0.0 && k > 0.0 {
                runtime_base + response.infiltration_coefficient * k * max_slope
            } else {
                runtime_base
            };
            let p_squared = critical_poly_mul(&p, &p);
            critical_poly_add(
                &critical_poly_scale(&p_squared, airstream_slope),
                &critical_poly_scale(&rprime_num, runtime_linear),
            )
        } else {
            let b = sigma * s * k;
            let a0 = q_inf + sigma * d0;
            let mut qlin = critical_poly_scale(&p, a0);
            qlin[1] += b;
            let c0 = runtime_base + response.infiltration_coefficient * k * max_slope;
            let c1 = -response.infiltration_coefficient * q_inf * q_inf * b;
            let p_squared = critical_poly_mul(&p, &p);
            let qlin_squared = critical_poly_mul(&qlin, &qlin);
            let first = critical_poly_scale(
                &critical_poly_mul(&p_squared, &qlin_squared),
                airstream_slope,
            );
            let second = critical_poly_scale(&critical_poly_mul(&rprime_num, &qlin_squared), c0);
            let third = critical_poly_scale(&critical_poly_mul(&rprime_num, &p_squared), c1);
            critical_poly_add(&critical_poly_add(&first, &second), &third)
        };
        isolate_polynomial_roots(&polynomial, lo, hi, out, &mut point_count)?;
    }
    Ok(point_count)
}

fn add_solver_bound(bounds: &mut [f64], count: &mut usize, value: f64) -> Result<(), HaresError> {
    if value.is_finite() && value > 0.0 && value < 1.0 {
        if *count >= bounds.len() {
            return Err(HaresError::Physics(format!(
                "duct sensible critical point boundaries exceed capacity {}",
                bounds.len()
            )));
        }
        bounds[*count] = value;
        *count += 1;
    }
    Ok(())
}

/// Real roots of `a * x^2 + b * x + c = 0`, in arbitrary order, with `None`
/// for absent roots.
fn quadratic_real_roots(a: f64, b: f64, c: f64) -> [Option<f64>; 2] {
    let scale = a.abs().max(b.abs()).max(c.abs());
    if scale == 0.0 || !scale.is_finite() {
        return [None, None];
    }
    let (a, b, c) = (a / scale, b / scale, c / scale);
    if a.abs() <= 1e-14 {
        if b.abs() <= 1e-14 {
            return [None, None];
        }
        return [Some(-c / b), None];
    }
    let discriminant = b * b - 4.0 * a * c;
    let scaled = b * b + (4.0 * a * c).abs();
    let sqrt_discriminant = if discriminant >= 0.0 {
        libm::sqrt(discriminant)
    } else if discriminant > -1e-12 * scaled.max(1.0) {
        0.0
    } else {
        return [None, None];
    };
    let sum = if b >= 0.0 {
        b + sqrt_discriminant
    } else {
        b - sqrt_discriminant
    };
    let q = -0.5 * sum;
    if q == 0.0 {
        return [Some(-b / (2.0 * a)), None];
    }
    let first = q / a;
    let second = c / q;
    if first == second {
        [Some(first), None]
    } else {
        [Some(first), Some(second)]
    }
}

/// Find every interior monotonicity boundary and local extremum of the
/// served sensible response for a linear cycling model.
///
/// The model is defined by `average_sensible_w(plr) = on_cycle_sensible_w *
/// plr` and `runtime_fraction(plr) = plr / clamp(1 - plf_cd * (1 - plr),
/// plf_min, plf_max)`. Delegates to [`plf_sensible_critical_points`].
///
/// # Errors
///
/// Returns [`HaresError::Physics`] for non-finite or invalid model
/// parameters, or when `out` cannot hold all critical points.
pub fn linear_plf_sensible_critical_points(
    response: &DuctSensibleResponse,
    on_cycle_sensible_w: f64,
    plf_cd: f64,
    plf_min: f64,
    plf_max: f64,
    out: &mut [f64],
) -> Result<usize, HaresError> {
    validate_finite("on_cycle_sensible_w", on_cycle_sensible_w)?;
    if !plf_cd.is_finite() || !(0.0..=1.0).contains(&plf_cd) {
        return Err(HaresError::Physics(format!(
            "linear cycling plf_cd must be finite and in [0, 1], got {plf_cd}"
        )));
    }
    let segment = |_mid: f64| (on_cycle_sensible_w, 0.0);
    plf_sensible_critical_points(
        response,
        [1.0 - plf_cd, plf_cd, 0.0],
        plf_min,
        plf_max,
        &[],
        &segment,
        out,
    )
}

#[cfg(test)]
fn linear_plf_runtime_fraction(plr: f64, plf_cd: f64, plf_min: f64, plf_max: f64) -> f64 {
    let raw = 1.0 - plf_cd * (1.0 - plr);
    let plf = raw.clamp(plf_min, plf_max);
    (plr / plf).clamp(0.0, 1.0)
}

const CRITICAL_POLY_LEN: usize = 9;
type CriticalPoly = [f64; CRITICAL_POLY_LEN];

fn critical_poly_add(a: &CriticalPoly, b: &CriticalPoly) -> CriticalPoly {
    let mut out = [0.0; CRITICAL_POLY_LEN];
    for index in 0..CRITICAL_POLY_LEN {
        out[index] = a[index] + b[index];
    }
    out
}

fn critical_poly_sub(a: &CriticalPoly, b: &CriticalPoly) -> CriticalPoly {
    let mut out = [0.0; CRITICAL_POLY_LEN];
    for index in 0..CRITICAL_POLY_LEN {
        out[index] = a[index] - b[index];
    }
    out
}

fn critical_poly_scale(a: &CriticalPoly, scale: f64) -> CriticalPoly {
    let mut out = [0.0; CRITICAL_POLY_LEN];
    for index in 0..CRITICAL_POLY_LEN {
        out[index] = a[index] * scale;
    }
    out
}

fn critical_poly_mul(a: &CriticalPoly, b: &CriticalPoly) -> CriticalPoly {
    let mut out = [0.0; CRITICAL_POLY_LEN];
    for i in 0..CRITICAL_POLY_LEN {
        if a[i] == 0.0 {
            continue;
        }
        for j in 0..CRITICAL_POLY_LEN - i {
            out[i + j] += a[i] * b[j];
        }
    }
    out
}

fn critical_poly_derivative(a: &CriticalPoly) -> CriticalPoly {
    let mut out = [0.0; CRITICAL_POLY_LEN];
    for index in 1..CRITICAL_POLY_LEN {
        out[index - 1] = a[index] * index as f64;
    }
    out
}

fn critical_poly_eval(coeffs: &CriticalPoly, len: usize, x: f64) -> f64 {
    let mut value = 0.0_f64;
    for index in (0..len).rev() {
        value = value * x + coeffs[index];
    }
    value
}

fn critical_poly_normalize(coeffs: &CriticalPoly) -> Option<(CriticalPoly, usize)> {
    let mut max_abs = 0.0_f64;
    for &coefficient in coeffs.iter() {
        if !coefficient.is_finite() {
            return None;
        }
        max_abs = max_abs.max(coefficient.abs());
    }
    if max_abs == 0.0 {
        return None;
    }
    let mut normalized = [0.0; CRITICAL_POLY_LEN];
    for index in 0..CRITICAL_POLY_LEN {
        normalized[index] = coeffs[index] / max_abs;
    }
    let tolerance = 1e-13;
    let mut len = CRITICAL_POLY_LEN;
    while len > 1 && normalized[len - 1].abs() <= tolerance {
        len -= 1;
    }
    Some((normalized, len))
}

fn push_critical_point(out: &mut [f64], count: &mut usize, value: f64) -> Result<(), HaresError> {
    if !value.is_finite() {
        return Err(HaresError::Physics(format!(
            "duct sensible critical point must be finite, got {value}"
        )));
    }
    if out[..*count]
        .iter()
        .any(|&existing| (existing - value).abs() <= 1e-13 * (1.0 + value.abs()))
    {
        return Ok(());
    }
    if *count >= out.len() {
        return Err(HaresError::Physics(format!(
            "duct sensible critical points exceed output capacity {}",
            out.len()
        )));
    }
    out[*count] = value;
    *count += 1;
    Ok(())
}

fn isolate_polynomial_roots(
    coeffs: &CriticalPoly,
    lo: f64,
    hi: f64,
    out: &mut [f64],
    count: &mut usize,
) -> Result<(), HaresError> {
    let Some((normalized, len)) = critical_poly_normalize(coeffs) else {
        return Ok(());
    };
    if len <= 1 {
        return Ok(());
    }
    if len == 2 {
        let root = -normalized[0] / normalized[1];
        if root > lo && root < hi {
            push_critical_point(out, count, root)?;
        }
        return Ok(());
    }
    let derivative = critical_poly_derivative(&normalized);
    let mut derivative_roots = [0.0_f64; CRITICAL_POLY_LEN];
    let mut derivative_count = 0_usize;
    isolate_polynomial_roots(
        &derivative,
        lo,
        hi,
        &mut derivative_roots,
        &mut derivative_count,
    )?;
    let mut splits = [0.0_f64; CRITICAL_POLY_LEN + 2];
    let mut split_count = 0_usize;
    splits[split_count] = lo;
    split_count += 1;
    for &root in derivative_roots.iter().take(derivative_count) {
        if root > splits[split_count - 1] && root < hi {
            splits[split_count] = root;
            split_count += 1;
        }
    }
    splits[split_count] = hi;
    split_count += 1;

    for index in 0..split_count - 1 {
        let a = splits[index];
        let b = splits[index + 1];
        if b <= a {
            continue;
        }
        let f_a = critical_poly_eval(&normalized, len, a);
        let f_b = critical_poly_eval(&normalized, len, b);
        if f_a.abs() <= 1e-12 && a > lo && a < hi {
            push_critical_point(out, count, a)?;
        }
        if (f_a < 0.0 && f_b > 0.0) || (f_a > 0.0 && f_b < 0.0) {
            let mut left = a;
            let mut right = b;
            let mut left_value = f_a;
            for _ in 0..MAX_BISECTION_ITERATIONS {
                let mid = 0.5 * (left + right);
                if mid == left || mid == right {
                    break;
                }
                let mid_value = critical_poly_eval(&normalized, len, mid);
                if mid_value == 0.0 {
                    left = mid;
                    right = mid;
                    break;
                }
                if (left_value < 0.0) == (mid_value < 0.0) {
                    left = mid;
                    left_value = mid_value;
                } else {
                    right = mid;
                }
                if right - left <= 1e-14 {
                    break;
                }
            }
            let root = 0.5 * (left + right);
            if root > lo && root < hi {
                push_critical_point(out, count, root)?;
            }
        }
    }
    Ok(())
}

fn bisect_root<F>(
    request_sensible_w: f64,
    mut lo: f64,
    mut hi: f64,
    mut f_lo: f64,
    f_hi: f64,
    eval: &mut F,
) -> Result<Option<(f64, DuctForwardResult)>, HaresError>
where
    F: FnMut(f64) -> Result<DuctForwardResult, HaresError>,
{
    let mut best_r = lo;
    let mut best_forward = eval(lo)?;
    let mut best_residual = f_lo - request_sensible_w;
    if best_residual.is_nan() {
        best_residual = f64::INFINITY;
    } else {
        best_residual = best_residual.abs();
    }
    if f_lo == request_sensible_w {
        return Ok(Some((lo, best_forward)));
    }
    let hi_residual = (f_hi - request_sensible_w).abs();
    if hi_residual < best_residual {
        best_r = hi;
        best_forward = eval(hi)?;
        best_residual = hi_residual;
    }
    for _ in 0..MAX_BISECTION_ITERATIONS {
        let mid = 0.5 * (lo + hi);
        if mid == lo || mid == hi {
            break;
        }
        let forward_mid = eval(mid)?;
        let f_mid = forward_mid.served_sensible_w;
        let residual_mid = (f_mid - request_sensible_w).abs();
        if residual_mid < best_residual {
            best_r = mid;
            best_forward = forward_mid;
            best_residual = residual_mid;
        }
        if f_mid == request_sensible_w {
            return Ok(Some((mid, forward_mid)));
        }
        let residual_lo = f_lo - request_sensible_w;
        let residual_mid_signed = f_mid - request_sensible_w;
        if residual_lo * residual_mid_signed > 0.0 {
            lo = mid;
            f_lo = f_mid;
        } else {
            hi = mid;
        }
        if hi - lo <= 1e-14 {
            break;
        }
    }
    if within_residual(best_forward.served_sensible_w, request_sensible_w) {
        Ok(Some((best_r, best_forward)))
    } else {
        Ok(None)
    }
}

fn balanced_roots(
    response: &BalancedLinearResponse,
    request_w: f64,
    roots: &mut [f64; 2],
) -> usize {
    if response.k == 0.0 || response.b_out == 0.0 {
        return linear_roots(response.a, request_w, roots);
    }
    if response.q_inf == 0.0 {
        return linear_roots(response.a + response.b_out * response.k, request_w, roots);
    }
    let qa = response.k * (response.a + response.b_out * response.k);
    let qb = response.a * response.q_inf - response.k * request_w;
    let qc = -request_w * response.q_inf;
    if qa == 0.0 {
        return linear_roots_from(qb, qc, roots);
    }
    let discriminant = qb * qb - 4.0 * qa * qc;
    let discriminant_scale = qb * qb + (4.0 * qa * qc).abs();
    let sqrt_discriminant = if discriminant >= 0.0 {
        libm::sqrt(discriminant)
    } else if discriminant > -1e-12 * discriminant_scale.max(1.0) {
        0.0
    } else {
        return 0;
    };
    let sum = if qb >= 0.0 {
        qb + sqrt_discriminant
    } else {
        qb - sqrt_discriminant
    };
    let q = -0.5 * sum;
    if q == 0.0 {
        let root = -qb / (2.0 * qa);
        roots[0] = root;
        return 1;
    }
    roots[0] = q / qa;
    roots[1] = qc / q;
    2
}

fn linear_roots(slope: f64, request_w: f64, roots: &mut [f64; 2]) -> usize {
    if slope == 0.0 {
        if request_w == 0.0 {
            roots[0] = 0.0;
            return 1;
        }
        return 0;
    }
    roots[0] = request_w / slope;
    1
}

fn linear_roots_from(linear: f64, constant: f64, roots: &mut [f64; 2]) -> usize {
    if linear == 0.0 {
        if constant == 0.0 {
            roots[0] = 0.0;
            return 1;
        }
        return 0;
    }
    roots[0] = -constant / linear;
    1
}

fn admissible_part_load(candidate: f64) -> Option<f64> {
    if !candidate.is_finite() {
        return None;
    }
    if (-1e-12..=1.0 + 1e-12).contains(&candidate) {
        Some(candidate.clamp(0.0, 1.0))
    } else {
        None
    }
}

fn within_residual(actual_w: f64, target_w: f64) -> bool {
    let tolerance = 1e-9_f64.max(1e-11 * (1.0 + actual_w.abs().max(target_w.abs())));
    (actual_w - target_w).abs() <= tolerance
}

fn select_better_delivery(current: f64, candidate: f64, request_w: f64) -> f64 {
    if request_w >= 0.0 {
        current.max(candidate)
    } else {
        current.min(candidate)
    }
}

fn update_extreme(current: f64, candidate: f64, request_w: f64) -> f64 {
    if current.is_nan() {
        candidate
    } else {
        select_better_delivery(current, candidate, request_w)
    }
}

fn runtime_crossover_plr<M: DuctAirstreamModel>(
    model: &M,
    target_runtime_fraction: f64,
) -> Result<Option<f64>, HaresError> {
    let r_zero = model.runtime_fraction(0.0);
    let r_one = model.runtime_fraction(1.0);
    validate_runtime_fraction(r_zero)?;
    validate_runtime_fraction(r_one)?;
    if r_one < r_zero {
        return Err(HaresError::Physics(format!(
            "duct inverse requires a non-decreasing runtime fraction, got r(0)={r_zero}, r(1)={r_one}"
        )));
    }
    if !(target_runtime_fraction > r_zero && target_runtime_fraction < r_one) {
        return Ok(None);
    }
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    for _ in 0..MAX_BISECTION_ITERATIONS {
        let mid = 0.5 * (lo + hi);
        if mid == lo || mid == hi {
            break;
        }
        let runtime = model.runtime_fraction(mid);
        validate_runtime_fraction(runtime)?;
        if runtime < target_runtime_fraction {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo <= 1e-14 {
            break;
        }
    }
    let crossover = 0.5 * (lo + hi);
    if crossover > 0.0 && crossover < 1.0 {
        Ok(Some(crossover))
    } else {
        Ok(None)
    }
}

/// Sort partition points ascending and deduplicate values within `1e-12`.
///
/// Stack-only, deterministic, and shared by the inverse partition builders
/// across the dynamic duct models.
pub fn sort_and_dedup(points: &mut [f64]) -> usize {
    for i in 1..points.len() {
        let mut j = i;
        while j > 0 && points[j - 1] > points[j] {
            points.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut write = 0_usize;
    for read in 0..points.len() {
        if write == 0 || (points[read] - points[write - 1]).abs() > 1e-12 {
            points[write] = points[read];
            write += 1;
        }
    }
    write
}

/// Bisect a sign-changing scalar bracket for `target`, returning the root
/// estimate and its evaluated response.
///
/// `f_lo` is the already-evaluated value at `lo`; the caller guarantees the
/// bracket changes sign around `target`. The loop stops early when the
/// residual falls within `residual_tolerance` and otherwise converges the
/// bracket width to machine precision.
///
/// # Errors
///
/// Returns [`HaresError::Physics`] propagated from `evaluate`.
pub fn bisect_bracketed_root<F>(
    target: f64,
    mut lo: f64,
    mut hi: f64,
    mut f_lo: f64,
    residual_tolerance: f64,
    evaluate: &mut F,
) -> Result<(f64, f64), HaresError>
where
    F: FnMut(f64) -> Result<f64, HaresError>,
{
    for _ in 0..MAX_BISECTION_ITERATIONS {
        let mid = 0.5 * (lo + hi);
        if mid == lo || mid == hi {
            break;
        }
        let y_mid = evaluate(mid)?;
        if (y_mid - target).abs() <= residual_tolerance {
            return Ok((mid, y_mid));
        }
        if (f_lo - target) * (y_mid - target) <= 0.0 {
            hi = mid;
        } else {
            lo = mid;
            f_lo = y_mid;
        }
        if hi - lo <= 1e-14 {
            break;
        }
    }
    let x = 0.5 * (lo + hi);
    let y = evaluate(x)?;
    Ok((x, y))
}

/// Find the lowest admissible root of a response over a sorted partition.
///
/// Endpoints within `endpoint_tolerance` match directly; otherwise the first
/// sign-changing bracket is bisected with `root_residual_tolerance` and
/// accepted when the root residual meets the larger of the two tolerances.
///
/// # Errors
///
/// Returns [`HaresError::Physics`] propagated from `evaluate`.
pub fn find_lowest_partition_root<F>(
    points: &[f64],
    values: &[f64],
    target: f64,
    endpoint_tolerance: f64,
    root_residual_tolerance: f64,
    evaluate: &mut F,
) -> Result<Option<(f64, f64)>, HaresError>
where
    F: FnMut(f64) -> Result<f64, HaresError>,
{
    if points.len() != values.len() {
        return Err(HaresError::Physics(format!(
            "partition root search requires matching point and value lengths, got {} and {}",
            points.len(),
            values.len()
        )));
    }
    for index in 0..points.len() {
        let x0 = points[index];
        let y0 = values[index];
        if (y0 - target).abs() <= endpoint_tolerance {
            return Ok(Some((x0, y0)));
        }
        let Some(&x1) = points.get(index + 1) else {
            continue;
        };
        let y1 = values[index + 1];
        if x1 > x0 && (y0 - target) * (y1 - target) < 0.0 {
            let (root, y) =
                bisect_bracketed_root(target, x0, x1, y0, root_residual_tolerance, evaluate)?;
            if (y - target).abs() <= endpoint_tolerance.max(root_residual_tolerance) {
                return Ok(Some((root, y)));
            }
        }
    }
    Ok(None)
}

fn infiltration_term(q_inf: f64, imbalance: f64) -> f64 {
    if q_inf > 0.0 {
        q_inf * q_inf / (q_inf + imbalance)
    } else {
        0.0
    }
}

fn validate_stage(stage: &DuctStage) -> Result<(), HaresError> {
    if !stage.mass_flow_kg_s.is_finite() || stage.mass_flow_kg_s <= 0.0 {
        return Err(HaresError::Physics(format!(
            "duct stage mass_flow_kg_s must be finite and positive, got {}",
            stage.mass_flow_kg_s
        )));
    }
    for (name, value) in [
        ("supply_ua_w_k", stage.supply_ua_w_k),
        ("return_ua_w_k", stage.return_ua_w_k),
        ("interzone_mixing_kg_s", stage.interzone_mixing_kg_s),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(HaresError::Physics(format!(
                "duct stage {name} must be finite and non-negative, got {value}"
            )));
        }
    }
    for (name, value) in [
        ("supply_leakage_frac", stage.supply_leakage_frac),
        ("return_leakage_frac", stage.return_leakage_frac),
    ] {
        if !value.is_finite() || !(0.0..1.0).contains(&value) {
            return Err(HaresError::Physics(format!(
                "duct stage {name} must be finite and in [0, 1), got {value}"
            )));
        }
    }
    Ok(())
}

fn validate_conditions(conditions: &DuctConditions) -> Result<(), HaresError> {
    for (name, value) in [
        ("zone_temp_c", conditions.zone_temp_c),
        ("duct_zone_temp_c", conditions.duct_zone_temp_c),
        ("outdoor_temp_c", conditions.outdoor_temp_c),
    ] {
        validate_finite(name, value)?;
    }
    for (name, value) in [
        ("zone_humidity_ratio", conditions.zone_humidity_ratio),
        (
            "duct_zone_humidity_ratio",
            conditions.duct_zone_humidity_ratio,
        ),
        ("outdoor_humidity_ratio", conditions.outdoor_humidity_ratio),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(HaresError::Physics(format!(
                "duct condition {name} must be finite and non-negative, got {value}"
            )));
        }
    }
    if !conditions.outdoor_air_density_kg_m3.is_finite()
        || conditions.outdoor_air_density_kg_m3 <= 0.0
    {
        return Err(HaresError::Physics(format!(
            "duct condition outdoor_air_density_kg_m3 must be finite and positive, got {}",
            conditions.outdoor_air_density_kg_m3
        )));
    }
    Ok(())
}

fn validate_context(context: Option<&DuctStepContext>) -> Result<&DuctStepContext, HaresError> {
    let context = context.ok_or_else(|| {
        HaresError::Physics("missing DuctStepContext for dynamic duct evaluation".to_string())
    })?;
    if !context.has_known_direction() {
        return Err(HaresError::Physics(
            "missing mechanical ventilation direction in DuctStepContext".to_string(),
        ));
    }
    for (name, value) in [
        ("raw_infiltration_m3_s", context.raw_infiltration_m3_s),
        ("mechanical_supply_m3_s", context.mechanical_supply_m3_s),
        ("mechanical_exhaust_m3_s", context.mechanical_exhaust_m3_s),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Err(HaresError::Physics(format!(
                "DuctStepContext {name} must be finite and non-negative, got {value}"
            )));
        }
    }
    Ok(context)
}

fn validate_part_load(part_load_ratio: f64) -> Result<(), HaresError> {
    if !part_load_ratio.is_finite() || !(0.0..=1.0).contains(&part_load_ratio) {
        return Err(HaresError::Physics(format!(
            "part_load_ratio must be finite and in [0, 1], got {part_load_ratio}"
        )));
    }
    Ok(())
}

fn validate_runtime_fraction(runtime_fraction: f64) -> Result<(), HaresError> {
    if !runtime_fraction.is_finite() || !(0.0..=1.0).contains(&runtime_fraction) {
        return Err(HaresError::Physics(format!(
            "runtime_fraction must be finite and in [0, 1], got {runtime_fraction}"
        )));
    }
    Ok(())
}

fn validate_finite(name: &str, value: f64) -> Result<(), HaresError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(HaresError::Physics(format!(
            "{name} must be finite, got {value}"
        )))
    }
}

fn validate_breakpoints(breakpoints: &[f64]) -> Result<(), HaresError> {
    if breakpoints.len() > MAX_CALLER_BREAKPOINTS {
        return Err(HaresError::Physics(format!(
            "duct inverse accepts at most {MAX_CALLER_BREAKPOINTS} breakpoints, got {}",
            breakpoints.len()
        )));
    }
    for &breakpoint in breakpoints {
        if !breakpoint.is_finite() || breakpoint <= 0.0 || breakpoint >= 1.0 {
            return Err(HaresError::Physics(format!(
                "duct inverse breakpoint must be finite and strictly between 0 and 1, got {breakpoint}"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const CP: f64 = CP_DRY_AIR_J_KG_K;

    fn base_stage() -> DuctStage {
        DuctStage {
            mass_flow_kg_s: 0.2,
            supply_ua_w_k: 8.0,
            return_ua_w_k: 4.0,
            supply_leakage_frac: 0.04,
            return_leakage_frac: 0.04,
            interzone_mixing_kg_s: 0.0,
        }
    }

    fn base_conditions() -> DuctConditions {
        DuctConditions {
            zone_temp_c: 21.0,
            zone_humidity_ratio: 0.008,
            duct_zone_temp_c: 10.0,
            duct_zone_humidity_ratio: 0.006,
            outdoor_temp_c: -5.0,
            outdoor_humidity_ratio: 0.002,
            outdoor_air_density_kg_m3: 1.25,
        }
    }

    fn high_leakage_stage() -> DuctStage {
        DuctStage {
            mass_flow_kg_s: 0.4,
            supply_ua_w_k: 20.0,
            return_ua_w_k: 10.0,
            supply_leakage_frac: 0.32,
            return_leakage_frac: 0.02,
            interzone_mixing_kg_s: 0.0,
        }
    }

    fn cold_duct_zone_conditions() -> DuctConditions {
        DuctConditions {
            zone_temp_c: 20.0,
            duct_zone_temp_c: 5.0,
            outdoor_temp_c: -25.0,
            outdoor_humidity_ratio: 0.001,
            duct_zone_humidity_ratio: 0.005,
            zone_humidity_ratio: 0.008,
            outdoor_air_density_kg_m3: 1.25,
        }
    }

    fn hot_duct_zone_conditions() -> DuctConditions {
        DuctConditions {
            zone_temp_c: 24.0,
            duct_zone_temp_c: 31.0,
            outdoor_temp_c: 35.0,
            outdoor_humidity_ratio: 0.012,
            duct_zone_humidity_ratio: 0.014,
            zone_humidity_ratio: 0.010,
            outdoor_air_density_kg_m3: 1.25,
        }
    }

    fn balanced_context(raw_inf: f64, flow: f64) -> DuctStepContext {
        DuctStepContext {
            raw_infiltration_m3_s: raw_inf,
            mechanical_supply_m3_s: flow,
            mechanical_exhaust_m3_s: flow,
            mechanical_direction: MechanicalVentilationDirection::Balanced,
        }
    }

    fn linear_model(sensible_w: f64, latent_w: f64) -> LinearAirstreamModel {
        LinearAirstreamModel {
            full_on_sensible_w: sensible_w,
            full_on_latent_w: latent_w,
        }
    }

    fn operation(plr: f64, rtf: f64, q_on: f64, g_s: f64, g_l: f64) -> DuctOperation {
        DuctOperation {
            part_load_ratio: plr,
            runtime_fraction: rtf,
            airstream_sensible_w: g_s,
            airstream_latent_w: g_l,
            on_cycle_sensible_w: q_on,
        }
    }

    fn forward_at_plr(
        prepared: &PreparedDuctStage,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        q_on: f64,
        latent_on: f64,
        plr: f64,
    ) -> DuctForwardResult {
        prepared
            .forward(
                conditions,
                Some(context),
                &operation(plr, plr, q_on, plr * q_on, plr * latent_on),
            )
            .expect("valid forward evaluation")
    }

    fn imbalance_cases() -> Vec<(&'static str, DuctStepContext, f64, f64)> {
        vec![
            (
                "balanced mechanical and ducts",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.04,
                    mechanical_exhaust_m3_s: 0.04,
                    mechanical_direction: MechanicalVentilationDirection::Balanced,
                },
                0.04,
                0.04,
            ),
            (
                "balanced mechanical pressurized duct zone",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.04,
                    mechanical_exhaust_m3_s: 0.04,
                    mechanical_direction: MechanicalVentilationDirection::Balanced,
                },
                0.08,
                0.03,
            ),
            (
                "balanced mechanical depressurized duct zone",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.04,
                    mechanical_exhaust_m3_s: 0.04,
                    mechanical_direction: MechanicalVentilationDirection::Balanced,
                },
                0.03,
                0.08,
            ),
            (
                "supply dominant mechanical with supply side duct imbalance",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.06,
                    mechanical_exhaust_m3_s: 0.02,
                    mechanical_direction: MechanicalVentilationDirection::Supply,
                },
                0.03,
                0.10,
            ),
            (
                "supply dominant mechanical crossing x = I0",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.06,
                    mechanical_exhaust_m3_s: 0.02,
                    mechanical_direction: MechanicalVentilationDirection::Supply,
                },
                0.45,
                0.02,
            ),
            (
                "exhaust dominant mechanical crossing x = I0",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.02,
                    mechanical_exhaust_m3_s: 0.06,
                    mechanical_direction: MechanicalVentilationDirection::Exhaust,
                },
                0.02,
                0.30,
            ),
            (
                "exhaust dominant mechanical with exhaust side duct imbalance",
                DuctStepContext {
                    raw_infiltration_m3_s: 0.08,
                    mechanical_supply_m3_s: 0.02,
                    mechanical_exhaust_m3_s: 0.06,
                    mechanical_direction: MechanicalVentilationDirection::Exhaust,
                },
                0.30,
                0.02,
            ),
        ]
    }

    fn independent_delta_q(
        stage: &DuctStage,
        conditions: &DuctConditions,
        context: &DuctStepContext,
        runtime: f64,
    ) -> f64 {
        let imbalance_flow = (stage.supply_leakage_frac - stage.return_leakage_frac).abs()
            * stage.mass_flow_kg_s
            / conditions.outdoor_air_density_kg_m3;
        let x = runtime * imbalance_flow;
        let (s, e) = if stage.supply_leakage_frac > stage.return_leakage_frac {
            (
                context.mechanical_supply_m3_s,
                context.mechanical_exhaust_m3_s + x,
            )
        } else if stage.return_leakage_frac > stage.supply_leakage_frac {
            (
                context.mechanical_supply_m3_s + x,
                context.mechanical_exhaust_m3_s,
            )
        } else {
            (
                context.mechanical_supply_m3_s,
                context.mechanical_exhaust_m3_s,
            )
        };
        let f0 = context
            .mechanical_supply_m3_s
            .max(context.mechanical_exhaust_m3_s);
        let i0 = (context.mechanical_supply_m3_s - context.mechanical_exhaust_m3_s).abs();
        let f = s.max(e);
        let i = (s - e).abs();
        let q_inf = context.raw_infiltration_m3_s;
        let term = |imb: f64| {
            if q_inf > 0.0 {
                q_inf * q_inf / (q_inf + imb)
            } else {
                0.0
            }
        };
        (f - f0) + term(i) - term(i0)
    }

    #[test]
    fn on_cycle_identity_and_return_plenum_coupling_close_across_imbalance_regimes() {
        let q_on = 1800.0_f64;
        let conditions = base_conditions();
        for (name, context, f_s, f_r) in imbalance_cases() {
            let stage = DuctStage {
                supply_leakage_frac: f_s,
                return_leakage_frac: f_r,
                ..base_stage()
            };
            let prepared = stage.prepare().unwrap();
            let result = prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(1.0, 1.0, q_on, q_on, 120.0),
                )
                .unwrap();

            let cp_flow = stage.mass_flow_kg_s * CP;
            let b_s = libm::exp(-stage.supply_ua_w_k / cp_flow);
            let b_r = libm::exp(-stage.return_ua_w_k / cp_flow);
            let k = b_s - f_s;
            let delta = conditions.duct_zone_temp_c - conditions.zone_temp_c;
            let return_factor = (1.0 - b_r) + f_r;
            let t_sa = conditions.zone_temp_c + return_factor * delta + q_on / cp_flow;
            let c_conduction = cp_flow * ((1.0 - b_s) + k * return_factor) * delta;
            let dz_on = (1.0 - b_s + f_s) * cp_flow * (t_sa - conditions.duct_zone_temp_c)
                + (1.0 - b_r) * cp_flow * (conditions.zone_temp_c - conditions.duct_zone_temp_c);
            let a_on = k * q_on + c_conduction;

            assert!(
                (result.airstream_sensible_w - a_on).abs() < 1e-12,
                "{name}: airstream on-cycle sensible mismatch: {} vs {a_on}",
                result.airstream_sensible_w
            );
            assert!(
                (result.duct_zone_duct_sensible_w - dz_on).abs() < 1e-12,
                "{name}: duct-zone on-cycle sensible mismatch: {} vs {dz_on}",
                result.duct_zone_duct_sensible_w
            );
            let lhs = result.airstream_sensible_w + result.duct_zone_duct_sensible_w;
            let rhs = q_on + (f_r - f_s) * cp_flow * delta;
            assert!(
                (lhs - rhs).abs() < 1e-12,
                "{name}: First-Law on-cycle identity residual {} W (lhs {lhs}, rhs {rhs})",
                (lhs - rhs).abs()
            );
        }
    }

    #[test]
    fn whole_step_sensible_balance_closes_across_imbalance_regimes() {
        let q_on = 2400.0_f64;
        let latent_on = -300.0_f64;
        let conditions = base_conditions();
        let runtime = 0.6_f64;
        for (name, context, f_s, f_r) in imbalance_cases() {
            let stage = DuctStage {
                supply_leakage_frac: f_s,
                return_leakage_frac: f_r,
                interzone_mixing_kg_s: 0.015,
                ..base_stage()
            };
            let prepared = stage.prepare().unwrap();
            let result = prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(runtime, runtime, q_on, runtime * q_on, runtime * latent_on),
                )
                .unwrap();

            let expected_delta_q = independent_delta_q(&stage, &conditions, &context, runtime);
            assert!(
                (result.duct_infiltration_m3_s - expected_delta_q).abs() < 1e-14,
                "{name}: duct infiltration mismatch: {} vs {expected_delta_q}",
                result.duct_infiltration_m3_s
            );
            let expected_total = result.airstream_sensible_w
                + result.duct_zone_duct_sensible_w
                + result.infiltration_sensible_w
                + result.duct_zone_outdoor_makeup_sensible_w;
            let actual_total = result.served_sensible_w + result.duct_zone_sensible_w;
            assert!(
                (actual_total - expected_total).abs() < 1e-9,
                "{name}: whole-step sensible closure residual {} W",
                (actual_total - expected_total).abs()
            );
            let physics_total = runtime * q_on
                + runtime
                    * (f_r - f_s)
                    * stage.mass_flow_kg_s
                    * CP
                    * (conditions.duct_zone_temp_c - conditions.zone_temp_c)
                + result.infiltration_sensible_w
                + result.duct_zone_outdoor_makeup_sensible_w;
            assert!(
                (actual_total - physics_total).abs() < 1e-9,
                "{name}: combined served and duct-zone balance residual {} W",
                (actual_total - physics_total).abs()
            );
        }
    }

    #[test]
    fn direction_aware_makeup_is_zero_when_pressurized_and_exact_when_depressurized() {
        let conditions = DuctConditions {
            outdoor_temp_c: -12.0,
            outdoor_humidity_ratio: 0.001,
            ..base_conditions()
        };
        let runtime = 0.7;

        let pressurized_stage = DuctStage {
            supply_leakage_frac: 0.12,
            return_leakage_frac: 0.03,
            ..base_stage()
        };
        let pressurized = pressurized_stage
            .prepare()
            .unwrap()
            .forward(
                &conditions,
                Some(&balanced_context(0.05, 0.0)),
                &operation(runtime, runtime, 0.0, 0.0, 0.0),
            )
            .unwrap();
        assert_eq!(pressurized.duct_zone_outdoor_makeup_m3_s, 0.0);
        assert_eq!(pressurized.duct_zone_outdoor_makeup_sensible_w, 0.0);
        assert_eq!(pressurized.duct_zone_outdoor_makeup_moisture_kg_s, 0.0);

        let depressurized_stage = DuctStage {
            supply_leakage_frac: 0.03,
            return_leakage_frac: 0.12,
            ..base_stage()
        };
        let depressurized = depressurized_stage
            .prepare()
            .unwrap()
            .forward(
                &conditions,
                Some(&balanced_context(0.05, 0.0)),
                &operation(runtime, runtime, 0.0, 0.0, 0.0),
            )
            .unwrap();
        let expected_flow = runtime * (0.12 - 0.03) * depressurized_stage.mass_flow_kg_s
            / conditions.outdoor_air_density_kg_m3;
        assert!((depressurized.duct_zone_outdoor_makeup_m3_s - expected_flow).abs() < 1e-15);
        let expected_sensible = conditions.outdoor_air_density_kg_m3
            * expected_flow
            * CP
            * (conditions.outdoor_temp_c - conditions.duct_zone_temp_c);
        let expected_moisture = conditions.outdoor_air_density_kg_m3
            * expected_flow
            * (conditions.outdoor_humidity_ratio - conditions.duct_zone_humidity_ratio);
        assert!(
            (depressurized.duct_zone_outdoor_makeup_sensible_w - expected_sensible).abs() < 1e-12
        );
        assert!(
            (depressurized.duct_zone_outdoor_makeup_moisture_kg_s - expected_moisture).abs()
                < 1e-15
        );
        assert!(depressurized.duct_zone_outdoor_makeup_sensible_w.abs() > 1.0);
        assert!(depressurized.duct_zone_outdoor_makeup_moisture_kg_s.abs() > 1e-6);
    }

    #[test]
    fn latent_and_moisture_follow_supply_leakage_and_return_coupling() {
        let conditions = DuctConditions {
            zone_humidity_ratio: 0.010,
            duct_zone_humidity_ratio: 0.004,
            ..base_conditions()
        };
        let stage = DuctStage {
            supply_leakage_frac: 0.08,
            return_leakage_frac: 0.05,
            ..base_stage()
        };
        let prepared = stage.prepare().unwrap();
        let runtime = 0.5;
        let latent_on = -900.0;
        let result = prepared
            .forward(
                &conditions,
                Some(&balanced_context(0.05, 0.02)),
                &operation(runtime, runtime, 1500.0, 750.0, runtime * latent_on),
            )
            .unwrap();
        let g_l = runtime * latent_on;
        let latent_heat = LATENT_HEAT_VAPORISATION_0C_J_KG;
        let expected_airstream_latent = (1.0 - stage.supply_leakage_frac) * g_l;
        let expected_duct_latent = stage.supply_leakage_frac
            * (g_l
                + runtime
                    * stage.mass_flow_kg_s
                    * latent_heat
                    * (conditions.zone_humidity_ratio - conditions.duct_zone_humidity_ratio));
        assert!(
            (result.served_latent_w - expected_airstream_latent - result.infiltration_latent_w)
                .abs()
                < 1e-9
        );
        let expected_duct_latent_total =
            expected_duct_latent + latent_heat * result.duct_zone_outdoor_makeup_moisture_kg_s;
        assert!(
            (result.duct_zone_latent_w - expected_duct_latent_total).abs() < 1e-9,
            "duct-zone latent mismatch: {} vs {expected_duct_latent_total}",
            result.duct_zone_latent_w
        );
    }

    #[test]
    fn net_total_response_reconstructs_forward_enthalpy_across_imbalance_regimes() {
        let conditions = hot_duct_zone_conditions();
        let runtime = 0.6;
        let sensible_on = -5_000.0;
        let latent_on = -200.0;
        for (name, context, supply_leakage_frac, return_leakage_frac) in imbalance_cases() {
            let prepared = DuctStage {
                supply_leakage_frac,
                return_leakage_frac,
                interzone_mixing_kg_s: 0.015,
                ..base_stage()
            }
            .prepare()
            .unwrap();
            let forward = prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(
                        runtime,
                        runtime,
                        sensible_on,
                        runtime * sensible_on,
                        runtime * latent_on,
                    ),
                )
                .unwrap();
            let response = prepared.net_total_response(&conditions, &context).unwrap();
            let (sensible_scale, latent_scale) = prepared.airstream_scales();
            let airstream_total =
                sensible_scale * runtime * sensible_on + latent_scale * runtime * latent_on;
            let reconstructed = response.airstream_scale * airstream_total
                + runtime * response.runtime_coefficient
                + response.infiltration_coefficient * response.delta_q(runtime);
            let actual = forward.served_sensible_w + forward.served_latent_w;
            assert!(
                (reconstructed - actual).abs() < 1e-9,
                "{name}: reconstructed {reconstructed} W must equal forward total {actual} W"
            );
        }
    }

    #[test]
    fn balanced_linear_inverse_round_trips_heating_and_cooling_forward() {
        let stage = base_stage();
        let prepared = stage.prepare().unwrap();

        for (name, conditions, context, q_on, latent_on, plr_target) in [
            (
                "heating",
                base_conditions(),
                balanced_context(0.08, 0.05),
                5200.0,
                250.0,
                0.4,
            ),
            (
                "cooling",
                DuctConditions {
                    zone_temp_c: 24.0,
                    duct_zone_temp_c: 31.0,
                    outdoor_temp_c: 35.0,
                    zone_humidity_ratio: 0.010,
                    duct_zone_humidity_ratio: 0.014,
                    outdoor_humidity_ratio: 0.012,
                    ..base_conditions()
                },
                balanced_context(0.06, 0.03),
                -6500.0,
                -1200.0,
                0.5,
            ),
        ] {
            let model = linear_model(q_on, latent_on);
            let target = forward_at_plr(
                &prepared,
                &conditions,
                &context,
                q_on,
                latent_on,
                plr_target,
            )
            .served_sensible_w;
            let outcome = prepared
                .invert_ideal(&conditions, &context, &model, target, &[])
                .unwrap();
            let solution = outcome
                .solution
                .unwrap_or_else(|| panic!("{name}: inverse must find the round-trip root"));
            assert!(
                (solution.forward.served_sensible_w - target).abs() < 1e-9,
                "{name}: round-trip residual {} W",
                (solution.forward.served_sensible_w - target).abs()
            );
            assert!(
                (solution.part_load_ratio - plr_target).abs() < 1e-9,
                "{name}: expected plr {plr_target}, got {}",
                solution.part_load_ratio
            );
            assert!((solution.runtime_fraction - plr_target).abs() < 1e-12);
        }
    }

    struct CyclingModel {
        q_on: f64,
        latent_on: f64,
        cd: f64,
    }

    impl DuctAirstreamModel for CyclingModel {
        fn on_cycle_sensible_w(&self) -> f64 {
            self.q_on
        }

        fn average_sensible_w(&self, plr: f64) -> f64 {
            plr * self.q_on
        }

        fn average_latent_w(&self, plr: f64) -> f64 {
            plr * self.latent_on
        }

        fn runtime_fraction(&self, plr: f64) -> f64 {
            let plf = (1.0 - self.cd * (1.0 - plr)).clamp(0.7, 1.0);
            (plr / plf).clamp(0.0, 1.0)
        }

        fn sensible_critical_points(
            &self,
            response: &DuctSensibleResponse,
            out: &mut [f64],
        ) -> Result<usize, HaresError> {
            linear_plf_sensible_critical_points(response, self.q_on, self.cd, 0.7, 1.0, out)
        }
    }

    struct ClampedCyclingModel {
        q_on: f64,
        cd: f64,
        plf_min: f64,
        plf_max: f64,
    }

    impl DuctAirstreamModel for ClampedCyclingModel {
        fn on_cycle_sensible_w(&self) -> f64 {
            self.q_on
        }

        fn average_sensible_w(&self, plr: f64) -> f64 {
            plr * self.q_on
        }

        fn average_latent_w(&self, _plr: f64) -> f64 {
            0.0
        }

        fn runtime_fraction(&self, plr: f64) -> f64 {
            linear_plf_runtime_fraction(plr, self.cd, self.plf_min, self.plf_max)
        }

        fn sensible_critical_points(
            &self,
            response: &DuctSensibleResponse,
            out: &mut [f64],
        ) -> Result<usize, HaresError> {
            linear_plf_sensible_critical_points(
                response,
                self.q_on,
                self.cd,
                self.plf_min,
                self.plf_max,
                out,
            )
        }
    }

    #[test]
    fn general_inverse_handles_plf_separation_and_unbalanced_mechanical_crossover() {
        let stage = base_stage();
        let prepared = stage.prepare().unwrap();
        let conditions = base_conditions();
        let model = CyclingModel {
            q_on: 4800.0,
            latent_on: -400.0,
            cd: 0.3,
        };
        let plr_target = 0.35;
        let rtf_target = model.runtime_fraction(plr_target);
        assert!((rtf_target - plr_target).abs() > 1e-3);
        let target = prepared
            .forward(
                &conditions,
                Some(&balanced_context(0.08, 0.04)),
                &operation(
                    plr_target,
                    rtf_target,
                    model.q_on,
                    model.average_sensible_w(plr_target),
                    model.average_latent_w(plr_target),
                ),
            )
            .unwrap()
            .served_sensible_w;
        let outcome = prepared
            .invert_ideal(
                &conditions,
                &balanced_context(0.08, 0.04),
                &model,
                target,
                &[],
            )
            .unwrap();
        let solution = outcome
            .solution
            .expect("PLF separated response must invert");
        assert!(
            (solution.forward.served_sensible_w - target).abs() < 1e-9,
            "PLF separated round-trip residual {}",
            (solution.forward.served_sensible_w - target).abs()
        );
        assert!(
            (solution.part_load_ratio - plr_target).abs() < 1e-6,
            "expected plr {plr_target}, got {}",
            solution.part_load_ratio
        );
        assert!((solution.runtime_fraction - rtf_target).abs() < 1e-6);

        let unbalanced = DuctStepContext {
            raw_infiltration_m3_s: 0.08,
            mechanical_supply_m3_s: 0.06,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction: MechanicalVentilationDirection::Supply,
        };
        let crossing_stage = DuctStage {
            supply_leakage_frac: 0.03,
            return_leakage_frac: 0.33,
            ..base_stage()
        };
        let crossing_prepared = crossing_stage.prepare().unwrap();
        let linear = linear_model(4200.0, -200.0);
        let imbalance_flow =
            (0.33 - 0.03) * crossing_stage.mass_flow_kg_s / conditions.outdoor_air_density_kg_m3;
        let crossover_r = (unbalanced.mechanical_supply_m3_s - unbalanced.mechanical_exhaust_m3_s)
            / imbalance_flow;
        assert!(crossover_r > 0.0 && crossover_r < 1.0);
        for plr_target in [0.3_f64, 0.92_f64] {
            let target = forward_at_plr(
                &crossing_prepared,
                &conditions,
                &unbalanced,
                4200.0,
                -200.0,
                plr_target,
            )
            .served_sensible_w;
            let outcome = crossing_prepared
                .invert_ideal(&conditions, &unbalanced, &linear, target, &[])
                .unwrap();
            let solution = outcome
                .solution
                .expect("unbalanced mechanical response must invert");
            assert!(
                (solution.forward.served_sensible_w - target).abs() < 1e-9,
                "unbalanced round-trip residual {} at plr {plr_target}",
                (solution.forward.served_sensible_w - target).abs()
            );
            assert!(
                (solution.part_load_ratio - plr_target).abs() < 1e-6,
                "unbalanced plr mismatch at {plr_target}: got {}",
                solution.part_load_ratio
            );
            let expected_q = independent_delta_q(
                &crossing_stage,
                &conditions,
                &unbalanced,
                solution.runtime_fraction,
            );
            assert!((solution.forward.duct_infiltration_m3_s - expected_q).abs() < 1e-14);
        }
    }

    #[test]
    fn general_inverse_accepts_breakpoint_limit_with_mechanical_crossover() {
        let stage = DuctStage {
            supply_leakage_frac: 0.03,
            return_leakage_frac: 0.33,
            ..base_stage()
        };
        let prepared = stage.prepare().unwrap();
        let conditions = base_conditions();
        let context = DuctStepContext {
            raw_infiltration_m3_s: 0.08,
            mechanical_supply_m3_s: 0.06,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction: MechanicalVentilationDirection::Supply,
        };
        let model = linear_model(4200.0, -200.0);
        let target_plr = 0.35;
        let target = forward_at_plr(
            &prepared,
            &conditions,
            &context,
            model.full_on_sensible_w,
            model.full_on_latent_w,
            target_plr,
        )
        .served_sensible_w;
        let breakpoints: [f64; 30] = std::array::from_fn(|index| (index + 1) as f64 / 31.0);

        let outcome = prepared
            .invert_ideal(&conditions, &context, &model, target, &breakpoints)
            .expect("the documented breakpoint limit must allow the internal crossover");
        let solution = outcome
            .solution
            .expect("a forward-reachable request at the breakpoint limit must invert");
        assert!((solution.forward.served_sensible_w - target).abs() < 1e-9);
    }

    #[test]
    fn general_inverse_finds_roots_around_narrow_interior_extrema() {
        let context = balanced_context(0.05, 0.0);
        let prepared = high_leakage_stage().prepare().unwrap();

        for (name, conditions, q_on, target_plr) in [
            ("heating peak", cold_duct_zone_conditions(), 5000.0, 0.075),
            ("cooling trough", hot_duct_zone_conditions(), -1000.0, 0.02),
        ] {
            let model = CyclingModel {
                q_on,
                latent_on: 0.0,
                cd: 0.3,
            };
            let target = prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(
                        target_plr,
                        model.runtime_fraction(target_plr),
                        model.q_on,
                        model.average_sensible_w(target_plr),
                        0.0,
                    ),
                )
                .unwrap()
                .served_sensible_w;

            let outcome = prepared
                .invert_ideal(&conditions, &context, &model, target, &[])
                .unwrap();
            let solution = outcome.solution.unwrap_or_else(|| {
                panic!("{name}: a forward-reachable request beyond the endpoint values must invert")
            });
            assert!(
                (solution.forward.served_sensible_w - target).abs() < 1e-9,
                "{name}: round-trip residual {} W",
                (solution.forward.served_sensible_w - target).abs()
            );
            assert!(
                (solution.part_load_ratio - target_plr).abs() < 1e-9,
                "{name}: expected the lowest root {target_plr}, got {}",
                solution.part_load_ratio
            );
        }
    }

    #[test]
    fn general_inverse_finds_endpoint_root_near_response_shape_transition() {
        let prepared = high_leakage_stage().prepare().unwrap();
        let conditions = cold_duct_zone_conditions();
        let context = balanced_context(0.001, 0.0);
        let model = CyclingModel {
            q_on: 1050.0,
            latent_on: 0.0,
            cd: 0.3,
        };
        let delivery_at = |plr| {
            prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(
                        plr,
                        model.runtime_fraction(plr),
                        model.q_on,
                        model.average_sensible_w(plr),
                        0.0,
                    ),
                )
                .unwrap()
                .served_sensible_w
        };
        let target_plr = 0.000001;
        let target = delivery_at(target_plr);
        assert!(
            target > delivery_at(0.0) && delivery_at(0.00001) < 0.0,
            "fixture must cross the request inside the unresolved endpoint scale"
        );
        let outcome = prepared
            .invert_ideal(&conditions, &context, &model, target, &[])
            .unwrap();
        let solution = outcome
            .solution
            .expect("a forward-reachable endpoint request must invert");
        assert!((solution.forward.served_sensible_w - target).abs() < 1e-9);
        assert!(solution.part_load_ratio <= target_plr + 1e-9);

        let unreachable = prepared
            .invert_ideal(&conditions, &context, &model, 1.0, &[])
            .unwrap();
        assert!(unreachable.solution.is_none());
        assert!(
            unreachable.best_delivery_w >= target,
            "the reported reachable peak {} must include the forward-observed delivery {target}",
            unreachable.best_delivery_w
        );
    }

    #[test]
    fn general_inverse_round_trips_across_plf_and_mechanical_regimes() {
        let contexts = [
            balanced_context(0.05, 0.02),
            balanced_context(0.0002, 0.0),
            DuctStepContext {
                raw_infiltration_m3_s: 0.05,
                mechanical_supply_m3_s: 0.06,
                mechanical_exhaust_m3_s: 0.02,
                mechanical_direction: MechanicalVentilationDirection::Supply,
            },
            DuctStepContext {
                raw_infiltration_m3_s: 0.05,
                mechanical_supply_m3_s: 0.02,
                mechanical_exhaust_m3_s: 0.06,
                mechanical_direction: MechanicalVentilationDirection::Exhaust,
            },
        ];

        let return_heavy = DuctStage {
            mass_flow_kg_s: 0.25,
            supply_ua_w_k: 0.0,
            return_ua_w_k: 0.0,
            supply_leakage_frac: 0.02,
            return_leakage_frac: 0.32,
            interzone_mixing_kg_s: 0.0,
        };
        for (stage_name, stage) in [
            ("ordinary", base_stage()),
            ("leaky", high_leakage_stage()),
            ("return_heavy", return_heavy),
        ] {
            let prepared = stage.prepare().unwrap();
            for (season, conditions, q_on) in [
                ("heating", base_conditions(), 5000.0),
                ("cooling", hot_duct_zone_conditions(), -1000.0),
            ] {
                let model = CyclingModel {
                    q_on,
                    latent_on: 0.0,
                    cd: 0.3,
                };
                for (context_index, context) in contexts.iter().enumerate() {
                    for target_plr in [
                        0.001, 0.0001, 0.00001, 0.000001, 0.003, 0.005, 0.01, 0.02, 0.075, 0.2,
                        0.34, 0.6, 0.9, 0.99,
                    ] {
                        let target = prepared
                            .forward(
                                &conditions,
                                Some(context),
                                &operation(
                                    target_plr,
                                    model.runtime_fraction(target_plr),
                                    q_on,
                                    model.average_sensible_w(target_plr),
                                    0.0,
                                ),
                            )
                            .unwrap()
                            .served_sensible_w;
                        let outcome = prepared
                            .invert_ideal(&conditions, context, &model, target, &[])
                            .unwrap();
                        let solution = outcome.solution.unwrap_or_else(|| {
                            panic!(
                                "{stage_name} {season} context {context_index} plr {target_plr}: \
                                 forward-reachable request {target} did not invert"
                            )
                        });
                        assert!(
                            (solution.forward.served_sensible_w - target).abs() < 1e-9,
                            "{stage_name} {season} context {context_index} plr {target_plr}: \
                             residual {} W",
                            solution.forward.served_sensible_w - target
                        );
                        assert!(
                            solution.part_load_ratio <= target_plr + 1e-9,
                            "{stage_name} {season} context {context_index}: selected later root \
                             {} instead of root at or below {target_plr}",
                            solution.part_load_ratio
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn general_inverse_round_trips_near_response_shape_transitions() {
        let prepared = high_leakage_stage().prepare().unwrap();
        for (season, conditions, capacities) in [
            (
                "heating",
                cold_duct_zone_conditions(),
                [1000.0, 1050.0, 1100.0],
            ),
            (
                "cooling",
                hot_duct_zone_conditions(),
                [-900.0, -1000.0, -1100.0],
            ),
        ] {
            for q_on in capacities {
                let model = CyclingModel {
                    q_on,
                    latent_on: 0.0,
                    cd: 0.3,
                };
                for raw_infiltration in [0.000001, 0.0001, 0.001, 0.05] {
                    let context = balanced_context(raw_infiltration, 0.0);
                    for target_plr in [0.000001, 0.0001, 0.01] {
                        let target = prepared
                            .forward(
                                &conditions,
                                Some(&context),
                                &operation(
                                    target_plr,
                                    model.runtime_fraction(target_plr),
                                    q_on,
                                    model.average_sensible_w(target_plr),
                                    0.0,
                                ),
                            )
                            .unwrap()
                            .served_sensible_w;
                        let outcome = prepared
                            .invert_ideal(&conditions, &context, &model, target, &[])
                            .unwrap();
                        let solution = outcome.solution.unwrap_or_else(|| {
                            panic!(
                                "{season} Q_on={q_on} Q_inf={raw_infiltration} \
                                 plr={target_plr}: forward-reachable request {target} did not invert"
                            )
                        });
                        assert!(
                            (solution.forward.served_sensible_w - target).abs() < 1e-9,
                            "{season} Q_on={q_on} Q_inf={raw_infiltration} plr={target_plr}: \
                             residual {} W",
                            solution.forward.served_sensible_w - target
                        );
                        assert!(solution.part_load_ratio <= target_plr + 1e-9);
                    }
                }
            }
        }
    }

    #[test]
    fn general_inverse_round_trips_across_plf_clamp_branches() {
        let return_heavy = DuctStage {
            mass_flow_kg_s: 0.25,
            supply_ua_w_k: 0.0,
            return_ua_w_k: 0.0,
            supply_leakage_frac: 0.02,
            return_leakage_frac: 0.32,
            interzone_mixing_kg_s: 0.0,
        };
        let unbalanced = DuctStepContext {
            raw_infiltration_m3_s: 0.001,
            mechanical_supply_m3_s: 0.06,
            mechanical_exhaust_m3_s: 0.02,
            mechanical_direction: MechanicalVentilationDirection::Supply,
        };
        for (stage_name, stage) in [
            ("leaky", high_leakage_stage()),
            ("return-heavy", return_heavy),
        ] {
            let prepared = stage.prepare().unwrap();
            for (season, conditions, q_on) in [
                ("heating", cold_duct_zone_conditions(), 1050.0),
                ("cooling", hot_duct_zone_conditions(), -1000.0),
            ] {
                for (context_name, context) in [
                    ("balanced", balanced_context(0.001, 0.0)),
                    ("crossover", unbalanced),
                ] {
                    for (cd, plf_min, plf_max) in [
                        (0.0, 0.7, 1.0),
                        (0.3, 0.5, 0.9),
                        (0.8, 0.6, 0.95),
                        (1.0, 0.7, 1.0),
                    ] {
                        let model = ClampedCyclingModel {
                            q_on,
                            cd,
                            plf_min,
                            plf_max,
                        };
                        for target_plr in [0.000001, 0.0001, 0.01, 0.2, 0.5, 0.85, 0.99] {
                            let target = prepared
                                .forward(
                                    &conditions,
                                    Some(&context),
                                    &operation(
                                        target_plr,
                                        model.runtime_fraction(target_plr),
                                        q_on,
                                        model.average_sensible_w(target_plr),
                                        0.0,
                                    ),
                                )
                                .unwrap()
                                .served_sensible_w;
                            let outcome = prepared
                                .invert_ideal(&conditions, &context, &model, target, &[])
                                .unwrap();
                            let solution = outcome.solution.unwrap_or_else(|| {
                                panic!(
                                    "{stage_name} {season} {context_name} cd={cd} \
                                     PLF=[{plf_min}, {plf_max}] plr={target_plr}: \
                                     forward-reachable request {target} did not invert"
                                )
                            });
                            assert!(
                                (solution.forward.served_sensible_w - target).abs() < 1e-9,
                                "{stage_name} {season} {context_name} cd={cd} \
                                 PLF=[{plf_min}, {plf_max}] plr={target_plr}: residual {} W",
                                solution.forward.served_sensible_w - target
                            );
                            assert!(solution.part_load_ratio <= target_plr + 1e-9);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn quadratic_fast_path_handles_zero_infiltration_leakage_and_outdoor_delta() {
        let conditions = base_conditions();
        let q_on = 4000.0;
        let latent_on = 0.0;
        let model = linear_model(q_on, latent_on);
        let plr_target = 0.45;

        let zero_q_inf_stage = DuctStage {
            supply_leakage_frac: 0.10,
            return_leakage_frac: 0.02,
            ..base_stage()
        };
        let zero_q_inf_context = balanced_context(0.0, 0.02);
        let zero_q_inf_prepared = zero_q_inf_stage.prepare().unwrap();
        let zero_q_inf_target = forward_at_plr(
            &zero_q_inf_prepared,
            &conditions,
            &zero_q_inf_context,
            q_on,
            latent_on,
            plr_target,
        )
        .served_sensible_w;
        let zero_q_inf_outcome = zero_q_inf_prepared
            .invert_ideal(
                &conditions,
                &zero_q_inf_context,
                &model,
                zero_q_inf_target,
                &[],
            )
            .unwrap();
        let solution = zero_q_inf_outcome.solution.unwrap();
        assert!((solution.part_load_ratio - plr_target).abs() < 1e-9);
        let expected_linear_flow = solution.part_load_ratio
            * (zero_q_inf_stage.supply_leakage_frac - zero_q_inf_stage.return_leakage_frac).abs()
            * zero_q_inf_stage.mass_flow_kg_s
            / conditions.outdoor_air_density_kg_m3;
        assert!((solution.forward.duct_infiltration_m3_s - expected_linear_flow).abs() < 1e-15);

        let no_leakage_stage = DuctStage {
            supply_leakage_frac: 0.04,
            return_leakage_frac: 0.04,
            ..base_stage()
        };
        let no_leakage_context = balanced_context(0.07, 0.0);
        let no_leakage_prepared = no_leakage_stage.prepare().unwrap();
        let no_leakage_target = forward_at_plr(
            &no_leakage_prepared,
            &conditions,
            &no_leakage_context,
            q_on,
            latent_on,
            plr_target,
        )
        .served_sensible_w;
        let no_leakage_outcome = no_leakage_prepared
            .invert_ideal(
                &conditions,
                &no_leakage_context,
                &model,
                no_leakage_target,
                &[],
            )
            .unwrap();
        let solution = no_leakage_outcome.solution.unwrap();
        assert!((solution.part_load_ratio - plr_target).abs() < 1e-9);
        assert_eq!(solution.forward.duct_infiltration_m3_s, 0.0);

        let zero_outdoor_delta_conditions = DuctConditions {
            outdoor_temp_c: conditions.zone_temp_c,
            ..conditions
        };
        let delta_stage = DuctStage {
            supply_leakage_frac: 0.09,
            return_leakage_frac: 0.03,
            ..base_stage()
        };
        let delta_context = balanced_context(0.07, 0.02);
        let delta_prepared = delta_stage.prepare().unwrap();
        let delta_target = forward_at_plr(
            &delta_prepared,
            &zero_outdoor_delta_conditions,
            &delta_context,
            q_on,
            latent_on,
            0.6,
        )
        .served_sensible_w;
        let delta_outcome = delta_prepared
            .invert_ideal(
                &zero_outdoor_delta_conditions,
                &delta_context,
                &model,
                delta_target,
                &[],
            )
            .unwrap();
        let solution = delta_outcome.solution.unwrap();
        assert!((solution.part_load_ratio - 0.6).abs() < 1e-9);
        assert_eq!(solution.forward.infiltration_sensible_w, 0.0);
    }

    #[test]
    fn concave_stationary_peak_is_exact_and_reports_unreachable_request() {
        let stage = high_leakage_stage();
        let conditions = cold_duct_zone_conditions();
        let context = balanced_context(0.05, 0.0);
        let q_on = 5000.0;
        let model = linear_model(q_on, 0.0);
        let prepared = stage.prepare().unwrap();

        let cp_flow = stage.mass_flow_kg_s * CP;
        let b_s = libm::exp(-stage.supply_ua_w_k / cp_flow);
        let b_r = libm::exp(-stage.return_ua_w_k / cp_flow);
        let k = b_s - stage.supply_leakage_frac;
        let delta = conditions.duct_zone_temp_c - conditions.zone_temp_c;
        let return_factor = (1.0 - b_r) + stage.return_leakage_frac;
        let c_conduction = cp_flow * ((1.0 - b_s) + k * return_factor) * delta;
        let a = k * q_on + c_conduction;
        let k_flow = (stage.supply_leakage_frac - stage.return_leakage_frac).abs()
            * stage.mass_flow_kg_s
            / conditions.outdoor_air_density_kg_m3;
        let b_out = conditions.outdoor_air_density_kg_m3
            * CP
            * (conditions.outdoor_temp_c - conditions.zone_temp_c);
        let q_inf = context.raw_infiltration_m3_s;
        let expected_peak_r =
            (q_inf / k_flow) * (libm::sqrt(b_out * k_flow / (a + b_out * k_flow)) - 1.0);
        assert!(
            expected_peak_r > 0.0 && expected_peak_r < 1.0,
            "test fixture must place the concave peak inside (0, 1), got {expected_peak_r}"
        );
        let peak_forward =
            forward_at_plr(&prepared, &conditions, &context, q_on, 0.0, expected_peak_r);
        let at_peak = prepared
            .invert_ideal(
                &conditions,
                &context,
                &model,
                peak_forward.served_sensible_w,
                &[],
            )
            .unwrap();
        let peak_solution = at_peak.solution.unwrap_or_else(|| {
            panic!("the forward-reachable stationary peak must invert: {at_peak:?}")
        });
        assert!(
            (peak_solution.forward.served_sensible_w - peak_forward.served_sensible_w).abs() < 1e-9
        );
        assert!((peak_solution.part_load_ratio - expected_peak_r).abs() < 1e-9);

        let unreachable_request = peak_forward.served_sensible_w + 500.0;
        let outcome = prepared
            .invert_ideal(&conditions, &context, &model, unreachable_request, &[])
            .unwrap();
        assert!(outcome.solution.is_none());
        assert!(
            (outcome.best_delivery_w - peak_forward.served_sensible_w).abs() < 1e-9,
            "best reachable delivery must be the concave peak"
        );
        let reported_peak = outcome
            .concave_peak_runtime_fraction
            .expect("concave response must report its stationary peak");
        assert!(
            (reported_peak - expected_peak_r).abs() < 1e-12,
            "reported peak {reported_peak} vs expected {expected_peak_r}"
        );
        let reported_peak_delivery = outcome.concave_peak_delivery_w.unwrap();
        assert!(
            (reported_peak_delivery - peak_forward.served_sensible_w).abs() < 1e-9,
            "peak delivery mismatch: {reported_peak_delivery} vs {}",
            peak_forward.served_sensible_w
        );
        let left = forward_at_plr(
            &prepared,
            &conditions,
            &context,
            q_on,
            0.0,
            reported_peak - 0.01,
        )
        .served_sensible_w;
        let right = forward_at_plr(
            &prepared,
            &conditions,
            &context,
            q_on,
            0.0,
            reported_peak + 0.01,
        )
        .served_sensible_w;
        assert!(left < reported_peak_delivery && right < reported_peak_delivery);
    }

    #[test]
    fn affine_er_backup_closes_continuously_and_holds_off_when_inverted() {
        let cold_stage = DuctStage {
            mass_flow_kg_s: 0.3,
            supply_ua_w_k: 60.0,
            return_ua_w_k: 30.0,
            supply_leakage_frac: 0.15,
            return_leakage_frac: 0.10,
            interzone_mixing_kg_s: 0.0,
        };
        let cold_conditions = DuctConditions {
            zone_temp_c: 20.0,
            zone_humidity_ratio: 0.008,
            duct_zone_temp_c: -5.0,
            duct_zone_humidity_ratio: 0.002,
            outdoor_temp_c: -20.0,
            outdoor_humidity_ratio: 0.0005,
            outdoor_air_density_kg_m3: 1.3,
        };
        let context = balanced_context(0.02, 0.0);
        let model = linear_model(2000.0, 0.0);
        let prepared = cold_stage.prepare().unwrap();
        let base_forward = prepared
            .forward(
                &cold_conditions,
                Some(&context),
                &operation(1.0, 1.0, 2000.0, 2000.0, 0.0),
            )
            .unwrap();
        assert!(
            base_forward.served_sensible_w < 0.0,
            "cold-snap fixture must have negative HP-only net delivery, got {}",
            base_forward.served_sensible_w
        );

        let request = 1500.0;
        let outcome = prepared
            .invert_affine_er(&cold_conditions, &context, &model, request, 10_000.0)
            .unwrap();
        assert!(!outcome.held_off);
        assert!(outcome.er_sensible_w > 0.0);
        assert!(
            (outcome.forward.served_sensible_w - request).abs() < 1e-12,
            "affine ER closure residual {} W",
            (outcome.forward.served_sensible_w - request).abs()
        );

        let held_off = prepared
            .invert_affine_er(&cold_conditions, &context, &model, request, 100.0)
            .unwrap();
        assert!(held_off.held_off);
        assert_eq!(held_off.er_sensible_w, 0.0);
        assert!(
            held_off.forward.served_sensible_w < 0.0,
            "hold-off must report the inverted base delivery"
        );

        let mild_stage = base_stage();
        let mild_prepared = mild_stage.prepare().unwrap();
        let mild_model = linear_model(5000.0, 0.0);
        let mild_base = mild_prepared
            .forward(
                &base_conditions(),
                Some(&balanced_context(0.05, 0.02)),
                &operation(1.0, 1.0, 5000.0, 5000.0, 0.0),
            )
            .unwrap();
        assert!(mild_base.served_sensible_w > 0.0);
        let continuity = mild_prepared
            .invert_affine_er(
                &base_conditions(),
                &balanced_context(0.05, 0.02),
                &mild_model,
                mild_base.served_sensible_w,
                10_000.0,
            )
            .unwrap();
        assert!(!continuity.held_off);
        assert_eq!(continuity.er_sensible_w, 0.0);
        assert!((continuity.forward.served_sensible_w - mild_base.served_sensible_w).abs() < 1e-12);
    }

    #[test]
    fn general_inverse_finds_low_plr_root_with_two_interior_extrema() {
        let stage = DuctStage {
            mass_flow_kg_s: 0.25,
            supply_ua_w_k: 0.0,
            return_ua_w_k: 0.0,
            supply_leakage_frac: 0.02,
            return_leakage_frac: 0.32,
            interzone_mixing_kg_s: 0.0,
        };
        let prepared = stage.prepare().unwrap();
        let conditions = hot_duct_zone_conditions();
        let context = balanced_context(0.05, 0.0);
        let model = CyclingModel {
            q_on: -1000.0,
            latent_on: 0.0,
            cd: 0.3,
        };
        let delivery_at = |plr| {
            prepared
                .forward(
                    &conditions,
                    Some(&context),
                    &operation(
                        plr,
                        model.runtime_fraction(plr),
                        model.q_on,
                        model.average_sensible_w(plr),
                        0.0,
                    ),
                )
                .unwrap()
                .served_sensible_w
        };
        let at_zero = delivery_at(0.0);
        let near_zero = delivery_at(1e-6);
        let near_one = delivery_at(1.0 - 1e-6);
        let at_one = delivery_at(1.0);
        assert!(
            near_zero < at_zero && near_one > near_zero && at_one < near_one,
            "fixture must have a trough and peak with decreasing endpoint slopes: \
             {at_zero}, {near_zero}, {near_one}, {at_one}"
        );

        let target_plr = 0.01;
        let target = delivery_at(target_plr);
        let outcome = prepared
            .invert_ideal(&conditions, &context, &model, target, &[])
            .unwrap();
        let solution = outcome
            .solution
            .expect("a forward-reachable low-PLR request must invert");
        assert!((solution.forward.served_sensible_w - target).abs() < 1e-9);
        assert!(solution.part_load_ratio <= target_plr + 1e-9);
    }

    #[test]
    fn rejects_invalid_stage_conditions_and_operations() {
        let bad_stages = [
            DuctStage {
                mass_flow_kg_s: 0.0,
                ..base_stage()
            },
            DuctStage {
                supply_ua_w_k: -1.0,
                ..base_stage()
            },
            DuctStage {
                return_ua_w_k: f64::NAN,
                ..base_stage()
            },
            DuctStage {
                supply_leakage_frac: 1.0,
                ..base_stage()
            },
            DuctStage {
                return_leakage_frac: -0.01,
                ..base_stage()
            },
            DuctStage {
                interzone_mixing_kg_s: -0.1,
                ..base_stage()
            },
            DuctStage {
                supply_leakage_frac: 0.5,
                supply_ua_w_k: 500.0,
                ..base_stage()
            },
        ];
        for stage in bad_stages {
            let err = stage
                .prepare()
                .expect_err("invalid duct stage must fail closed");
            assert!(matches!(err, HaresError::Physics(_)));
        }

        let prepared = base_stage().prepare().unwrap();
        let good_context = balanced_context(0.05, 0.02);
        let good_operation = operation(0.5, 0.5, 1000.0, 500.0, 0.0);
        let bad_conditions = [
            DuctConditions {
                zone_temp_c: f64::NAN,
                ..base_conditions()
            },
            DuctConditions {
                outdoor_humidity_ratio: -0.01,
                ..base_conditions()
            },
            DuctConditions {
                outdoor_air_density_kg_m3: 0.0,
                ..base_conditions()
            },
        ];
        for conditions in bad_conditions {
            let err = prepared
                .forward(&conditions, Some(&good_context), &good_operation)
                .expect_err("invalid conditions must fail closed");
            assert!(matches!(err, HaresError::Physics(_)));
        }
        let bad_operations = [
            operation(1.2, 0.5, 1000.0, 500.0, 0.0),
            operation(0.5, 1.2, 1000.0, 500.0, 0.0),
            operation(0.5, 0.5, f64::INFINITY, 500.0, 0.0),
            operation(0.5, 0.5, 1000.0, f64::NAN, 0.0),
            operation(0.5, 0.5, 1000.0, 500.0, f64::NEG_INFINITY),
        ];
        for op in bad_operations {
            let err = prepared
                .forward(&base_conditions(), Some(&good_context), &op)
                .expect_err("invalid operation must fail closed");
            assert!(matches!(err, HaresError::Physics(_)));
        }
    }

    #[test]
    fn rejects_missing_context_and_invalid_inverse_inputs() {
        let prepared = base_stage().prepare().unwrap();
        let conditions = base_conditions();
        let op = operation(0.5, 0.5, 1000.0, 500.0, 0.0);
        let err = prepared
            .forward(&conditions, None, &op)
            .expect_err("missing context must fail closed");
        assert!(matches!(err, HaresError::Physics(_)));
        let unknown = DuctStepContext {
            mechanical_direction: MechanicalVentilationDirection::Unknown,
            ..balanced_context(0.05, 0.0)
        };
        assert!(prepared.forward(&conditions, Some(&unknown), &op).is_err());

        let bad_contexts = [
            DuctStepContext {
                raw_infiltration_m3_s: -0.1,
                ..balanced_context(0.05, 0.0)
            },
            DuctStepContext {
                mechanical_supply_m3_s: f64::NAN,
                ..balanced_context(0.05, 0.0)
            },
            DuctStepContext {
                mechanical_exhaust_m3_s: -1.0,
                ..balanced_context(0.05, 0.0)
            },
        ];
        for context in bad_contexts {
            assert!(prepared.forward(&conditions, Some(&context), &op).is_err());
        }

        let model = linear_model(4000.0, 0.0);
        let context = balanced_context(0.05, 0.02);
        assert!(
            prepared
                .invert_ideal(&conditions, &context, &model, f64::NAN, &[])
                .is_err()
        );
        assert!(
            prepared
                .invert_ideal(&conditions, &context, &model, 1000.0, &[0.0])
                .is_err()
        );
        assert!(
            prepared
                .invert_ideal(&conditions, &context, &model, 1000.0, &[1.0])
                .is_err()
        );
        assert!(
            prepared
                .invert_ideal(&conditions, &context, &model, 1000.0, &[f64::NAN])
                .is_err()
        );
        assert!(
            prepared
                .invert_ideal(&conditions, &context, &model, 1000.0, &[0.5; 31])
                .is_err()
        );
        assert!(
            prepared
                .invert_ideal(&conditions, &unknown, &model, 1000.0, &[])
                .is_err()
        );
        assert!(
            prepared
                .invert_affine_er(&conditions, &context, &model, 1000.0, -1.0)
                .is_err()
        );
        assert!(
            prepared
                .invert_affine_er(&conditions, &context, &model, f64::NAN, 1000.0)
                .is_err()
        );
    }

    #[test]
    fn partition_root_search_returns_the_lowest_root_before_an_exact_endpoint() {
        let response = |x: f64| (x - 0.25) * (x - 1.0);
        let points = [0.0, 0.5, 1.0];
        let ys = points.map(response);
        let (root, value) =
            find_lowest_partition_root(&points, &ys, 0.0, 1e-12, 1e-12, &mut |x| Ok(response(x)))
                .expect("search succeeds")
                .expect("the response has roots at 0.25 and 1.0");
        assert!(
            (root - 0.25).abs() < 1e-9,
            "the search must return the lower root at 0.25, not the exact endpoint at 1.0; got {root}"
        );
        assert!(value.abs() < 1e-9);
    }

    #[test]
    fn sort_and_dedup_orders_points_and_collapses_near_duplicates() {
        let mut points = [0.5, 0.0, 0.5000000000001, 1.0, 0.25];
        let count = sort_and_dedup(&mut points);
        assert_eq!(count, 4);
        assert_eq!(&points[..count], &[0.0, 0.25, 0.5, 1.0]);
    }

    #[test]
    fn quadratic_plf_critical_points_cover_clamps_saturation_and_degree_eight_extrema() {
        let response = DuctSensibleResponse {
            airstream_scale: 0.9,
            runtime_coefficient: 2600.0,
            infiltration_coefficient: 1300.0,
            raw_infiltration_m3_s: 0.08,
            baseline_supply_m3_s: 0.06,
            baseline_exhaust_m3_s: 0.02,
            duct_imbalance_m3_s: 0.15,
            duct_imbalance_adds_to_supply: true,
        };
        let coefficients = [0.74, 0.4, -0.2];
        let plf_min = 0.78;
        let plf_max = 0.90;
        let g0 = 300.0;
        let g1 = 5000.0;
        let g_r = 400.0;
        let response_at = |plr: f64| -> f64 {
            let raw = quadratic(&coefficients, plr);
            let plf = raw.clamp(plf_min, plf_max);
            let runtime = (plr / plf).clamp(0.0, 1.0);
            let airstream = g0 + g1 * plr + g_r * runtime;
            response.airstream_scale * airstream
                + response.runtime_coefficient * runtime
                + response.infiltration_coefficient * response.delta_q(runtime)
        };

        let mut out = [0.0_f64; 64];
        let count = plf_sensible_critical_points(
            &response,
            coefficients,
            plf_min,
            plf_max,
            &[],
            &|_mid| (g1, g_r),
            &mut out,
        )
        .expect("quadratic PLF solver succeeds");
        let points = &out[..count];
        assert!(
            points.len() >= 5,
            "quadratic PLF response must report clamp, saturation, and extremum points, got {points:?}"
        );
        for &point in points {
            assert!(
                point.is_finite() && point > 0.0 && point < 1.0,
                "critical point must lie strictly inside (0, 1), got {point}"
            );
        }

        // Dense grid extrema must all be covered by an analytic critical point.
        const SAMPLES: usize = 20_000;
        let mut previous = response_at(0.0);
        let mut previous_slope = (response_at(1e-6) - response_at(0.0)) / 1e-6;
        for index in 2..=SAMPLES {
            let x = index as f64 / SAMPLES as f64;
            let y = response_at(x);
            let next_y = response_at((x + 1e-6).min(1.0));
            let slope = (next_y - y) / 1e-6;
            if (previous_slope < 0.0 && slope > 0.0) || (previous_slope > 0.0 && slope < 0.0) {
                let sign_change_x = x - 0.5 / SAMPLES as f64;
                let matched = points
                    .iter()
                    .any(|&point| (point - sign_change_x).abs() <= 2.5 / SAMPLES as f64 + 1e-6);
                assert!(
                    matched,
                    "analytic solver missed a direction change near {sign_change_x}: points={points:?}"
                );
            }
            previous = y;
            previous_slope = slope;
        }
        assert!(previous.is_finite());
    }
}
