//! Defrost control for heat-pump heating: OnDemand (humidity-based) and Timed modes.

use hares_physics::psychrometrics::humidity_ratio_from_twb;
use hares_types::HaresError;
use serde::{Deserialize, Serialize};
use tracing::debug;

use super::constants::{
    DEFAULT_DEFROST_CYCLE_DURATION_S, DEFAULT_DEFROST_TIME_FRACTION,
    DEFROST_CAPACITY_MULTIPLIER_BASE, DEFROST_CAPACITY_UNIT_FACTOR, DEFROST_COIL_TEMP_OFFSET_C,
    DEFROST_COIL_TEMP_SLOPE, DEFROST_EIR_CURVE_TEMP_MIN_C, DEFROST_EIR_TEMP_MODIFIER,
    DEFROST_ENABLE_TEMP_C, DEFROST_EWMA_TAU_S, DEFROST_MIN_DELTA_HUMIDITY_RATIO,
    DEFROST_POWER_MULTIPLIER_NUMERATOR, DEFROST_Q_MULTIPLIER, DEFROST_REFERENCE_TEMP_C,
    DEFROST_TIME_FRACTION_NUMERATOR, FROST_DECAY_CLEAR_TEMP_C, FROST_DECAY_TAU_AT_0C_S,
    FROST_DECAY_TAU_AT_10C_S, MAX_DEFROST_CYCLE_DURATION_S, TIMED_DEFROST_CAP_MULT_BASE,
    TIMED_DEFROST_CAP_MULT_SLOPE, TIMED_DEFROST_PWR_MULT_BASE, TIMED_DEFROST_PWR_MULT_SLOPE,
};

/// Defrost activation / timing strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DefrostControl {
    /// Humidity-based -- defrost fraction computed from outdoor coil moisture
    /// accumulation. More physical but requires humidity data (OCHRE default).
    #[default]
    OnDemand,
    /// Timer-based -- fixed defrost time fraction. Simpler, used by many real
    /// units. Uses different capacity/EIR multiplier equations from DOE-2.
    Timed,
    /// Defrost is disabled. Used for ground-source and water-source heat pumps
    /// where the source-side temperature stays above freezing year-round.
    /// GSHP ground loops are typically at 0–15 °C, well above the frost threshold.
    Disabled,
}

/// How defrost heat is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DefrostStrategy {
    /// Reverse refrigerant cycle (most common in modern heat pumps).
    #[default]
    ReverseCycle,
    /// Resistive heating element.
    Resistive,
}

/// Full defrost configuration including control mode and strategy.
///
/// Embedded in `HeatPumpHeaterConfig` via `#[serde(flatten)]`, following the
/// same pattern as `DuctConfig`. All fields default to the values produced by
/// `DefrostConfig::on_demand(1.0, 0.0)` so that existing configs without
/// defrost keys are unaffected.
///
/// `deny_unknown_fields` is intentionally omitted: serde `flatten` is
/// incompatible with `deny_unknown_fields` on the inner (flattened) struct.
/// Unknown-field rejection is the responsibility of the outer struct
/// (`HeatPumpCommonConfig` / `HeatPumpHeaterConfig`).
/// See <https://serde.rs/attr-flatten.html>.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct DefrostConfig {
    /// Legacy capacity scaling factor applied after defrost multiplier [0..1].
    /// Default 1.0: no additional reduction beyond the defrost multiplier.
    #[serde(
        default = "default_capacity_reduction_factor",
        rename = "defrost_capacity_reduction_factor"
    )]
    pub capacity_reduction_factor: f64,
    /// Additional fixed defrost power draw (W) (legacy/OCHRE field).
    #[serde(default)]
    pub defrost_power_w: f64,
    /// Control mode: OnDemand (humidity-based) or Timed.
    /// Default OnDemand: matches OCHRE default and the previous hardcoded path.
    /// EnergyPlus defaults to Timed, but HARES follows the OCHRE physics-based approach.
    #[serde(default, rename = "defrost_control")]
    pub control: DefrostControl,
    /// Defrost strategy: ReverseCycle or Resistive.
    /// Default ReverseCycle: most common in modern heat pumps.
    /// EnergyPlus I/O Reference `Coil:Heating:DX`: "If this input field is left blank,
    /// the default defrost strategy is reverse-cycle."
    #[serde(default, rename = "defrost_strategy")]
    pub strategy: DefrostStrategy,
    /// For Timed mode: fraction of hour spent in defrost [0..1].
    /// Typical value: 0.058 (~3.5 min/hr). Ignored in OnDemand mode.
    /// EnergyPlus I/O Reference: default 0.058333 (3.5/60).
    /// HARES uses 0.058 (truncated), matching DEFAULT_DEFROST_TIME_FRACTION.
    #[serde(default = "default_defrost_time_fraction")]
    pub defrost_time_fraction: f64,
    /// Maximum OAT for defrost activation [°C].
    /// OCHRE/HARES default: 4.4445°C (≈40°F). EnergyPlus default: 5°C.
    /// HARES follows OCHRE's 40°F threshold.
    #[serde(default = "default_max_oat_defrost_c", rename = "defrost_max_oat_c")]
    pub max_oat_defrost_c: f64,
    /// For ReverseCycle + Timed strategy: optional biquadratic EIR curve coefficients
    /// `[c0, c1, c2, c3, c4, c5]` evaluated at `(wb, db)` with a 15.555°C floor.
    /// `None` means no EIR adjustment (factor = 1.0).
    /// EnergyPlus `Coil:Heating:DX` field: `Defrost Energy Input Ratio Function of
    /// Temperature Curve Name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defrost_eir_coeffs: Option<[f64; 6]>,
    /// For Resistive strategy: rated defrost heater capacity (W).
    /// Must be > 0 when `strategy == Resistive`; zero is valid for ReverseCycle
    /// (the default) since reverse-cycle defrost uses the compressor, not a
    /// dedicated heater.
    #[serde(default)]
    pub resistive_defrost_capacity_w: f64,
    /// Share of the resistive defrost element's output that reaches the zone
    /// [0..1]. The element heats the outdoor coil: the zone share is cabinet
    /// leakage and the remainder is frost-melt loss to the outdoors. Default
    /// 0: the element's heat is all frost-melt loss. Both the continuous and
    /// the discrete defrost paths route the element through the same
    /// [`resistive_defrost_destination`] split.
    #[serde(default)]
    pub resistive_defrost_zone_fraction: f64,
    /// Whether the discrete frost cycle resolves the defrost penalty into
    /// explicit events. Enabled (the default): `evaluate_defrost` feeds only
    /// the frost accumulator and the cycle's phases own the per-step
    /// multipliers, applied exactly once per step, at steps that can resolve
    /// the event (see `DefrostCycleTracker::resolves_event_at`: a step longer
    /// than the cycle duration selects the continuous model there). Disabled
    /// (or above that boundary): the continuous model's average multipliers
    /// apply on every frost-condition step and the cycle tracker stays
    /// dormant.
    #[serde(default = "default_true")]
    pub defrost_discrete_cycle: bool,
}

fn default_true() -> bool {
    true
}

fn default_capacity_reduction_factor() -> f64 {
    1.0
}

fn default_defrost_time_fraction() -> f64 {
    DEFAULT_DEFROST_TIME_FRACTION
}

fn default_max_oat_defrost_c() -> f64 {
    DEFROST_ENABLE_TEMP_C
}

impl DefrostConfig {
    /// Construct a backward-compatible OnDemand config from legacy fields.
    #[must_use]
    pub fn on_demand(capacity_reduction_factor: f64, defrost_power_w: f64) -> Self {
        Self {
            capacity_reduction_factor,
            defrost_power_w,
            control: DefrostControl::OnDemand,
            strategy: DefrostStrategy::ReverseCycle,
            defrost_time_fraction: DEFAULT_DEFROST_TIME_FRACTION,
            max_oat_defrost_c: DEFROST_ENABLE_TEMP_C,
            defrost_eir_coeffs: None,
            resistive_defrost_capacity_w: 0.0,
            resistive_defrost_zone_fraction: 0.0,
            defrost_discrete_cycle: true,
        }
    }

    /// Whether the reverse-cycle defrost EIR curve reads the inlet wet-bulb at
    /// `outdoor_db_c`.
    ///
    /// The EIR curve is evaluated only in the Timed + ReverseCycle branch with
    /// coefficients configured, below `max_oat_defrost_c`, and with a positive
    /// defrost time fraction. Callers use this predicate to compute the inlet
    /// wet-bulb lazily: when it is `false` the defrost model never reads it, so
    /// the iterative psychrometrics call would be wasted work.
    #[must_use]
    pub fn uses_inlet_wet_bulb(&self, outdoor_db_c: f64) -> bool {
        matches!(self.control, DefrostControl::Timed)
            && matches!(self.strategy, DefrostStrategy::ReverseCycle)
            && self.defrost_eir_coeffs.is_some()
            && outdoor_db_c < self.max_oat_defrost_c
            && self.defrost_time_fraction > 0.0
    }

    /// Validate defrost configuration ranges and logical constraints.
    ///
    /// Returns `Err` with a descriptive message for:
    /// - `capacity_reduction_factor` outside [0.0, 1.0]
    /// - `defrost_time_fraction` outside [0.0, 1.0]
    /// - `max_oat_defrost_c` outside [-30.0, 21.0]
    /// - `resistive_defrost_capacity_w` < 0
    /// - `resistive_defrost_zone_fraction` outside [0.0, 1.0]
    /// - `Resistive` strategy with `resistive_defrost_capacity_w == 0.0`
    ///   (a resistive defrost heater with zero capacity is a config error)
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=1.0).contains(&self.capacity_reduction_factor) {
            return Err(format!(
                "defrost_capacity_reduction_factor must be in [0.0, 1.0], got {}",
                self.capacity_reduction_factor
            ));
        }
        if !(0.0..=1.0).contains(&self.defrost_time_fraction) {
            return Err(format!(
                "defrost_time_fraction must be in [0.0, 1.0], got {}",
                self.defrost_time_fraction
            ));
        }
        if !(-30.0..=21.0).contains(&self.max_oat_defrost_c) {
            return Err(format!(
                "defrost_max_oat_c must be in [-30.0, 21.0], got {}",
                self.max_oat_defrost_c
            ));
        }
        if self.resistive_defrost_capacity_w < 0.0 {
            return Err(format!(
                "resistive_defrost_capacity_w must be >= 0, got {}",
                self.resistive_defrost_capacity_w
            ));
        }
        if !(0.0..=1.0).contains(&self.resistive_defrost_zone_fraction) {
            return Err(format!(
                "resistive_defrost_zone_fraction must be in [0.0, 1.0], got {}",
                self.resistive_defrost_zone_fraction
            ));
        }
        if self.strategy == DefrostStrategy::Resistive && self.resistive_defrost_capacity_w == 0.0 {
            return Err(
                "defrost_strategy is Resistive but resistive_defrost_capacity_w is 0.0; \
                 a resistive defrost heater requires a positive rated capacity"
                    .to_string(),
            );
        }
        if let Some(coeffs) = &self.defrost_eir_coeffs {
            for (i, c) in coeffs.iter().enumerate() {
                if !c.is_finite() {
                    return Err(format!("defrost_eir_coeffs[{i}] must be finite, got {c}"));
                }
            }
        }
        Ok(())
    }
}

impl Default for DefrostConfig {
    fn default() -> Self {
        Self::on_demand(1.0, 0.0)
    }
}

/// Discrete defrost cycle state.
///
/// HARES-specific enhancement: models explicit ON/OFF defrost cycling rather than
/// the continuous/fractional approach in EnergyPlus ERM 26.1 — Coils: Single-Speed Electric DX Air Heating Coil — Defrost Operation. The continuous model
/// averages the defrost penalty across each timestep, underestimating peak power draw
/// and overestimating average capacity. The discrete model transitions between frost
/// accumulation and active defrost with distinct capacity/EIR in each phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DefrostCycleState {
    /// Normal heating — frost building on outdoor coil.
    Accumulating,
    /// Defrost cycle active (reverse-cycle or resistive).
    Defrosting,
}

impl DefrostCycleState {
    /// Numeric code for telemetry: 0 = Accumulating, 1 = Defrosting.
    #[must_use]
    pub fn code(self) -> f64 {
        match self {
            Self::Accumulating => 0.0,
            Self::Defrosting => 1.0,
        }
    }
}

impl std::fmt::Display for DefrostCycleState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accumulating => write!(f, "Accumulating"),
            Self::Defrosting => write!(f, "Defrosting"),
        }
    }
}

/// Tracks discrete defrost cycle state for a heat pump.
///
/// The FSM resolves the continuous model's defrost penalty into explicit
/// events with the documented duty: one defrost cycle lasting
/// `cycle_duration_s` fires once per `cycle_duration_s / time_fraction`
/// seconds, so the average time-in-defrost equals the continuous model's
/// time fraction. Frost accumulates at `dt * time_fraction` per step
/// (frost-seconds), so the accumulation phase lasts
/// `cycle_duration_s * (1 - time_fraction) / time_fraction` seconds and the
/// trigger fires at `cycle_duration_s * (1 - time_fraction)` frost-seconds.
/// Source: EnergyPlus ERM 26.1 - Coils: Single-Speed Electric DX Air Heating
/// Coil - Defrost Operation for the continuous model the duty mirrors; the
/// explicit ON/OFF cycle and its EWMA-smoothed trigger are HARES-specific
/// (not from E+ source).
///
/// The tracker resolves its event only at steps the event can hold whole.
/// At a step longer than the event duration the event fills whole steps and
/// the realized duty quantizes upward (1.33x the documented duty at 300 s
/// steps, 2.66x at 900 s, 5.32x at 3600 s, at the defrost probe's duty), so
/// above that boundary the caller selects the continuous model instead:
/// [`Self::resolves_event_at`] reports the regime, and the continuous
/// EnergyPlus ERM 26.1 fractional model, which applies its time-averaged
/// penalty at any timestep, is the coarse-step limit of this extension.
/// See the defrost entry in docs/PHYSICS_DECISIONS.md.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefrostCycleTracker {
    /// Current cycle state.
    pub state: DefrostCycleState,
    /// Accumulated frost proxy: incremented by `dt * time_fraction` each step when
    /// the compressor is running and conditions favor frost. Reset on Defrosting entry.
    pub accumulated_frost_s: f64,
    /// Elapsed time in the current defrost cycle (s). Reset on Accumulating entry.
    pub defrost_elapsed_s: f64,
    /// Target defrost cycle duration (s) (default 210 s = 3.5 min).
    pub cycle_duration_s: f64,
    /// Hard cap on defrost cycle duration (s) (default 600 s = 10 min).
    pub max_defrost_duration_s: f64,
    /// EWMA of defrost `time_fraction` used for the cycle trigger.
    /// Smooths step-to-step fluctuations when OAT oscillates around the defrost
    /// threshold. Persists across the Defrosting -> Accumulating transition so
    /// every cycle's trigger uses the long-run duty: resetting it per event
    /// would re-ramp the threshold each cycle and under-fire the documented
    /// duty.
    #[serde(default)]
    pub ewma_time_fraction: f64,
}

impl DefrostCycleTracker {
    /// Construct a tracker starting in the Accumulating state with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DefrostCycleState::Accumulating,
            accumulated_frost_s: 0.0,
            defrost_elapsed_s: 0.0,
            cycle_duration_s: DEFAULT_DEFROST_CYCLE_DURATION_S,
            max_defrost_duration_s: MAX_DEFROST_CYCLE_DURATION_S,
            ewma_time_fraction: 0.0,
        }
    }

    /// Whether the discrete cycle can resolve its event at this timestep.
    ///
    /// The event lasts `cycle_duration_s` (capped by
    /// `max_defrost_duration_s`, the same duration the Defrosting phase
    /// exits on); a step longer than the event cannot resolve it: the event
    /// occupies whole steps and the realized duty quantizes upward without
    /// bound as the step grows. The boundary is the event duration itself:
    /// at exactly 210 s the event is one whole step and the documented duty
    /// holds. The caller selects the continuous model when this returns
    /// false, so the coarse-step behavior is the continuous model's own:
    /// the EnergyPlus ERM 26.1 fractional defrost model, which applies its
    /// time-averaged penalty at any timestep. The defrost entry in
    /// docs/PHYSICS_DECISIONS.md records the decision and the rejected
    /// pinned-maximum-step alternative.
    #[must_use]
    pub fn resolves_event_at(&self, dt_s: f64) -> bool {
        dt_s <= self.cycle_duration_s.min(self.max_defrost_duration_s)
    }

    /// The tracker advanced by one step, without mutating the receiver. The
    /// committing [`Self::advance`] applies exactly this transition, so a
    /// preview can read the step's post-advance state (the
    /// accumulating-to-defrosting entry included) from the same inputs. Pure.
    pub fn advanced(
        &self,
        dt_s: f64,
        time_fraction: f64,
        conditions_favor_frost: bool,
        outdoor_db_c: f64,
    ) -> crate::Result<Self> {
        let mut next = self.clone();
        next.advance(dt_s, time_fraction, conditions_favor_frost, outdoor_db_c)?;
        Ok(next)
    }

    /// Advance the FSM by one timestep.
    ///
    /// The caller gates this on [`Self::resolves_event_at`]: at a step
    /// longer than the event duration the continuous model owns the
    /// multipliers and the FSM must not advance.
    ///
    /// - `dt_s` -- timestep duration (s)
    /// - `time_fraction` — continuous defrost time fraction from `evaluate_defrost`
    ///   (only meaningful when `conditions_favor_frost` is true)
    /// - `conditions_favor_frost` — true when OAT < max_oat_defrost_c and the
    ///   compressor is running (i.e. `DefrostResult.active` from `evaluate_defrost`)
    /// - `outdoor_db_c` — outdoor dry-bulb temperature [°C]; used for frost
    ///   decay when conditions do not favor frost (preventing spurious defrost
    ///   after seasonal hiatus)
    pub fn advance(
        &mut self,
        dt_s: f64,
        time_fraction: f64,
        conditions_favor_frost: bool,
        outdoor_db_c: f64,
    ) -> crate::Result<()> {
        let frost_before = self.accumulated_frost_s;
        let old_state = self.state;
        match self.state {
            DefrostCycleState::Accumulating => {
                if conditions_favor_frost && time_fraction > 0.0 {
                    // Continuous-time EWMA of time_fraction with τ = 10 min.
                    // Smooths step-to-step fluctuations when OAT oscillates
                    // around the defrost threshold, preventing the inter-defrost
                    // interval from varying wildly between steps.
                    // HARES-specific — EnergyPlus uses instantaneous conditions
                    // in its continuous defrost model (ERM 26.1).
                    let alpha = 1.0 - libm::exp(-dt_s / DEFROST_EWMA_TAU_S);
                    self.ewma_time_fraction =
                        alpha * time_fraction + (1.0 - alpha) * self.ewma_time_fraction;

                    self.accumulated_frost_s += dt_s * time_fraction;
                    // Documented duty: one `cycle_duration_s` defrost per
                    // `cycle_duration_s / ewma_time_fraction` seconds. Frost
                    // accumulates at `ewma_time_fraction` frost-seconds per
                    // second, so the accumulation phase lasts
                    // `cycle_duration_s * (1 - ewma) / ewma` seconds and the
                    // trigger fires at `cycle_duration_s * (1 - ewma)`
                    // frost-seconds.
                    let trigger_frost_s = self.cycle_duration_s * (1.0 - self.ewma_time_fraction);
                    if self.accumulated_frost_s >= trigger_frost_s {
                        self.state = DefrostCycleState::Defrosting;
                        self.defrost_elapsed_s = 0.0;
                    }
                } else if !conditions_favor_frost && outdoor_db_c > FROST_DECAY_CLEAR_TEMP_C {
                    // Exponential frost decay during extended off-periods.
                    // Time constant τ decreases as OAT rises: slower decay near
                    // freezing, faster decay in warm weather. This prevents the
                    // accumulator from holding stale frost values across seasonal
                    // hiatuses that would trigger spurious defrost on the first
                    // heating call.
                    let fraction = (outdoor_db_c / 10.0).clamp(0.0, 1.0);
                    let tau_s = FROST_DECAY_TAU_AT_0C_S
                        - fraction * (FROST_DECAY_TAU_AT_0C_S - FROST_DECAY_TAU_AT_10C_S);
                    self.accumulated_frost_s *= libm::exp(-dt_s / tau_s);
                }
            }
            DefrostCycleState::Defrosting => {
                self.defrost_elapsed_s += dt_s;
                if self.defrost_elapsed_s >= self.cycle_duration_s.min(self.max_defrost_duration_s)
                {
                    self.state = DefrostCycleState::Accumulating;
                    self.accumulated_frost_s = 0.0;
                    self.defrost_elapsed_s = 0.0;
                }
            }
        }

        // State bounds (frost non-negative, EWMA fraction in [0, 1]) and the
        // warm-period frost decay guard run in every build profile: state
        // corruption here silently corrupts the defrost model.
        {
            if self.accumulated_frost_s < 0.0 {
                return Err(HaresError::InvariantViolation {
                    check_name: "defrost_accumulated_frost_negative".to_string(),
                    value: self.accumulated_frost_s,
                    tolerance: 0.0,
                });
            }
            if !(0.0..=1.0).contains(&self.ewma_time_fraction) {
                return Err(HaresError::InvariantViolation {
                    check_name: "defrost_ewma_time_fraction_bounds".to_string(),
                    value: self.ewma_time_fraction,
                    tolerance: 0.0,
                });
            }
            // When OAT exceeds the defrost-enable temperature, accumulated frost
            // must not have increased during this advance call (it should hold
            // steady or decay). This guards against stale frost accumulation during
            // warm off-periods.
            if outdoor_db_c >= DEFROST_ENABLE_TEMP_C
                && !conditions_favor_frost
                && frost_before < self.accumulated_frost_s - 1e-12
            {
                return Err(HaresError::InvariantViolation {
                    check_name: "defrost_frost_increased_when_warm".to_string(),
                    value: self.accumulated_frost_s,
                    tolerance: frost_before,
                });
            }
        }

        #[cfg(feature = "observe")]
        {
            if (frost_before - self.accumulated_frost_s).abs() > 1e-12 || conditions_favor_frost {
                tracing::debug!(
                    frost_before,
                    frost_after = self.accumulated_frost_s,
                    outdoor_db_c,
                    conditions_favor_frost,
                    time_fraction,
                    ewma_time_fraction = self.ewma_time_fraction,
                    "defrost frost accumulation change",
                );
            }
        }

        if old_state != self.state {
            debug!(
                old = %old_state,
                new = %self.state,
                frost_s = self.accumulated_frost_s,
                "defrost FSM state transition"
            );
        }

        Ok(())
    }

    /// Whether the compressor should suppress heating output this step.
    /// During Defrosting, zone capacity is zero (ReverseCycle) or resistive-only.
    #[must_use]
    pub fn is_defrosting(&self) -> bool {
        self.state == DefrostCycleState::Defrosting
    }
}

impl Default for DefrostCycleTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Destination split for resistive-defrost element heat.
///
/// The element heats the outdoor coil: only `zone_fraction` of its output
/// reaches the zone (cabinet leakage) and the remainder is frost-melt loss
/// to the outdoors. Both the continuous and the discrete defrost paths route
/// the element through this one split so the two paths agree on the
/// destination. Returns `(zone_w, melt_loss_w)`.
pub fn resistive_defrost_destination(element_w: f64, zone_fraction: f64) -> (f64, f64) {
    let zone = zone_fraction.clamp(0.0, 1.0);
    (element_w * zone, element_w * (1.0 - zone))
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefrostResult {
    pub active: bool,
    pub time_fraction: f64,
    pub capacity_multiplier: f64,
    pub power_multiplier: f64,
    pub q_defrost_w: f64,
    pub extra_power_w: f64,
}

impl DefrostResult {
    pub(crate) fn inactive() -> Self {
        Self {
            active: false,
            capacity_multiplier: 1.0,
            power_multiplier: 1.0,
            ..Self::default()
        }
    }
}

/// Weather- and rating-driven defrost state for one step, independent of the
/// step's compressor capacity and runtime fraction.
///
/// [`evaluate_defrost_weather`] computes it from the outdoor psychrometrics,
/// the defrost configuration, and the heat pump's rated capacity only. The
/// capacity-dependent `q_defrost_w` (for the resistive strategy) and
/// `extra_power_w` are composed at the call site through [`Self::resolve`].
/// The committing `step_inner` evaluates it once and threads the value into
/// the discrete-cycle advance and `compute_step`; the pure staging and
/// interlock previews recompute it through the same function, so every
/// consumer reads one frost state and the psychrometric solve runs at most
/// once per evaluation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DefrostWeatherEval {
    /// Whether defrost conditions hold: outdoor below the activation threshold
    /// and a positive rated capacity. The caller gates this on the compressor
    /// actually running.
    pub(crate) active: bool,
    /// Fraction of the step spent in defrost.
    pub(crate) time_fraction: f64,
    /// Capacity multiplier from the defrost penalty.
    pub(crate) capacity_multiplier: f64,
    /// Power multiplier from the defrost penalty.
    pub(crate) power_multiplier: f64,
    /// Melt term at the rated capacity [W]. Reverse-cycle capacity subtracts
    /// this term; a resistive element's negative zone share is composed
    /// separately from compressor capacity.
    pub(crate) q_defrost_w: f64,
    /// Runtime-scaled defrost power at unit runtime fraction [W].
    pub(crate) runtime_scaled_power_w: f64,
    /// Fixed configured defrost power term [W], not scaled by runtime.
    pub(crate) fixed_power_w: f64,
}

impl DefrostWeatherEval {
    /// The no-defrost state: inactive with neutral multipliers.
    pub(crate) fn inactive() -> Self {
        Self {
            active: false,
            time_fraction: 0.0,
            capacity_multiplier: 1.0,
            power_multiplier: 1.0,
            q_defrost_w: 0.0,
            runtime_scaled_power_w: 0.0,
            fixed_power_w: 0.0,
        }
    }

    /// Defrost electric draw at the supplied compressor runtime fraction.
    /// Kept available even when current weather no longer activates defrost:
    /// an already-running discrete event still consumes this power while its
    /// elapsed-time phase completes. Pure.
    pub(crate) fn power_at_runtime(&self, runtime_fraction: f64) -> f64 {
        self.runtime_scaled_power_w * runtime_fraction + self.fixed_power_w
    }

    /// Compose the capacity- and runtime-dependent [`DefrostResult`] from this
    /// weather evaluation. `current_capacity_w` is the compressor's delivered
    /// heating capacity this step; a non-positive value means the compressor
    /// is not running, so defrost is inactive. Pure.
    pub(crate) fn resolve(
        &self,
        config: &DefrostConfig,
        current_capacity_w: f64,
        runtime_fraction: f64,
    ) -> DefrostResult {
        if !self.active || current_capacity_w <= 0.0 {
            return DefrostResult::inactive();
        }
        // The resistive element's zone share scales with the runtime fraction
        // in both Timed and OnDemand control modes, so its melt term is
        // recomposed here; reverse-cycle melt terms depend only on weather and
        // rated capacity.
        let q_defrost_w = if config.strategy == DefrostStrategy::Resistive {
            let (zone_w, _) = resistive_defrost_destination(
                config.resistive_defrost_capacity_w * self.time_fraction * runtime_fraction,
                config.resistive_defrost_zone_fraction,
            );
            if zone_w > 0.0 { -zone_w } else { 0.0 }
        } else {
            self.q_defrost_w
        };
        DefrostResult {
            active: true,
            time_fraction: self.time_fraction,
            capacity_multiplier: self.capacity_multiplier,
            power_multiplier: self.power_multiplier,
            q_defrost_w,
            extra_power_w: self.power_at_runtime(runtime_fraction),
        }
    }
}

/// Per-step weather and capacity inputs to [`evaluate_defrost`], grouped so
/// the stateless defrost model's signature stays readable.
#[derive(Clone, Copy, Debug)]
pub struct DefrostInputs {
    /// Outdoor dry-bulb temperature [°C].
    pub outdoor_db_c: f64,
    /// Outdoor humidity ratio [kg/kg].
    pub outdoor_humidity_ratio: f64,
    /// Outdoor air pressure (Pa).
    pub pressure_pa: f64,
    /// Indoor inlet wet-bulb temperature [°C]; used for the optional
    /// biquadratic EIR curve in Timed + ReverseCycle mode. `None` is valid
    /// whenever [`DefrostConfig::uses_inlet_wet_bulb`] is `false`; when the
    /// predicate holds the curve needs it and a missing value fails closed.
    pub inlet_wb_c: Option<f64>,
    /// Heat pump rated (maximum) heating capacity (W).
    pub rated_capacity_w: f64,
    /// Current operating heating capacity (W).
    pub current_capacity_w: f64,
    /// Compressor runtime fraction [0..1]; scales timed defrost power
    /// proportionally with compressor operation.
    pub runtime_fraction: f64,
}

fn missing_inlet_wet_bulb_error() -> HaresError {
    HaresError::Equipment(
        "defrost: the Timed reverse-cycle EIR curve requires the inlet wet-bulb, but none was \
         supplied"
            .to_string(),
    )
}

/// Evaluate defrost adjustments for the current timestep.
///
/// The per-step inputs are the fields of [`DefrostInputs`]; see that type
/// for units and semantics. When [`DefrostConfig::uses_inlet_wet_bulb`] holds
/// the reverse-cycle EIR curve needs `inlet_wb_c`; a missing value is an error
/// rather than a silently substituted default. When the predicate is `false`
/// the wet-bulb is never read and `None` is the expected input.
pub fn evaluate_defrost(
    config: &DefrostConfig,
    inputs: DefrostInputs,
) -> crate::Result<DefrostResult> {
    let weather = evaluate_defrost_weather(config, inputs, false)?;
    Ok(weather.resolve(config, inputs.current_capacity_w, inputs.runtime_fraction))
}

/// Evaluate the weather- and rating-driven defrost state for a step.
///
/// [`DefrostWeatherEval`] carries everything that does not depend on the
/// step's compressor capacity or runtime fraction; [`evaluate_defrost`]
/// composes the full [`DefrostResult`] from it. The psychrometric solve runs
/// here exactly once, so callers that need both the frost state and the
/// capacity-dependent result share one evaluation. `continuing_discrete_event`
/// retains the power terms when weather turns inactive during an active event;
/// ordinary inactive weather still returns before the psychrometric solve.
pub(crate) fn evaluate_defrost_weather(
    config: &DefrostConfig,
    inputs: DefrostInputs,
    continuing_discrete_event: bool,
) -> crate::Result<DefrostWeatherEval> {
    let DefrostInputs {
        outdoor_db_c,
        outdoor_humidity_ratio,
        pressure_pa,
        inlet_wb_c,
        rated_capacity_w,
        ..
    } = inputs;
    if config.uses_inlet_wet_bulb(outdoor_db_c) && inlet_wb_c.is_none() {
        return Err(missing_inlet_wet_bulb_error());
    }
    let active = outdoor_db_c < config.max_oat_defrost_c;
    if rated_capacity_w <= 0.0 || (!active && !continuing_discrete_event) {
        return Ok(DefrostWeatherEval::inactive());
    }

    // Shared coil temperature and delta-humidity computation used by both modes.
    let coil_out_temp_c = DEFROST_COIL_TEMP_SLOPE * outdoor_db_c + DEFROST_COIL_TEMP_OFFSET_C;
    let omega_sat_coil = humidity_ratio_from_twb(coil_out_temp_c, coil_out_temp_c, pressure_pa);
    let delta_omega =
        (outdoor_humidity_ratio - omega_sat_coil).max(DEFROST_MIN_DELTA_HUMIDITY_RATIO);

    match config.control {
        DefrostControl::OnDemand => {
            let time_fraction =
                (1.0 / (1.0 + DEFROST_TIME_FRACTION_NUMERATOR / delta_omega)).clamp(0.0, 1.0);
            let capacity_multiplier =
                (DEFROST_CAPACITY_MULTIPLIER_BASE * (1.0 - time_fraction)).clamp(0.0, 1.0);
            // power_multiplier is a fixed ratio (≈1.09) intentionally > 1.0 in the
            // OCHRE-derived OnDemand model; it is not subject to the negative-value
            // defect and must not be clamped.
            let power_multiplier =
                DEFROST_POWER_MULTIPLIER_NUMERATOR / DEFROST_CAPACITY_MULTIPLIER_BASE;

            let (q_defrost_w, runtime_scaled_power_w) = match config.strategy {
                DefrostStrategy::ReverseCycle => {
                    let q = DEFROST_Q_MULTIPLIER
                        * time_fraction
                        * (DEFROST_REFERENCE_TEMP_C - outdoor_db_c)
                        * (rated_capacity_w / DEFROST_CAPACITY_UNIT_FACTOR);

                    // EnergyPlus DXCoils.cc:11354, 11501: the reverse-cycle defrost draw
                    // is `DefrostEIRTempModFac * (RatedCap / 1.01667) * FractionalDefrostTime`
                    // and is later scaled by the compressor runtime fraction.
                    let power = DEFROST_EIR_TEMP_MODIFIER
                        * (rated_capacity_w / DEFROST_CAPACITY_UNIT_FACTOR)
                        * time_fraction;
                    (q, power)
                }
                DefrostStrategy::Resistive => {
                    // EnergyPlus DXCoils.cc:11355-11357, 11501: resistive defrost
                    // has zero reverse-cycle melt load and draws
                    // `DefrostCapacity * FractionalDefrostTime * RTF` regardless of
                    // Timed vs OnDemand control. HARES splits the element's output
                    // through `resistive_defrost_destination`; negative q_defrost_w
                    // carries the cabinet-leakage zone share to the separate
                    // resistive-delivery path (recomposed with RTF in `resolve`).
                    let (zone_w, _) = resistive_defrost_destination(
                        config.resistive_defrost_capacity_w * time_fraction,
                        config.resistive_defrost_zone_fraction,
                    );
                    let q = if zone_w > 0.0 { -zone_w } else { 0.0 };
                    (q, config.resistive_defrost_capacity_w * time_fraction)
                }
            };

            Ok(DefrostWeatherEval {
                active,
                time_fraction,
                capacity_multiplier,
                power_multiplier,
                q_defrost_w,
                runtime_scaled_power_w,
                fixed_power_w: config.defrost_power_w,
            })
        }

        DefrostControl::Disabled => Ok(DefrostWeatherEval::inactive()),

        DefrostControl::Timed => {
            let time_fraction = config.defrost_time_fraction;
            if time_fraction <= 0.0 {
                return Ok(DefrostWeatherEval::inactive());
            }

            // Timed mode multipliers from EnergyPlus / DOE-2.
            // Clamped to [0.0, 1.0]: high delta_omega can drive the linear equations
            // below zero, which is physically impossible (negative capacity / power).
            let capacity_multiplier = (TIMED_DEFROST_CAP_MULT_BASE
                - TIMED_DEFROST_CAP_MULT_SLOPE * delta_omega)
                .clamp(0.0, 1.0);
            let power_multiplier = (TIMED_DEFROST_PWR_MULT_BASE
                - TIMED_DEFROST_PWR_MULT_SLOPE * delta_omega)
                .clamp(0.0, 1.0);

            let (q_defrost_w, runtime_scaled_power_w) = match config.strategy {
                DefrostStrategy::ReverseCycle => {
                    let q = 0.01
                        * time_fraction
                        * (DEFROST_REFERENCE_TEMP_C - outdoor_db_c)
                        * (rated_capacity_w / DEFROST_CAPACITY_UNIT_FACTOR);

                    let defrost_eir = match config.defrost_eir_coeffs {
                        Some(c) if config.uses_inlet_wet_bulb(outdoor_db_c) => {
                            let inlet_wb_c = inlet_wb_c.ok_or_else(missing_inlet_wet_bulb_error)?;
                            let wb = inlet_wb_c.max(DEFROST_EIR_CURVE_TEMP_MIN_C);
                            let db = outdoor_db_c.max(DEFROST_EIR_CURVE_TEMP_MIN_C);
                            c[0] + c[1] * wb
                                + c[2] * wb * wb
                                + c[3] * db
                                + c[4] * wb * db
                                + c[5] * db * db
                        }
                        _ => 1.0,
                    };

                    let power = defrost_eir
                        * (rated_capacity_w / DEFROST_CAPACITY_UNIT_FACTOR)
                        * time_fraction;
                    (q, power)
                }
                DefrostStrategy::Resistive => {
                    // The element heats the outdoor coil; the configured zone
                    // fraction is cabinet leakage. A negative q_defrost_w
                    // carries the zone share to the heater's separate
                    // resistive-delivery path; the remainder is frost-melt
                    // loss. The zone share scales with the runtime fraction
                    // and is recomposed in `resolve`.
                    let (zone_w, _) = resistive_defrost_destination(
                        config.resistive_defrost_capacity_w * time_fraction,
                        config.resistive_defrost_zone_fraction,
                    );
                    let q = if zone_w > 0.0 { -zone_w } else { 0.0 };
                    (q, config.resistive_defrost_capacity_w * time_fraction)
                }
            };

            Ok(DefrostWeatherEval {
                active,
                time_fraction,
                capacity_multiplier,
                power_multiplier,
                q_defrost_w,
                runtime_scaled_power_w,
                fixed_power_w: config.defrost_power_w * time_fraction,
            })
        }
    }
}

#[cfg(test)]
mod defrost_tests {
    use super::*;

    const P_PA: f64 = 101_325.0;

    fn on_demand_config() -> DefrostConfig {
        DefrostConfig::on_demand(1.0, 0.0)
    }

    fn timed_config() -> DefrostConfig {
        DefrostConfig {
            capacity_reduction_factor: 1.0,
            defrost_power_w: 0.0,
            control: DefrostControl::Timed,
            strategy: DefrostStrategy::ReverseCycle,
            defrost_time_fraction: DEFAULT_DEFROST_TIME_FRACTION,
            max_oat_defrost_c: DEFROST_ENABLE_TEMP_C,
            defrost_eir_coeffs: None,
            resistive_defrost_capacity_w: 0.0,
            resistive_defrost_zone_fraction: 0.0,
            defrost_discrete_cycle: true,
        }
    }

    /// Test wrapper around [`super::evaluate_defrost`]: every input here supplies
    /// the inlet wet-bulb whenever its configuration requires it, so the
    /// evaluation is infallible and unwrapping keeps the call sites unchanged.
    /// The fail-closed path is exercised against `super::evaluate_defrost`
    /// directly.
    fn evaluate_defrost(config: &DefrostConfig, inputs: DefrostInputs) -> DefrostResult {
        super::evaluate_defrost(config, inputs)
            .expect("test inputs supply every defrost input the configuration requires")
    }

    /// Test 1: OnDemand mode is unchanged from current HARES implementation.
    #[test]
    fn on_demand_regression() {
        let cfg = on_demand_config();
        // Conditions that previously produced an active defrost result.
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active, "OnDemand must be active below threshold");
        assert!(
            result.time_fraction > 0.0 && result.time_fraction < 1.0,
            "time_fraction must be in (0, 1)"
        );
        assert!(
            result.capacity_multiplier > 0.0 && result.capacity_multiplier < 1.0,
            "capacity_multiplier must be in (0, 1)"
        );
        assert!(result.q_defrost_w >= 0.0, "q_defrost must be non-negative");
        assert!(
            result.extra_power_w >= 0.0,
            "extra_power must be non-negative"
        );
        // power_multiplier is constant in OnDemand mode.
        let expected_pwr = DEFROST_POWER_MULTIPLIER_NUMERATOR / DEFROST_CAPACITY_MULTIPLIER_BASE;
        assert!(
            (result.power_multiplier - expected_pwr).abs() < 1e-12,
            "power_multiplier {:.6} != expected {expected_pwr:.6}",
            result.power_multiplier
        );
    }

    /// OnDemand defrost extra power follows the EnergyPlus `DXCoils.cc:11367,
    /// 11514` equation `0.1528 * (rated / 1.01667) * time_fraction * RTF`
    /// instead of the pre-fix post-defrost-capacity form. The quantitative
    /// anchor is a 10 kW ASHP at -10 C and 80% relative humidity: the
    /// saturated-load draw is 42.2691208782 W and the 3.0 kW (RTF 0.6714)
    /// draw is 28.38 W.
    #[test]
    fn on_demand_extra_power_matches_energyplus_with_runtime_fraction() {
        // Humidity ratio at -10 C and 80% relative humidity.
        let psat = hares_physics::psychrometrics::saturation_pressure_pa(-10.0);
        let rh = 0.8;
        let w = hares_physics::psychrometrics::EPSILON * rh * psat / (P_PA - rh * psat);

        let cfg = on_demand_config();
        let inputs = |runtime_fraction: f64| DefrostInputs {
            outdoor_db_c: -10.0,
            outdoor_humidity_ratio: w,
            pressure_pa: P_PA,
            inlet_wb_c: None,
            rated_capacity_w: 10_000.0,
            current_capacity_w: 5_886.0,
            runtime_fraction,
        };

        let saturated = evaluate_defrost(&cfg, inputs(1.0));
        let expected = DEFROST_EIR_TEMP_MODIFIER
            * (10_000.0 / DEFROST_CAPACITY_UNIT_FACTOR)
            * saturated.time_fraction;
        assert!(
            (saturated.extra_power_w - expected).abs() < 1e-9,
            "saturated defrost power {:.12} != EnergyPlus {expected:.12}",
            saturated.extra_power_w
        );
        assert!(
            (saturated.extra_power_w - 42.269_120_878_2).abs() < 1e-6,
            "saturated defrost power must hit the anchor 42.2691208782 W, got {:.12}",
            saturated.extra_power_w
        );

        let part_load = evaluate_defrost(&cfg, inputs(0.6714));
        let expected_part = DEFROST_EIR_TEMP_MODIFIER
            * (10_000.0 / DEFROST_CAPACITY_UNIT_FACTOR)
            * part_load.time_fraction
            * 0.6714;
        assert!(
            (part_load.extra_power_w - expected_part).abs() < 1e-9,
            "part-load defrost power {:.12} != EnergyPlus {expected_part:.12}",
            part_load.extra_power_w
        );
        assert!(
            (part_load.extra_power_w - 28.38).abs() < 1e-2,
            "part-load defrost power must hit the anchor 28.38 W, got {:.12}",
            part_load.extra_power_w
        );

        // The pre-fix formula scaled by the post-defrost capacity instead of
        // the rated capacity and ignored the runtime fraction, under-reporting
        // the draw. The saturated case pins the gap.
        let post_defrost_cap_w =
            (5_886.0 * saturated.capacity_multiplier - saturated.q_defrost_w).max(0.0);
        let pre_fix = DEFROST_EIR_TEMP_MODIFIER
            * (post_defrost_cap_w / DEFROST_CAPACITY_UNIT_FACTOR)
            * saturated.time_fraction;
        assert!(
            saturated.extra_power_w > pre_fix * 1.5,
            "the fix must roughly double the saturated draw: {:.4} W vs pre-fix {pre_fix:.4} W",
            saturated.extra_power_w
        );
    }

    /// Test 2: Timed mode produces correct capacity multiplier.
    #[test]
    fn timed_capacity_multiplier_correct() {
        let cfg = timed_config();
        // At OAT = 0°C with a specific humidity ratio, verify the multiplier formula.
        let outdoor_hr = 0.005_f64;
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: outdoor_hr,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);

        // Recompute expected value.
        let coil_t = DEFROST_COIL_TEMP_SLOPE * 0.0 + DEFROST_COIL_TEMP_OFFSET_C;
        let omega_sat = humidity_ratio_from_twb(coil_t, coil_t, P_PA);
        let dw = (outdoor_hr - omega_sat).max(DEFROST_MIN_DELTA_HUMIDITY_RATIO);
        let expected_cap = TIMED_DEFROST_CAP_MULT_BASE - TIMED_DEFROST_CAP_MULT_SLOPE * dw;
        assert!(
            (result.capacity_multiplier - expected_cap).abs() < 1e-12,
            "capacity_multiplier {:.8} != expected {expected_cap:.8}",
            result.capacity_multiplier
        );
    }

    /// Test 3: Timed mode produces correct power multiplier.
    #[test]
    fn timed_power_multiplier_correct() {
        let cfg = timed_config();
        let outdoor_hr = 0.005_f64;
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: outdoor_hr,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);

        let coil_t = DEFROST_COIL_TEMP_SLOPE * 0.0 + DEFROST_COIL_TEMP_OFFSET_C;
        let omega_sat = humidity_ratio_from_twb(coil_t, coil_t, P_PA);
        let dw = (outdoor_hr - omega_sat).max(DEFROST_MIN_DELTA_HUMIDITY_RATIO);
        let expected_pwr = TIMED_DEFROST_PWR_MULT_BASE - TIMED_DEFROST_PWR_MULT_SLOPE * dw;
        assert!(
            (result.power_multiplier - expected_pwr).abs() < 1e-12,
            "power_multiplier {:.8} != expected {expected_pwr:.8}",
            result.power_multiplier
        );
    }

    /// Test 4: Timed and OnDemand yield different results for the same conditions.
    #[test]
    fn timed_vs_on_demand_differ() {
        let od = on_demand_config();
        let td = timed_config();
        let r_od = evaluate_defrost(
            &od,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        let r_td = evaluate_defrost(
            &td,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        // The formulas differ -- at minimum the capacity multiplier must differ.
        assert!(
            (r_od.capacity_multiplier - r_td.capacity_multiplier).abs() > 1e-6,
            "OnDemand and Timed capacity multipliers should differ"
        );
    }

    /// Test 5: Above max_oat_defrost, neither mode activates.
    #[test]
    fn no_defrost_above_max_oat() {
        for cfg in [on_demand_config(), timed_config()] {
            let result = evaluate_defrost(
                &cfg,
                DefrostInputs {
                    outdoor_db_c: cfg.max_oat_defrost_c + 1.0,
                    outdoor_humidity_ratio: 0.005,
                    pressure_pa: P_PA,
                    inlet_wb_c: Some(10.0),
                    rated_capacity_w: 8_000.0,
                    current_capacity_w: 6_000.0,
                    runtime_fraction: 1.0,
                },
            );
            assert!(
                !result.active,
                "{:?} must be inactive above max_oat_defrost_c",
                cfg.control
            );
            assert_eq!(result.capacity_multiplier, 1.0);
            assert_eq!(result.power_multiplier, 1.0);
        }
    }

    /// Test 6: ReverseCycle strategy -- q_defrost and extra_power are positive.
    #[test]
    fn reverse_cycle_q_defrost_and_power() {
        let cfg = timed_config(); // ReverseCycle by default
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        assert!(
            result.q_defrost_w > 0.0,
            "ReverseCycle must produce positive q_defrost"
        );
        assert!(
            result.extra_power_w > 0.0,
            "ReverseCycle must produce positive extra_power"
        );
    }

    /// Test 7: Resistive strategy -- q_defrost = 0, power from heater capacity.
    #[test]
    fn resistive_strategy_no_reverse_cycle_load() {
        let cfg = DefrostConfig {
            strategy: DefrostStrategy::Resistive,
            resistive_defrost_capacity_w: 1_000.0,
            ..timed_config()
        };
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        assert_eq!(
            result.q_defrost_w, 0.0,
            "Resistive must have zero q_defrost"
        );
        let expected_power = 1_000.0 * DEFAULT_DEFROST_TIME_FRACTION * 1.0; // rtf=1.0, defrost_power_w=0
        assert!(
            (result.extra_power_w - expected_power).abs() < 1e-9,
            "Resistive extra_power {:.6} != expected {expected_power:.6}",
            result.extra_power_w
        );
    }

    /// Test 8: Defrost EIR curve is evaluated with 15.555°C floor on inputs.
    #[test]
    fn defrost_eir_curve_with_floor_clipping() {
        // Constant-1.0 curve: c0=1, others=0 → EIR always 1.0 regardless of temp
        let constant_one = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let cfg_flat = DefrostConfig {
            defrost_eir_coeffs: Some(constant_one),
            ..timed_config()
        };
        // A non-trivial curve: purely wb-linear, c1=1 → EIR = wb (floored at 15.555)
        let linear_wb = [0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        let cfg_linear = DefrostConfig {
            defrost_eir_coeffs: Some(linear_wb),
            ..timed_config()
        };

        // With inlet_wb = 5°C < 15.555 → clamped to 15.555.
        let r_flat = evaluate_defrost(
            &cfg_flat,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(5.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        let r_linear = evaluate_defrost(
            &cfg_linear,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(5.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );

        assert!(r_flat.active && r_linear.active);
        // linear curve EIR = floored wb = 15.555; flat EIR = 1.0
        // power_linear / power_flat should be ≈ 15.555
        let ratio = r_linear.extra_power_w / r_flat.extra_power_w;
        assert!(
            (ratio - DEFROST_EIR_CURVE_TEMP_MIN_C).abs() < 1e-6,
            "EIR curve ratio {ratio:.6} != expected {DEFROST_EIR_CURVE_TEMP_MIN_C}"
        );
    }

    /// Test 9: Runtime fraction scales defrost power proportionally.
    #[test]
    fn runtime_fraction_scales_defrost_power() {
        let cfg = timed_config();
        let r_full = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        let r_half = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 0.5,
            },
        );
        assert!(r_full.active && r_half.active);
        let ratio = r_half.extra_power_w / r_full.extra_power_w;
        assert!(
            (ratio - 0.5).abs() < 1e-9,
            "defrost power ratio {ratio:.6} != 0.5 for half runtime fraction"
        );
    }

    /// Test 10: time_fraction = 0 in Timed mode → inactive result.
    #[test]
    fn timed_zero_time_fraction_is_inactive() {
        let cfg = DefrostConfig {
            defrost_time_fraction: 0.0,
            ..timed_config()
        };
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: -5.0,
                outdoor_humidity_ratio: 0.005,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 8_000.0,
                current_capacity_w: 6_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(!result.active, "time_fraction=0 must yield inactive result");
    }

    /// Test 11: Very cold OAT (-20°C) -- both modes produce finite, reasonable values.
    #[test]
    fn very_cold_oat_produces_finite_values() {
        for cfg in [on_demand_config(), timed_config()] {
            let result = evaluate_defrost(
                &cfg,
                DefrostInputs {
                    outdoor_db_c: -20.0,
                    outdoor_humidity_ratio: 0.0005,
                    pressure_pa: P_PA,
                    inlet_wb_c: Some(10.0),
                    rated_capacity_w: 10_000.0,
                    current_capacity_w: 8_000.0,
                    runtime_fraction: 1.0,
                },
            );
            assert!(result.active, "{:?} must be active at -20°C", cfg.control);
            assert!(
                result.capacity_multiplier.is_finite(),
                "capacity_multiplier must be finite at -20°C"
            );
            assert!(
                result.power_multiplier.is_finite(),
                "power_multiplier must be finite at -20°C"
            );
            assert!(
                result.q_defrost_w.is_finite() && result.q_defrost_w >= 0.0,
                "q_defrost_w must be finite and non-negative at -20°C"
            );
            assert!(
                result.extra_power_w.is_finite() && result.extra_power_w >= 0.0,
                "extra_power_w must be finite and non-negative at -20°C"
            );
        }
    }

    /// Test 12: Timed multipliers match EnergyPlus reference values for known conditions.
    ///
    /// At OAT = 0°C, outdoor_hr = 0.003 kg/kg, the coil outlet temp is
    /// `0.82 * 0.0 - 8.589 = -8.589°C`. The saturation HR at -8.589°C is very small
    /// (sub-zero), so delta_omega ≈ 0.003. We verify the formula output is physically
    /// plausible: cap_mult < 1.0, pwr_mult < 1.0.
    #[test]
    fn timed_multipliers_plausible_energyplus_reference() {
        let cfg = timed_config();
        // Use a moderate humidity ratio (0.003) at OAT=0°C.
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.003,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 10_000.0,
                current_capacity_w: 8_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        // EnergyPlus reference: at typical winter conditions, cap_mult < 1.0 and
        // pwr_mult < 1.0 indicate reduced capacity / power during defrost.
        assert!(
            result.capacity_multiplier < 1.0,
            "cap_mult {:.4} must be < 1.0 in defrost",
            result.capacity_multiplier
        );
        assert!(
            result.capacity_multiplier > 0.0,
            "cap_mult must be positive"
        );
        assert!(
            result.power_multiplier < 1.0,
            "pwr_mult {:.4} must be < 1.0 in defrost",
            result.power_multiplier
        );
        assert!(result.power_multiplier > 0.0, "pwr_mult must be positive");
    }

    /// Test 13: Timed multipliers are clamped to [0.0, 1.0] when delta_omega exceeds
    /// the threshold that would drive the linear equations negative.
    ///
    /// TIMED_DEFROST_CAP_MULT_SLOPE = 107.33, so cap_mult goes negative above
    /// delta_omega ≈ 0.909 / 107.33 ≈ 0.00847 kg/kg.
    /// TIMED_DEFROST_PWR_MULT_SLOPE = 36.45, so pwr_mult goes negative above
    /// delta_omega ≈ 0.90 / 36.45 ≈ 0.0247 kg/kg.
    #[test]
    fn timed_multipliers_clamped_at_high_humidity() {
        let cfg = timed_config();
        // delta_omega ≈ 0.01 > 0.00847 -- drives cap_mult negative without the clamp.
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.011,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 10_000.0,
                current_capacity_w: 8_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        assert!(
            result.capacity_multiplier >= 0.0,
            "capacity_multiplier must be >= 0.0, got {:.6}",
            result.capacity_multiplier
        );
        assert!(
            result.capacity_multiplier <= 1.0,
            "capacity_multiplier must be <= 1.0, got {:.6}",
            result.capacity_multiplier
        );
        assert!(
            result.power_multiplier >= 0.0,
            "power_multiplier must be >= 0.0, got {:.6}",
            result.power_multiplier
        );
        assert!(
            result.power_multiplier <= 1.0,
            "power_multiplier must be <= 1.0, got {:.6}",
            result.power_multiplier
        );
    }

    /// Test 14: Both timed multipliers clamp to exactly 0.0 at extreme humidity,
    /// not to a negative value.
    #[test]
    fn timed_multipliers_clamped_at_extreme_humidity() {
        let cfg = timed_config();
        // delta_omega ≈ 0.05 -- well above both thresholds.
        // Without the clamp: cap_mult = 0.909 - 107.33*0.05 ≈ -4.46
        //                    pwr_mult = 0.90  -  36.45*0.05 ≈ -0.92
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.051,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 10_000.0,
                current_capacity_w: 8_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        assert_eq!(
            result.capacity_multiplier, 0.0,
            "capacity_multiplier must be exactly 0.0 at extreme humidity"
        );
        assert_eq!(
            result.power_multiplier, 0.0,
            "power_multiplier must be exactly 0.0 at extreme humidity"
        );
    }

    /// Test 15: OnDemand capacity multiplier stays in [0.0, 1.0] and power
    /// multiplier stays non-negative even at extreme humidity that drives
    /// time_fraction toward 1.0.
    ///
    /// As delta_omega → ∞, time_fraction → 1.0 and capacity_multiplier → 0.0.
    /// The capacity clamp guards against floating-point edge cases going below 0.
    ///
    /// Note: OnDemand power_multiplier is a fixed ratio (≈1.09) derived from the
    /// OCHRE/EnergyPlus formula. It is intentionally > 1.0 and is not subject to
    /// the negative-value defect fixed in Timed mode.
    #[test]
    fn on_demand_multipliers_clamped_when_time_fraction_approaches_one() {
        let cfg = on_demand_config();
        // Very high humidity ratio forces time_fraction very close to 1.0.
        let result = evaluate_defrost(
            &cfg,
            DefrostInputs {
                outdoor_db_c: 0.0,
                outdoor_humidity_ratio: 0.5,
                pressure_pa: P_PA,
                inlet_wb_c: Some(10.0),
                rated_capacity_w: 10_000.0,
                current_capacity_w: 8_000.0,
                runtime_fraction: 1.0,
            },
        );
        assert!(result.active);
        assert!(
            result.capacity_multiplier >= 0.0,
            "OnDemand capacity_multiplier must be >= 0.0, got {:.6}",
            result.capacity_multiplier
        );
        assert!(
            result.capacity_multiplier <= 1.0,
            "OnDemand capacity_multiplier must be <= 1.0, got {:.6}",
            result.capacity_multiplier
        );
        assert!(
            result.power_multiplier >= 0.0,
            "OnDemand power_multiplier must be non-negative, got {:.6}",
            result.power_multiplier
        );
        // time_fraction must be strictly in (0, 1).
        assert!(
            result.time_fraction > 0.0 && result.time_fraction < 1.0,
            "time_fraction {:.8} must be in (0, 1)",
            result.time_fraction
        );
    }

    // ── DefrostCycleTracker unit tests ───────────────────────────────────────

    #[test]
    fn tracker_starts_in_accumulating() {
        let tracker = DefrostCycleTracker::new();
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        assert!(!tracker.is_defrosting());
        assert_eq!(tracker.accumulated_frost_s, 0.0);
        assert_eq!(tracker.defrost_elapsed_s, 0.0);
    }

    #[test]
    fn tracker_accumulates_frost_when_conditions_favor_frost() {
        let mut tracker = DefrostCycleTracker::new();
        let time_fraction = 0.2;
        tracker.advance(60.0, time_fraction, true, 0.0).unwrap();
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        let expected = 60.0 * 0.2;
        assert!(
            (tracker.accumulated_frost_s - expected).abs() < 1e-9,
            "accumulated_frost_s {} != expected {expected}",
            tracker.accumulated_frost_s,
        );
    }

    #[test]
    fn tracker_does_not_accumulate_when_no_frost() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.advance(60.0, 0.0, false, 0.0).unwrap();
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        assert_eq!(tracker.accumulated_frost_s, 0.0);
    }

    #[test]
    fn tracker_transitions_to_defrosting_after_interval() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let time_fraction: f64 = 0.2;
        // Documented duty: one 210 s defrost per 210/0.2 = 1050 s. Frost
        // accumulates at dt * tf = 60 * 0.2 = 12 frost-seconds per step, so
        // the trigger fires at cycle_duration * (1 - tf) = 168 frost-seconds
        // (the accumulation phase lasts 168 / 0.2 = 840 s; with the 210 s
        // event the cycle period is 1050 s).
        tracker.ewma_time_fraction = time_fraction;
        let trigger_frost_s: f64 = 210.0 * (1.0 - time_fraction);
        let frost_per_step: f64 = 60.0 * time_fraction;

        // Simulate steps until just before threshold (the largest whole-step
        // frost sum still under it)
        let steps_before: usize = ((trigger_frost_s / frost_per_step) - 1e-9).floor() as usize;
        for _ in 0..steps_before {
            tracker.advance(60.0, time_fraction, true, 0.0).unwrap();
        }
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "must still be accumulating before threshold"
        );

        // One more step crosses the threshold
        tracker.advance(60.0, time_fraction, true, 0.0).unwrap();
        assert_eq!(
            tracker.state,
            DefrostCycleState::Defrosting,
            "must transition to Defrosting after accumulated frost >= the documented-duty trigger"
        );
        assert!(tracker.is_defrosting());
        assert_eq!(tracker.defrost_elapsed_s, 0.0, "elapsed resets on entry");
    }

    #[test]
    fn tracker_returns_to_accumulating_after_cycle_duration() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        tracker.max_defrost_duration_s = 600.0;
        tracker.state = DefrostCycleState::Defrosting;
        tracker.defrost_elapsed_s = 0.0;
        tracker.accumulated_frost_s = 0.0;

        let dt = 60.0;
        // 3 steps = 180s, not yet 210s
        for _ in 0..3 {
            tracker.advance(dt, 1.0, true, 0.0).unwrap();
        }
        assert_eq!(tracker.state, DefrostCycleState::Defrosting);

        // 4th step = 240s > 210s → back to Accumulating
        tracker.advance(dt, 1.0, true, 0.0).unwrap();
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "must return to Accumulating after cycle_duration_s"
        );
        assert_eq!(tracker.accumulated_frost_s, 0.0, "frost resets on exit");
        assert_eq!(tracker.defrost_elapsed_s, 0.0, "elapsed resets on exit");
    }

    #[test]
    fn tracker_max_duration_caps_defrost_cycle() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        tracker.max_defrost_duration_s = 180.0; // lower than cycle_duration
        tracker.state = DefrostCycleState::Defrosting;
        tracker.defrost_elapsed_s = 0.0;

        // 3 steps = 180s = max_duration
        for _ in 0..2 {
            tracker.advance(60.0, 1.0, true, 0.0).unwrap();
        }
        assert_eq!(tracker.state, DefrostCycleState::Defrosting);
        tracker.advance(60.0, 1.0, true, 0.0).unwrap();
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "max_defrost_duration_s must override cycle_duration_s"
        );
    }

    #[test]
    fn tracker_cycle_state_code() {
        assert_eq!(DefrostCycleState::Accumulating.code(), 0.0);
        assert_eq!(DefrostCycleState::Defrosting.code(), 1.0);
    }

    #[test]
    fn tracker_zero_time_fraction_does_not_accumulate() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.advance(60.0, 0.0, true, 0.0).unwrap();
        assert_eq!(tracker.accumulated_frost_s, 0.0);
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
    }

    #[test]
    fn tracker_defrosting_ignores_frost_conditions() {
        // When already in Defrosting, frost conditions should not matter;
        // only elapsed time drives the state back to Accumulating.
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        tracker.state = DefrostCycleState::Defrosting;
        tracker.defrost_elapsed_s = 200.0;

        // Advance with conditions_favor_frost = false — should still progress
        tracker.advance(60.0, 0.0, false, 0.0).unwrap();
        // 260s > 210s → back to Accumulating
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "Defrosting state must still progress even without frost conditions"
        );
    }

    #[test]
    fn frost_decays_when_no_frost_conditions_and_warm_oat() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.accumulated_frost_s = 10.0;

        // Advance at OAT = 7°C (well above freezing) with conditions_favor_frost = false.
        // At 7°C, tau = 3600 - 0.7*(3600-600) = 3600 - 2100 = 1500 s.
        // After 1500 s, frost = 10.0 * exp(-1) ≈ 10.0 * 0.3679 ≈ 3.679.
        // After 6000 s, frost = 10.0 * exp(-4) ≈ 10.0 * 0.0183 ≈ 0.183.
        for _ in 0..100 {
            tracker.advance(60.0, 0.0, false, 7.0).unwrap();
        }
        // After 6000 s (~1.67 h), frost should have decayed substantially.
        assert!(
            tracker.accumulated_frost_s < 1.0,
            "frost must decay below 1.0 after 6000 s at 7°C, got {:.6}",
            tracker.accumulated_frost_s
        );
        assert!(
            tracker.accumulated_frost_s > 0.0,
            "exponential decay approaches but never reaches zero"
        );
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "decay must not trigger defrost"
        );
    }

    #[test]
    fn frost_does_not_decay_when_oat_below_freezing() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.accumulated_frost_s = 10.0;

        // Advance at OAT = -5°C (below decay threshold) with no frost conditions.
        tracker.advance(3600.0, 0.0, false, -5.0).unwrap();

        assert!(
            (tracker.accumulated_frost_s - 10.0).abs() < 1e-12,
            "frost must not decay when OAT <= 0°C, got {:.6}",
            tracker.accumulated_frost_s
        );
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
    }

    #[test]
    fn frost_decay_prevents_spurious_defrost_after_hiatus() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let time_fraction: f64 = 0.2;
        // trigger = cycle_duration * (1 - tf) = 168 frost-seconds (with the
        // EWMA at tf; it starts lower and ramps up, so the threshold is
        // between 168 and 210)

        // Phase 1: heating season — accumulate frost with cold OAT.
        // Each 60s step accumulates 60 * 0.2 = 12 s of frost.
        // After 10 steps (600 s), frost = 120.0, below the trigger
        // threshold (>= 168 frost-seconds), so no defrost fires.
        for _ in 0..10 {
            tracker.advance(60.0, time_fraction, true, -5.0).unwrap();
        }
        let frost_after_heating = tracker.accumulated_frost_s;
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        assert!(
            frost_after_heating > 0.0,
            "frost must accumulate during heating"
        );

        // Phase 2: spring off-period — warm OAT, no heating calls.
        // At OAT = 10°C, tau = 600 s. After 3600 s = 6 * tau,
        // frost = frost_after_heating * exp(-6) ≈ frost_after_heating * 0.0025.
        for _ in 0..60 {
            tracker.advance(60.0, 0.0, false, 10.0).unwrap();
        }
        assert!(
            tracker.accumulated_frost_s < frost_after_heating * 0.01,
            "frost must decay substantially during spring hiatus, {:.6} >= {:.6}",
            tracker.accumulated_frost_s,
            frost_after_heating * 0.01
        );

        // Phase 3: resume heating — frost must be too small to trigger defrost.
        // The decayed frost value is far below the interval threshold (=1050 s),
        // so the first heating call must stay in Accumulating.
        tracker.advance(60.0, time_fraction, true, -5.0).unwrap();
        assert_eq!(
            tracker.state,
            DefrostCycleState::Accumulating,
            "first heating call after hiatus must not trigger spurious defrost"
        );
    }

    // ── EWMA time_fraction tests ────────────────────────────────────────────

    /// Feed oscillating `time_fraction` (alternating 0.1 and 0.3) and verify
    /// that `ewma_time_fraction` converges to the mean (0.2).
    #[test]
    fn ewma_converges_to_mean_under_oscillating_time_fraction() {
        let mut tracker = DefrostCycleTracker::new();
        // Use very large cycle duration so defrost never triggers during the test,
        // allowing the EWMA to converge without reset.
        tracker.cycle_duration_s = 1_000_000.0;
        tracker.max_defrost_duration_s = 1_000_000.0;
        let dt = 60.0;
        let mut tfs = [0.1_f64, 0.3_f64].into_iter().cycle();
        for _ in 0..200 {
            let tf = tfs.next().unwrap();
            tracker.advance(dt, tf, true, 0.0).unwrap();
        }
        let error = (tracker.ewma_time_fraction - 0.2).abs();
        assert!(
            error < 0.01,
            "ewma_time_fraction {:.6} should be within 0.01 of 0.2 after 200 steps",
            tracker.ewma_time_fraction
        );
    }

    /// EWMA starts at 0.0 and builds up gradually; verify it is below the steady
    /// state after just a few steps.
    #[test]
    fn ewma_starts_at_zero_and_ramps_up() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 1_000_000.0;
        tracker.max_defrost_duration_s = 1_000_000.0;
        let dt = 60.0;
        let tf = 0.3;
        tracker.advance(dt, tf, true, 0.0).unwrap();
        assert!(
            tracker.ewma_time_fraction > 0.0 && tracker.ewma_time_fraction < tf,
            "ewma {:.6} should be between 0 and {tf} after one step",
            tracker.ewma_time_fraction
        );
        for _ in 0..199 {
            tracker.advance(dt, tf, true, 0.0).unwrap();
        }
        assert!(
            (tracker.ewma_time_fraction - tf).abs() < 0.01,
            "ewma {:.6} should be near {tf} after 200 steps",
            tracker.ewma_time_fraction
        );
    }

    /// When transitioning from Defrosting to Accumulating, the EWMA must
    /// persist: the cycle trigger reads the long-run duty, and resetting it
    /// per event would re-ramp the threshold every cycle and under-fire the
    /// documented duty. Frost and elapsed time do reset.
    #[test]
    fn ewma_persists_on_defrost_to_accumulating_transition() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let dt = 60.0;
        let tf = 0.2;

        // Build up EWMA and trigger a defrost cycle.
        for _ in 0..200 {
            tracker.advance(dt, tf, true, 0.0).unwrap();
        }
        assert!(tracker.ewma_time_fraction > 0.0);

        // Force into Defrosting and then complete the cycle.
        tracker.state = DefrostCycleState::Defrosting;
        tracker.defrost_elapsed_s = 200.0;
        tracker.advance(dt, tf, true, 0.0).unwrap();
        // Should have transitioned back to Accumulating.
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        assert_eq!(tracker.accumulated_frost_s, 0.0, "frost must reset");
        assert_eq!(tracker.defrost_elapsed_s, 0.0, "elapsed must reset");
        assert!(
            (tracker.ewma_time_fraction - tf).abs() < 0.02,
            "ewma_time_fraction {:.6} must persist across the transition (the duty reads it every cycle)",
            tracker.ewma_time_fraction
        );
    }

    /// Verify that under an oscillating `time_fraction`, the discrete FSM's
    /// cycle-trigger timing is determined by the EWMA (which converges to the
    /// long-run average), not by the current step's instantaneous value.
    ///
    /// Pre-warms the EWMA to steady state with a large `cycle_duration_s` to
    /// prevent triggering during warmup, then resets frost and measures steps
    /// to the first `Accumulating → Defrosting` transition under normal
    /// `cycle_duration_s`. With EWMA ≈ 0.2 the documented-duty trigger fires
    /// at `210 * (1 - 0.2)` = 168 frost-seconds; frost accumulates at
    /// ≈ 12 s/step (the 0.1/0.3 alternation's mean), so ~14 steps.
    /// Instantaneous tf would trigger at ~9 (tf=0.3 → threshold 147,
    /// 18 s/step) or ~32 (tf=0.1 → threshold 189, 6 s/step): this test
    /// catches a regression where `trigger_frost_s` reverts to the
    /// instantaneous value or to the old `duration / dtf` under-fire.
    #[test]
    fn ewma_driven_interval_determines_cycle_trigger_timing_under_oscillation() {
        let mut tracker = DefrostCycleTracker::new();
        let dt = 60.0;
        let mut tfs = [0.1_f64, 0.3_f64].into_iter().cycle();

        // Pre-warm EWMA with large cycle_duration to prevent triggering.
        tracker.cycle_duration_s = 1_000_000.0;
        tracker.max_defrost_duration_s = 1_000_000.0;
        for _ in 0..200 {
            tracker.advance(dt, tfs.next().unwrap(), true, 0.0).unwrap();
        }
        assert!(
            (tracker.ewma_time_fraction - 0.2).abs() < 0.02,
            "EWMA {:.6} should have converged to ~0.2 after 200 warmup steps",
            tracker.ewma_time_fraction
        );

        // Reset frost and set normal cycle duration for the timing measurement.
        tracker.accumulated_frost_s = 0.0;
        tracker.cycle_duration_s = 210.0;
        tracker.max_defrost_duration_s = 210.0;

        let mut steps = 0u32;
        for _ in 0..500 {
            let old_state = tracker.state;
            tracker.advance(dt, tfs.next().unwrap(), true, 0.0).unwrap();
            steps += 1;
            if old_state == DefrostCycleState::Accumulating
                && tracker.state == DefrostCycleState::Defrosting
            {
                // With EWMA ≈ 0.2: threshold = 210 * 0.8 = 168 frost-s,
                // frost/step ≈ 12 → ~14 steps. With instantaneous tf=0.3:
                // threshold 147, 18 s/step → ~9 steps. With instantaneous
                // tf=0.1: threshold 189, 6 s/step → ~32 steps.
                let expected = 210.0 * (1.0 - 0.2) / (dt * 0.2); // = 14
                assert!(
                    (10..=20).contains(&steps),
                    "first defrost trigger at step {steps}; expected near {expected:.0} \
                     with the EWMA-smoothed documented-duty trigger, not at the \
                     instantaneous-tf extremes (≈ 9 or ≈ 32)"
                );
                return;
            }
        }
        panic!("defrost did not trigger within 500 steps under oscillating time_fraction");
    }

    /// Multi-cycle simulation with OAT repeatedly crossing the defrost-enable
    /// threshold under an oscillating `time_fraction` (alternating 0.15 and
    /// 0.25, mean 0.2). Frost should decay during warm periods and accumulate
    /// during cold periods; the number of defrost cycles should be proportional
    /// to the time spent below the threshold, not spurious from threshold
    /// crossings. The EWMA smoothing ensures the cycle trigger is based on
    /// the long-run average time_fraction, not the instantaneous value that
    /// would drift under oscillation.
    #[test]
    fn multi_cycle_defrost_proportional_to_cold_duration() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let dt = 60.0;
        let mut tfs = [0.15_f64, 0.25_f64].into_iter().cycle(); // mean = 0.2

        // Phase 1: 2 hours continuous cold (7200 s).
        // Mean frost/step = 60 * 0.2 = 12 s. The documented-duty trigger
        // fires at 210 * (1 - 0.2) = 168 frost-seconds (the EWMA ramps
        // toward 0.2), so defrost fires about every 14 steps.
        let mut defrost_count = 0u32;
        for _ in 0..120 {
            let tf = tfs.next().unwrap();
            let old_state = tracker.state;
            tracker.advance(dt, tf, true, -5.0).unwrap();
            if old_state == DefrostCycleState::Accumulating
                && tracker.state == DefrostCycleState::Defrosting
            {
                defrost_count += 1;
            }
        }
        assert!(
            defrost_count >= 1,
            "must trigger defrost during 2h of cold; got {defrost_count}"
        );
        assert!(
            tracker.ewma_time_fraction > 0.0,
            "ewma_time_fraction {:.6} should be non-zero after cold-weather accumulation",
            tracker.ewma_time_fraction
        );

        // Phase 2: 1 hour warm hiatus (3600 s at 10°C) — frost decays.
        // After 3600 s at 10°C (tau = 600 s), decay factor = exp(-6) ≈ 0.0025.
        // The remaining post-defrost frost is negligible after decay.
        for _ in 0..60 {
            tracker.advance(dt, 0.0, false, 10.0).unwrap();
        }
        assert_eq!(tracker.state, DefrostCycleState::Accumulating);
        assert!(
            tracker.accumulated_frost_s < 10.0,
            "frost must be low after warm hiatus, got {:.3}",
            tracker.accumulated_frost_s
        );

        // Phase 3: 2 more hours cold with oscillating tf — must trigger defrost
        // again (not spurious from the warm→cold transition).
        let before = defrost_count;
        for _ in 0..120 {
            let tf = tfs.next().unwrap();
            let old_state = tracker.state;
            tracker.advance(dt, tf, true, -5.0).unwrap();
            if old_state == DefrostCycleState::Accumulating
                && tracker.state == DefrostCycleState::Defrosting
            {
                defrost_count += 1;
            }
        }
        assert!(
            defrost_count > before,
            "must trigger defrost again after hiatus; defrost count went from {before} to {defrost_count}"
        );
        assert!(
            tracker.ewma_time_fraction > 0.0,
            "ewma_time_fraction {:.6} should be non-zero after second cold-weather accumulation",
            tracker.ewma_time_fraction
        );
    }
    /// The documented duty over many full cycles: with a timestep that divides
    /// the cycle duration, the Defrosting fraction must equal the time
    /// fraction. The old trigger divided the cycle duration by the time
    /// fraction while frost accumulated at dt x tf per step, under-firing its
    /// own documented duty by about 1/tf.
    #[test]
    fn tracker_duty_matches_documented_time_fraction_over_many_cycles() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let tf = 0.2_f64;
        let dt = 30.0_f64; // divides the 210 s cycle exactly: the event spans 7 steps

        // Pre-warm the EWMA without triggering (huge cycle duration).
        tracker.cycle_duration_s = 1_000_000.0;
        for _ in 0..400 {
            tracker.advance(dt, tf, true, 0.0).unwrap();
        }
        tracker.cycle_duration_s = 210.0;
        tracker.accumulated_frost_s = 0.0;

        // Run 200 cycles' worth of steps and measure the Defrosting fraction.
        let total_steps = 7_000_u32;
        let mut defrost_steps = 0_u32;
        for _ in 0..total_steps {
            tracker.advance(dt, tf, true, 0.0).unwrap();
            if tracker.is_defrosting() {
                defrost_steps += 1;
            }
        }
        let duty = f64::from(defrost_steps) / f64::from(total_steps);
        assert!(
            (duty - tf).abs() < 0.05 * tf,
            "the FSM duty {duty:.5} must match the documented duty {tf} over many cycles"
        );
    }

    /// The coarse-dt guard's boundary predicate: the tracker resolves its
    /// event at steps at or below the event duration (the cycle duration,
    /// capped by the max duration: the same duration the Defrosting phase
    /// exits on) and yields to the continuous model above it.
    #[test]
    fn tracker_resolves_event_at_the_event_duration_boundary() {
        let mut tracker = DefrostCycleTracker::new();
        assert!(tracker.resolves_event_at(209.999));
        assert!(tracker.resolves_event_at(210.0));
        assert!(!tracker.resolves_event_at(210.0001));
        assert!(!tracker.resolves_event_at(900.0));

        // The event duration is the cycle duration capped by the max: a
        // 600 s cycle with a 210 s cap resolves only at or below 210 s.
        tracker.cycle_duration_s = 600.0;
        tracker.max_defrost_duration_s = 210.0;
        assert!(!tracker.resolves_event_at(210.0001));
        assert!(tracker.resolves_event_at(210.0));

        tracker.cycle_duration_s = 600.0;
        tracker.max_defrost_duration_s = 600.0;
        assert!(tracker.resolves_event_at(600.0));
        assert!(!tracker.resolves_event_at(600.001));
    }

    /// At the boundary itself (the step equal to the cycle duration) the
    /// event is one whole step and the documented duty still holds: one
    /// Defrosting step per 1/tf steps.
    #[test]
    fn tracker_duty_holds_at_the_boundary_step() {
        let mut tracker = DefrostCycleTracker::new();
        tracker.cycle_duration_s = 210.0;
        let tf = 0.2_f64;
        let dt = 210.0_f64; // the event is exactly one step

        // Pre-warm the EWMA without triggering (huge cycle duration).
        tracker.cycle_duration_s = 1_000_000.0;
        for _ in 0..400 {
            tracker.advance(dt, tf, true, 0.0).unwrap();
        }
        tracker.cycle_duration_s = 210.0;
        tracker.accumulated_frost_s = 0.0;

        let total_steps = 2_000_u32;
        let mut defrost_steps = 0_u32;
        for _ in 0..total_steps {
            tracker.advance(dt, tf, true, 0.0).unwrap();
            if tracker.is_defrosting() {
                defrost_steps += 1;
            }
        }
        let duty = f64::from(defrost_steps) / f64::from(total_steps);
        assert!(
            (duty - tf).abs() < 0.05 * tf,
            "the FSM duty {duty:.5} must match the documented duty {tf} even at the \
             boundary step (the event is one whole step)"
        );
    }

    /// The resistive destination split: the configured zone fraction is
    /// cabinet leakage, the remainder is frost-melt loss.
    #[test]
    fn resistive_destination_splits_element_heat_by_the_zone_fraction() {
        let (zone_w, melt_w) = super::resistive_defrost_destination(1000.0, 0.0);
        assert_eq!(zone_w, 0.0);
        assert_eq!(melt_w, 1000.0);

        let (zone_w, melt_w) = super::resistive_defrost_destination(1000.0, 0.25);
        assert!((zone_w - 250.0).abs() < 1e-9);
        assert!((melt_w - 750.0).abs() < 1e-9);

        let (zone_w, melt_w) = super::resistive_defrost_destination(1000.0, 1.0);
        assert_eq!(zone_w, 1000.0);
        assert_eq!(melt_w, 0.0);
    }

    /// The continuous Resistive path routes the configured zone fraction to
    /// the heater's separate delivery path as a negative q_defrost_w, leaving
    /// compressor capacity and the metered defrost power untouched. With the
    /// default fraction the path stays exactly at zero zone heat.
    #[test]
    fn timed_resistive_zone_fraction_reaches_the_zone_as_negative_q() {
        let inputs = DefrostInputs {
            outdoor_db_c: -5.0,
            outdoor_humidity_ratio: 0.005,
            pressure_pa: P_PA,
            inlet_wb_c: Some(10.0),
            rated_capacity_w: 8_000.0,
            current_capacity_w: 6_000.0,
            runtime_fraction: 1.0,
        };
        let default_cfg = DefrostConfig {
            strategy: DefrostStrategy::Resistive,
            resistive_defrost_capacity_w: 1_000.0,
            ..timed_config()
        };
        let default_result = evaluate_defrost(&default_cfg, inputs);
        assert_eq!(default_result.q_defrost_w, 0.0);

        let zone_cfg = DefrostConfig {
            resistive_defrost_zone_fraction: 0.3,
            ..default_cfg
        };
        let zone_result = evaluate_defrost(&zone_cfg, inputs);
        let expected = -0.3 * 1_000.0 * DEFAULT_DEFROST_TIME_FRACTION * 1.0;
        assert!(
            (zone_result.q_defrost_w - expected).abs() < 1e-9,
            "the zone share must reach the zone as a negative q, got {} != {expected}",
            zone_result.q_defrost_w
        );
        assert!(
            (zone_result.extra_power_w - default_result.extra_power_w).abs() < 1e-9,
            "the zone share must not change the metered defrost power"
        );
    }

    /// `uses_inlet_wet_bulb` is the single authority for whether the
    /// reverse-cycle EIR curve reads the inlet wet-bulb. It is true only when
    /// all five conditions hold, and false when any one fails, including the
    /// exact `outdoor_db_c == max_oat_defrost_c` and `defrost_time_fraction ==
    /// 0.0` boundaries.
    #[test]
    fn uses_inlet_wet_bulb_truth_matrix() {
        let base = DefrostConfig {
            control: DefrostControl::Timed,
            strategy: DefrostStrategy::ReverseCycle,
            defrost_eir_coeffs: Some([1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            defrost_time_fraction: 0.05,
            max_oat_defrost_c: 4.0,
            ..DefrostConfig::on_demand(1.0, 0.0)
        };
        let cold_oat = 0.0;

        assert!(
            base.uses_inlet_wet_bulb(cold_oat),
            "Timed + ReverseCycle + EIR below the OAT threshold with a positive \
             time fraction must read the wet-bulb"
        );

        assert!(
            !DefrostConfig {
                control: DefrostControl::OnDemand,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "OnDemand must not read the wet-bulb"
        );
        assert!(
            !DefrostConfig {
                control: DefrostControl::Disabled,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "Disabled must not read the wet-bulb"
        );
        assert!(
            !DefrostConfig {
                strategy: DefrostStrategy::Resistive,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "Resistive must not read the wet-bulb"
        );
        assert!(
            !DefrostConfig {
                defrost_eir_coeffs: None,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "no EIR curve means the wet-bulb is unused"
        );

        assert!(
            base.uses_inlet_wet_bulb(3.999),
            "just below the threshold reads the wet-bulb"
        );
        assert!(
            !base.uses_inlet_wet_bulb(4.0),
            "at the threshold the defrost model is inactive and must not read the wet-bulb"
        );
        assert!(
            !base.uses_inlet_wet_bulb(4.001),
            "above the threshold must not read the wet-bulb"
        );

        assert!(
            !DefrostConfig {
                defrost_time_fraction: 0.0,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "a zero time fraction is inactive and must not read the wet-bulb"
        );
        assert!(
            DefrostConfig {
                defrost_time_fraction: f64::MIN_POSITIVE,
                ..base
            }
            .uses_inlet_wet_bulb(cold_oat),
            "any positive time fraction reads the wet-bulb"
        );
    }

    /// When the configuration requires the inlet wet-bulb and the caller
    /// supplies none, evaluation fails closed with an error naming the missing
    /// input rather than substituting a default EIR.
    #[test]
    fn evaluate_defrost_fails_closed_when_required_inlet_wb_missing() {
        let cfg = DefrostConfig {
            defrost_eir_coeffs: Some([0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ..timed_config()
        };
        assert!(cfg.uses_inlet_wet_bulb(-5.0));

        for current_capacity_w in [6_000.0, 0.0] {
            let err = super::evaluate_defrost(
                &cfg,
                DefrostInputs {
                    outdoor_db_c: -5.0,
                    outdoor_humidity_ratio: 0.005,
                    pressure_pa: P_PA,
                    inlet_wb_c: None,
                    rated_capacity_w: 8_000.0,
                    current_capacity_w,
                    runtime_fraction: 1.0,
                },
            )
            .expect_err("a required inlet wet-bulb must fail closed when absent");
            assert!(
                err.to_string().contains("inlet wet-bulb"),
                "the error must name the missing input at current capacity \
                 {current_capacity_w}, got: {err}"
            );
        }
    }

    /// The EIR curve reads the supplied wet-bulb when the predicate holds, and
    /// a configuration that does not require it accepts `None` and ignores it.
    #[test]
    fn evaluate_defrost_reads_inlet_wb_only_when_required() {
        let inputs = DefrostInputs {
            outdoor_db_c: -5.0,
            outdoor_humidity_ratio: 0.005,
            pressure_pa: P_PA,
            inlet_wb_c: Some(20.0),
            rated_capacity_w: 8_000.0,
            current_capacity_w: 6_000.0,
            runtime_fraction: 1.0,
        };
        let cfg = DefrostConfig {
            // EIR = floored wet-bulb, so the supplied value moves the power.
            defrost_eir_coeffs: Some([0.0, 1.0, 0.0, 0.0, 0.0, 0.0]),
            ..timed_config()
        };
        let warm_wb = evaluate_defrost(&cfg, inputs);
        let cold_wb = evaluate_defrost(
            &cfg,
            DefrostInputs {
                inlet_wb_c: Some(5.0),
                ..inputs
            },
        );
        assert!(
            cold_wb.extra_power_w < warm_wb.extra_power_w,
            "a higher inlet wet-bulb must raise the EIR-curve defrost power"
        );

        // Every configuration for which the predicate is false must accept
        // `None` and produce exactly the same result with a supplied value.
        // This includes inactive and non-EIR branches, not only OnDemand.
        let eir = Some([0.0, 1.0, 0.0, 0.0, 0.0, 0.0]);
        let cases = [
            (
                "OnDemand",
                DefrostConfig {
                    defrost_eir_coeffs: eir,
                    ..on_demand_config()
                },
                inputs,
            ),
            (
                "Disabled",
                DefrostConfig {
                    control: DefrostControl::Disabled,
                    defrost_eir_coeffs: eir,
                    ..timed_config()
                },
                inputs,
            ),
            ("Timed ReverseCycle without EIR", timed_config(), inputs),
            (
                "Timed Resistive",
                DefrostConfig {
                    strategy: DefrostStrategy::Resistive,
                    defrost_eir_coeffs: eir,
                    resistive_defrost_capacity_w: 1_000.0,
                    ..timed_config()
                },
                inputs,
            ),
            (
                "warm OAT",
                DefrostConfig {
                    defrost_eir_coeffs: eir,
                    ..timed_config()
                },
                DefrostInputs {
                    outdoor_db_c: timed_config().max_oat_defrost_c,
                    ..inputs
                },
            ),
            (
                "zero time fraction",
                DefrostConfig {
                    defrost_time_fraction: 0.0,
                    defrost_eir_coeffs: eir,
                    ..timed_config()
                },
                inputs,
            ),
        ];
        for (label, config, case_inputs) in cases {
            assert!(
                !config.uses_inlet_wet_bulb(case_inputs.outdoor_db_c),
                "{label} must not require the wet-bulb"
            );
            let without_wb = evaluate_defrost(
                &config,
                DefrostInputs {
                    inlet_wb_c: None,
                    ..case_inputs
                },
            );
            let with_wb = evaluate_defrost(
                &config,
                DefrostInputs {
                    inlet_wb_c: Some(20.0),
                    ..case_inputs
                },
            );
            assert_eq!(without_wb.active, with_wb.active, "{label}: active");
            assert_eq!(
                [
                    without_wb.time_fraction,
                    without_wb.capacity_multiplier,
                    without_wb.power_multiplier,
                    without_wb.q_defrost_w,
                    without_wb.extra_power_w,
                ]
                .map(f64::to_bits),
                [
                    with_wb.time_fraction,
                    with_wb.capacity_multiplier,
                    with_wb.power_multiplier,
                    with_wb.q_defrost_w,
                    with_wb.extra_power_w,
                ]
                .map(f64::to_bits),
                "{label}: an unused wet-bulb must not change the result"
            );
        }
    }

    /// OnDemand + Resistive follows EnergyPlus DXCoils.cc:11355-11357, 11501:
    /// `DefrostPower = DefrostCapacity * FractionalDefrostTime * RTF`, zero
    /// reverse-cycle melt loss, and negative `q_defrost_w` carrying the
    /// cabinet-leakage zone share when `resistive_defrost_zone_fraction > 0`.
    #[test]
    fn on_demand_resistive_defrost_scales_element_power_and_zone_share() {
        let make_cfg = |element_w: f64, zone_fraction: f64| DefrostConfig {
            control: DefrostControl::OnDemand,
            strategy: DefrostStrategy::Resistive,
            resistive_defrost_capacity_w: element_w,
            resistive_defrost_zone_fraction: zone_fraction,
            ..DefrostConfig::on_demand(1.0, 0.0)
        };
        let inputs = |rtf: f64| DefrostInputs {
            outdoor_db_c: -10.0,
            outdoor_humidity_ratio: 0.0016,
            pressure_pa: P_PA,
            inlet_wb_c: None,
            rated_capacity_w: 10_000.0,
            current_capacity_w: 10_000.0,
            runtime_fraction: rtf,
        };

        let big_cfg = make_cfg(5_000.0, 0.5);
        let small_cfg = make_cfg(1_000.0, 0.5);
        assert!(big_cfg.validate().is_ok());
        assert!(small_cfg.validate().is_ok());

        let big = evaluate_defrost(&big_cfg, inputs(1.0));
        let small = evaluate_defrost(&small_cfg, inputs(1.0));
        assert!(big.active && small.active);
        assert_eq!(big.time_fraction, small.time_fraction);

        let tf = big.time_fraction;
        assert!(tf > 0.0);
        assert!(
            (big.extra_power_w - 5_000.0 * tf).abs() < 1e-9,
            "5 kW element draw must equal 5000 * time_fraction; got {}",
            big.extra_power_w
        );
        assert!(
            (small.extra_power_w - 1_000.0 * tf).abs() < 1e-9,
            "1 kW element draw must equal 1000 * time_fraction; got {}",
            small.extra_power_w
        );
        assert!(
            (big.q_defrost_w - (-5_000.0 * tf * 0.5)).abs() < 1e-9,
            "5 kW element with 0.5 zone fraction must carry -zone_w; got {}",
            big.q_defrost_w
        );

        // Zero zone fraction produces exact zero melt load (EnergyPlus default).
        let zero_zone = evaluate_defrost(&make_cfg(5_000.0, 0.0), inputs(1.0));
        assert_eq!(zero_zone.q_defrost_w, 0.0);
        assert!((zero_zone.extra_power_w - 5_000.0 * tf).abs() < 1e-9);

        // Runtime fraction scales both element draw and zone heat linearly.
        let part_load = evaluate_defrost(&big_cfg, inputs(0.6));
        assert!(
            (part_load.extra_power_w - 5_000.0 * tf * 0.6).abs() < 1e-9,
            "part-load draw must scale with RTF; got {}",
            part_load.extra_power_w
        );
        assert!(
            (part_load.q_defrost_w - (-5_000.0 * tf * 0.6 * 0.5)).abs() < 1e-9,
            "part-load zone heat must scale with RTF; got {}",
            part_load.q_defrost_w
        );
    }
}
