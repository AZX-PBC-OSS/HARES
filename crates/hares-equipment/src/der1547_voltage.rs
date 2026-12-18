//! The IEEE 1547-2018 autonomous voltage response: the Volt-VAR and
//! Volt-Watt droop curves, the open-loop response-time lag that shapes them,
//! the reactive-control arbitration they feed, and the signed active-power
//! composition the frequency-Watt response shares.
//!
//! Every curve is evaluated in IEEE injection-positive space: positive
//! reactive power flows from the inverter to the grid and positive active
//! power exports. [`VoltVarCurve::q_bus_var`] is the single conversion to
//! the HARES bus convention (positive reactive power is absorbing, that is
//! inductive, and negative is supplying), so the sign flips once and
//! nowhere else.
//!
//! The response is a first-order lag with the standard's open-loop response
//! time (`OLRT`): the inverter closes a fixed fraction of the distance to
//! the steady-state target each step, reaching 90 percent of a step change
//! after `OLRT` seconds. [`open_loop_alpha`] is that fraction. A zero
//! response time is the algebraically exact QSTS mode, where the target
//! applies in the same step.

use serde::{Deserialize, Serialize};

use hares_physics::constants::{
    IEEE1547_VV_OPEN_LOOP_RESPONSE_S, IEEE1547_VV_Q1_PU, IEEE1547_VV_Q2_PU, IEEE1547_VV_Q3_PU,
    IEEE1547_VV_Q4_PU, IEEE1547_VV_V1_PU, IEEE1547_VV_V2_PU, IEEE1547_VV_V3_PU, IEEE1547_VV_V4_PU,
    IEEE1547_VW_OPEN_LOOP_RESPONSE_S, IEEE1547_VW_P1_PU, IEEE1547_VW_P2_PU, IEEE1547_VW_V1_PU,
    IEEE1547_VW_V2_PU,
};

use crate::HaresError;
use crate::der1547::{Der1547Technology, DerRating};

/// The reactive-power authority of an inverter: which command drives its
/// reactive output this step.
///
/// The modes rank strictly: an external reactive-power setpoint overrides an
/// explicit power factor, which overrides the autonomous response. The
/// device keeps the mode it is in and applies each command to it; a release
/// signal returns it to [`ReactiveControlMode::Automatic`], where the
/// Volt-VAR request (or the device's baseline power factor when no Volt-VAR
/// curve is configured) governs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactiveControlMode {
    /// The device's own reactive response: the Volt-VAR curve when one is
    /// configured, else the baseline displacement power factor.
    #[default]
    Automatic,
    /// An external controller's absolute reactive-power setpoint, in bus VAR.
    ExternalQ,
    /// An external controller's displacement power factor, held on the
    /// device's active power.
    PowerFactor,
}

/// The `q_source` telemetry code of an external `ReactiveSetpoint`.
pub(crate) const Q_SOURCE_REACTIVE_SETPOINT: u8 = 1;

/// The `q_source` telemetry code of the displacement power factor.
pub(crate) const Q_SOURCE_POWER_FACTOR: f64 = 2.0;

/// The `q_source` telemetry code of a `PowerSetpoint`'s
/// `reactive_power_var`.
pub(crate) const Q_SOURCE_POWER_SETPOINT: u8 = 3;

/// The `q_source` telemetry code of the autonomous Volt-VAR response.
pub(crate) const Q_SOURCE_VOLT_VAR: f64 = 4.0;

/// The `q_source` telemetry code a reactive-online inverter publishes under
/// its live authority: the external command's source, the Volt-VAR curve when
/// configured, or the displacement power factor (zero at unity).
pub(crate) fn reactive_q_source_code(
    mode: ReactiveControlMode,
    q_setpoint_source: u8,
    power_factor: f64,
    volt_var_configured: bool,
) -> f64 {
    let power_factor_source = if power_factor < 1.0 {
        Q_SOURCE_POWER_FACTOR
    } else {
        0.0
    };
    match mode {
        ReactiveControlMode::ExternalQ => f64::from(q_setpoint_source),
        ReactiveControlMode::PowerFactor => power_factor_source,
        ReactiveControlMode::Automatic => {
            if volt_var_configured {
                Q_SOURCE_VOLT_VAR
            } else {
                power_factor_source
            }
        }
    }
}

/// The operator's Volt-VAR surface: the curve coordinates, the open-loop
/// response time, and the nighttime reactive policy. A field left `None`
/// takes the IEEE 1547-2018 Category B default; a `custom` grid code
/// requires every coordinate and the response time.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoltVarSettings {
    /// Voltage breakpoint V1, in per unit.
    pub v1_pu: Option<f64>,
    /// Voltage breakpoint V2, in per unit.
    pub v2_pu: Option<f64>,
    /// Voltage breakpoint V3, in per unit.
    pub v3_pu: Option<f64>,
    /// Voltage breakpoint V4, in per unit.
    pub v4_pu: Option<f64>,
    /// Reactive power at and below V1, in per unit of the apparent-power
    /// rating, IEEE injection-positive (positive injects vars).
    pub q1_pu: Option<f64>,
    /// Reactive power at V2, in per unit of the apparent-power rating.
    pub q2_pu: Option<f64>,
    /// Reactive power at V3, in per unit of the apparent-power rating.
    pub q3_pu: Option<f64>,
    /// Reactive power at and above V4, in per unit of the apparent-power
    /// rating, IEEE injection-positive (negative absorbs vars).
    pub q4_pu: Option<f64>,
    /// The open-loop response time, in seconds: the time the inverter takes
    /// to reach 90 percent of a step change. `0.0` is the algebraically
    /// exact QSTS mode.
    pub open_loop_response_time_s: Option<f64>,
    /// Whether the inverter provides autonomous reactive power while its
    /// active power is zero. Unset resolves to `false` for a
    /// non-synchronous generation inverter (a PV array at night idles its
    /// inverter) and `true` for an energy-storage inverter, which stays
    /// grid-connected and can act as a STATCOM.
    pub q_at_night: Option<bool>,
}

/// The operator's Volt-Watt surface: the ceiling breakpoints and the
/// open-loop response time. A field left `None` takes the IEEE 1547-2018
/// Category B default; a `custom` grid code requires every field.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoltWattSettings {
    /// Voltage breakpoint V1, in per unit.
    pub v1_pu: Option<f64>,
    /// Voltage breakpoint V2, in per unit.
    pub v2_pu: Option<f64>,
    /// Active-power ceiling at and below V1, in per unit of the
    /// active-power rating (IEEE injection-positive).
    pub p1_pu: Option<f64>,
    /// Active-power ceiling at and above V2, in per unit: a negative value
    /// makes the ceiling a charging request, scaled by the inverter's charge
    /// rating, and is accepted only for an energy-storage inverter.
    pub p2_pu: Option<f64>,
    /// The open-loop response time, in seconds: the time the inverter takes
    /// to reach 90 percent of a step change in its ceiling. `0.0` is the
    /// algebraically exact QSTS mode.
    pub open_loop_response_time_s: Option<f64>,
}

/// A resolved Volt-VAR curve: the Category B defaults with the operator's
/// settings applied, validated once at resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoltVarCurve {
    pub v1_pu: f64,
    pub v2_pu: f64,
    pub v3_pu: f64,
    pub v4_pu: f64,
    pub q1_pu: f64,
    pub q2_pu: f64,
    pub q3_pu: f64,
    pub q4_pu: f64,
    pub open_loop_response_time_s: f64,
    pub q_at_night: bool,
}

/// A resolved Volt-Watt curve: the Category B defaults with the operator's
/// settings applied, validated once at resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoltWattCurve {
    pub v1_pu: f64,
    pub v2_pu: f64,
    pub p1_pu: f64,
    pub p2_pu: f64,
    pub open_loop_response_time_s: f64,
}

impl VoltVarSettings {
    /// Resolves the settings against the Category B defaults for every field
    /// left unset.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when a resolved coordinate is non-finite, the
    /// voltage breakpoints are not ordered `0 < V1 <= V2 <= V3 <= V4`, the
    /// reactive coordinates are not ordered `Q1 >= Q2 >= Q3 >= Q4` inside
    /// `[-1, 1]` of the apparent-power rating with `Q1 >= 0` and `Q4 <= 0`,
    /// or the open-loop response time is negative.
    pub fn resolve_with_defaults(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<VoltVarCurve> {
        let curve = VoltVarCurve {
            v1_pu: self.v1_pu.unwrap_or(IEEE1547_VV_V1_PU),
            v2_pu: self.v2_pu.unwrap_or(IEEE1547_VV_V2_PU),
            v3_pu: self.v3_pu.unwrap_or(IEEE1547_VV_V3_PU),
            v4_pu: self.v4_pu.unwrap_or(IEEE1547_VV_V4_PU),
            q1_pu: self.q1_pu.unwrap_or(IEEE1547_VV_Q1_PU),
            q2_pu: self.q2_pu.unwrap_or(IEEE1547_VV_Q2_PU),
            q3_pu: self.q3_pu.unwrap_or(IEEE1547_VV_Q3_PU),
            q4_pu: self.q4_pu.unwrap_or(IEEE1547_VV_Q4_PU),
            open_loop_response_time_s: self
                .open_loop_response_time_s
                .unwrap_or(IEEE1547_VV_OPEN_LOOP_RESPONSE_S),
            q_at_night: self
                .q_at_night
                .unwrap_or(technology == Der1547Technology::EnergyStorage),
        };
        curve.validate(owner)?;
        Ok(curve)
    }

    /// Resolves a `custom` profile's Volt-VAR surface, where every
    /// coordinate and the open-loop response time are mandatory: a custom
    /// profile can never inherit a Category B breakpoint.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when a required field is absent (one error
    /// naming every absent field) or the resolved curve carries a coordinate
    /// that cannot describe a monotone droop.
    pub fn resolve_required(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<VoltVarCurve> {
        let supplied = [
            ("v1_pu", self.v1_pu.is_some()),
            ("v2_pu", self.v2_pu.is_some()),
            ("v3_pu", self.v3_pu.is_some()),
            ("v4_pu", self.v4_pu.is_some()),
            ("q1_pu", self.q1_pu.is_some()),
            ("q2_pu", self.q2_pu.is_some()),
            ("q3_pu", self.q3_pu.is_some()),
            ("q4_pu", self.q4_pu.is_some()),
            (
                "open_loop_response_time_s",
                self.open_loop_response_time_s.is_some(),
            ),
        ];
        reject_absent(owner, "volt_var", &supplied)?;
        self.resolve_with_defaults(technology, owner)
    }
}

impl VoltWattSettings {
    /// Resolves the settings against the Category B defaults for every field
    /// left unset.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when a resolved coordinate is non-finite, the
    /// voltage breakpoints are not ordered `0 < V1 <= V2`, the ceilings are
    /// not inside `0 <= P2 <= P1 <= 1` for a generation inverter or
    /// `-1 <= P2 <= P1 <= 1` for an energy-storage inverter, or the
    /// open-loop response time is negative.
    pub fn resolve_with_defaults(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<VoltWattCurve> {
        let curve = VoltWattCurve {
            v1_pu: self.v1_pu.unwrap_or(IEEE1547_VW_V1_PU),
            v2_pu: self.v2_pu.unwrap_or(IEEE1547_VW_V2_PU),
            p1_pu: self.p1_pu.unwrap_or(IEEE1547_VW_P1_PU),
            p2_pu: self.p2_pu.unwrap_or(IEEE1547_VW_P2_PU),
            open_loop_response_time_s: self
                .open_loop_response_time_s
                .unwrap_or(IEEE1547_VW_OPEN_LOOP_RESPONSE_S),
        };
        curve.validate(technology, owner)?;
        Ok(curve)
    }

    /// Resolves a `custom` profile's Volt-Watt surface, where every field is
    /// mandatory: a custom profile can never inherit a Category B
    /// breakpoint.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when a required field is absent (one error
    /// naming every absent field) or the resolved curve carries a ceiling or
    /// breakpoint that cannot describe a monotone droop.
    pub fn resolve_required(
        &self,
        technology: Der1547Technology,
        owner: &str,
    ) -> crate::Result<VoltWattCurve> {
        let supplied = [
            ("v1_pu", self.v1_pu.is_some()),
            ("v2_pu", self.v2_pu.is_some()),
            ("p1_pu", self.p1_pu.is_some()),
            ("p2_pu", self.p2_pu.is_some()),
            (
                "open_loop_response_time_s",
                self.open_loop_response_time_s.is_some(),
            ),
        ];
        reject_absent(owner, "volt_watt", &supplied)?;
        self.resolve_with_defaults(technology, owner)
    }
}

/// Fails closed when any required field of a `custom` profile's voltage
/// response is absent, naming every one in a single error.
fn reject_absent(
    owner: &str,
    section: &str,
    supplied: &[(&'static str, bool)],
) -> crate::Result<()> {
    let missing: Vec<&str> = supplied
        .iter()
        .filter(|(_, present)| !present)
        .map(|(name, _)| *name)
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(HaresError::Equipment(format!(
            "{owner}: der_1547 {section} on a custom profile requires every curve \
             coordinate and open_loop_response_time_s; missing: {}",
            missing.join(", ")
        )))
    }
}

impl VoltVarCurve {
    /// The curve's reactive-power request at `v_pu`, in per unit of the
    /// apparent-power rating in IEEE injection-positive space: positive
    /// injects vars into the grid. The request is piecewise linear between
    /// the breakpoints and holds its endpoint values outside them, so a
    /// zero-demand deadband (`V2 == V3`) requests exactly zero across it.
    #[must_use]
    pub fn q_injection_pu(&self, v_pu: f64) -> f64 {
        if v_pu <= self.v1_pu {
            self.q1_pu
        } else if v_pu < self.v2_pu {
            interpolate(v_pu, self.v1_pu, self.v2_pu, self.q1_pu, self.q2_pu)
        } else if v_pu <= self.v3_pu {
            // The deadband: linear between Q2 and Q3, which the defaults set
            // to zero. Keeping the interpolation exact means an asymmetric
            // deadband (Q2 != Q3) still ramps linearly inside it.
            interpolate(v_pu, self.v2_pu, self.v3_pu, self.q2_pu, self.q3_pu)
        } else if v_pu < self.v4_pu {
            interpolate(v_pu, self.v3_pu, self.v4_pu, self.q3_pu, self.q4_pu)
        } else {
            self.q4_pu
        }
    }

    /// The curve's reactive-power request at `v_pu` in the HARES bus
    /// convention, in var: positive absorbs (inductive), negative supplies.
    /// This is the one place the IEEE injection-positive curve converts to
    /// the bus convention.
    #[must_use]
    pub fn q_bus_var(&self, v_pu: f64, s_rated_va: f64) -> f64 {
        -self.q_injection_pu(v_pu) * s_rated_va
    }

    /// Rejects a curve whose coordinates cannot describe a monotone
    /// voltage-droop response.
    fn validate(&self, owner: &str) -> crate::Result<()> {
        let values = [
            ("v1_pu", self.v1_pu),
            ("v2_pu", self.v2_pu),
            ("v3_pu", self.v3_pu),
            ("v4_pu", self.v4_pu),
            ("q1_pu", self.q1_pu),
            ("q2_pu", self.q2_pu),
            ("q3_pu", self.q3_pu),
            ("q4_pu", self.q4_pu),
            ("open_loop_response_time_s", self.open_loop_response_time_s),
        ];
        for (name, value) in values {
            if !value.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "{owner}: der_1547 volt_var {name} = {value} is not a finite value"
                )));
            }
        }
        if self.v1_pu <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_var v1_pu = {} must be a positive voltage",
                self.v1_pu
            )));
        }
        if !(self.v1_pu <= self.v2_pu && self.v2_pu <= self.v3_pu && self.v3_pu <= self.v4_pu) {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_var breakpoints must be ordered \
                 v1_pu ({}) <= v2_pu ({}) <= v3_pu ({}) <= v4_pu ({})",
                self.v1_pu, self.v2_pu, self.v3_pu, self.v4_pu
            )));
        }
        if !(self.q1_pu >= self.q2_pu
            && self.q2_pu >= self.q3_pu
            && self.q3_pu >= self.q4_pu
            && self.q1_pu <= 1.0
            && self.q4_pu >= -1.0
            && self.q1_pu >= 0.0
            && self.q4_pu <= 0.0)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_var reactive coordinates must satisfy \
                 q1_pu ({}) >= q2_pu ({}) >= q3_pu ({}) >= q4_pu ({}), with \
                 q1_pu at most 1.0, q4_pu at least -1.0, q1_pu not negative \
                 and q4_pu not positive (per unit of the apparent-power rating)",
                self.q1_pu, self.q2_pu, self.q3_pu, self.q4_pu
            )));
        }
        if self.open_loop_response_time_s < 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_var open_loop_response_time_s = {} must \
                 not be negative",
                self.open_loop_response_time_s
            )));
        }
        Ok(())
    }
}

/// The linear interpolation of a curve segment, in the segment's own unit.
/// A zero-width segment is its low endpoint: a deadband whose two edges
/// coincide holds the value at the shared breakpoint.
fn interpolate(v_pu: f64, v_low: f64, v_high: f64, low: f64, high: f64) -> f64 {
    if v_high <= v_low {
        return low;
    }
    let fraction = (v_pu - v_low) / (v_high - v_low);
    low + (high - low) * fraction
}

impl VoltWattCurve {
    /// The active-power ceiling at `v_pu`, in W in IEEE injection-positive
    /// space: positive exports, negative requests charging. The ceiling
    /// holds its endpoint values outside the breakpoints and interpolates
    /// linearly between them, in watts: `p1_pu` scales by the active-power
    /// rating, and a negative `p2_pu` scales by the inverter's charge rating
    /// so a charging request is measured against the leg that delivers it.
    ///
    /// `p_charge_max_w` is the inverter's nameplate charge rating, `0.0` for
    /// a unidirectional inverter (whose resolved curve never carries a
    /// negative `p2_pu`).
    #[must_use]
    pub fn p_limit_w(&self, v_pu: f64, p_max_w: f64, p_charge_max_w: f64) -> f64 {
        let p1_w = self.p1_pu * p_max_w;
        let p2_w = if self.p2_pu < 0.0 {
            self.p2_pu * p_charge_max_w
        } else {
            self.p2_pu * p_max_w
        };
        if v_pu <= self.v1_pu {
            p1_w
        } else if v_pu >= self.v2_pu {
            p2_w
        } else {
            let fraction = (v_pu - self.v1_pu) / (self.v2_pu - self.v1_pu);
            p1_w + (p2_w - p1_w) * fraction
        }
    }

    /// Rejects a curve whose coordinates cannot describe a monotone
    /// voltage-droop ceiling, including a charging request the technology
    /// cannot deliver.
    fn validate(&self, technology: Der1547Technology, owner: &str) -> crate::Result<()> {
        let values = [
            ("v1_pu", self.v1_pu),
            ("v2_pu", self.v2_pu),
            ("p1_pu", self.p1_pu),
            ("p2_pu", self.p2_pu),
            ("open_loop_response_time_s", self.open_loop_response_time_s),
        ];
        for (name, value) in values {
            if !value.is_finite() {
                return Err(HaresError::Equipment(format!(
                    "{owner}: der_1547 volt_watt {name} = {value} is not a finite value"
                )));
            }
        }
        if self.v1_pu <= 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_watt v1_pu = {} must be a positive voltage",
                self.v1_pu
            )));
        }
        if self.v2_pu <= self.v1_pu {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_watt breakpoints must be ordered \
                 v1_pu ({}) < v2_pu ({})",
                self.v1_pu, self.v2_pu
            )));
        }
        let p2_min = match technology {
            Der1547Technology::NonSynchronous => 0.0,
            Der1547Technology::EnergyStorage => -1.0,
        };
        if !(self.p1_pu >= 0.0
            && self.p1_pu <= 1.0
            && self.p2_pu >= p2_min
            && self.p2_pu <= self.p1_pu)
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_watt ceilings must satisfy \
                 p1_pu ({}) <= 1.0 and p2_pu ({}) in [{p2_min}, p1_pu]; a \
                 negative p2_pu requests charging and is an energy-storage \
                 inverter's option alone",
                self.p1_pu, self.p2_pu
            )));
        }
        if self.open_loop_response_time_s < 0.0 {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 volt_watt open_loop_response_time_s = {} must \
                 not be negative",
                self.open_loop_response_time_s
            )));
        }
        Ok(())
    }
}

/// The deliverable active-power window for one step, in W in IEEE
/// injection-positive space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PowerWindow {
    /// The maximum injection the inverter can deliver this step (its
    /// discharge capability, and never negative).
    pub available_w: f64,
    /// The minimum injection the inverter may be driven to: the charge
    /// bound, negative for a bidirectional inverter and `0.0` for a
    /// generation-only one.
    pub floor_w: f64,
}

/// Composes the signed active-power reference the grid-support functions
/// ask for: the frequency-Watt reference capped by the Volt-Watt ceiling,
/// bounded below by the inverter's injection floor and above by its
/// available injection.
///
/// The two grid-support references are ceilings on the same injection, so
/// the tighter one governs. The availability caps last, so a capability
/// below the floor (a contradictory window) leaves the reference at the
/// availability rather than at an unreachable floor. At the default
/// `p2_pu = 0.0` the Volt-Watt ceiling of a charging pack sits at zero
/// export, so the composition preserves the existing charge and only stops
/// it from exporting; a negative `p2_pu` asks for charge the floor then
/// bounds.
#[must_use]
pub fn compose_power_reference_w(
    frequency_watt_w: f64,
    volt_watt_w: f64,
    window: PowerWindow,
) -> f64 {
    frequency_watt_w
        .min(volt_watt_w)
        .max(window.floor_w)
        .min(window.available_w)
}

/// The fraction of the distance to a step-change target the open-loop
/// response closes in one step of `dt_s`, given the response time
/// `response_time_s`.
///
/// IEEE 1547-2018 defines the open-loop response time as the time the
/// inverter takes to reach 90 percent of the change, which is the exponential
/// with time constant `response_time_s / ln(10)`: `alpha = 1 - 10^(-dt/T)`.
/// Evaluated through `libm::expm1` so the small-step fraction stays accurate
/// and the result is bit-identical across platforms. A non-positive response
/// time is the explicit algebraic instant mode (`alpha = 1`), and a step long
/// enough to saturate the exponential resolves to exactly `1.0`.
///
/// `dt_s` must be positive and finite; the equipment's step validation
/// rejects a non-positive timestep before the response runs.
#[must_use]
pub fn open_loop_alpha(dt_s: f64, response_time_s: f64) -> f64 {
    if response_time_s <= 0.0 {
        1.0
    } else {
        -libm::expm1(-dt_s * std::f64::consts::LN_10 / response_time_s)
    }
}

/// The open-loop-response filters' live state: the part of the voltage
/// response a checkpoint carries.
///
/// Plain derived serde by contract: this rides a `postcard` checkpoint, so a
/// field is never skipped or defaulted and the struct carries no custom
/// `Deserialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoltageResponseState {
    /// The reactive power the inverter delivered last step, in bus VAR
    /// (positive = absorbing). The next Volt-VAR request ramps from it, and
    /// the VA circle and external reactive overrides write it back, so a
    /// clipped or overridden step never winds the request past what the
    /// inverter produced.
    pub vv_q_lpf_var: f64,
    /// The Volt-Watt ceiling last step, in W in IEEE injection-positive
    /// space. `None` until the curve first engages (or after a reset): the
    /// ramp then starts from the curve's continuous-operation plateau, the
    /// ceiling the inverter ran without before the disturbance.
    pub vw_p_lpf_w: Option<f64>,
}

impl VoltageResponseState {
    /// Rejects a state a checkpoint could not have produced.
    ///
    /// # Errors
    ///
    /// `HaresError::Equipment` when a filter value is not finite.
    pub fn validate(&self, owner: &str) -> crate::Result<()> {
        if !self.vv_q_lpf_var.is_finite() {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 checkpoint volt-var filter state {} is not a \
                 finite reactive power",
                self.vv_q_lpf_var
            )));
        }
        if let Some(limit_w) = self.vw_p_lpf_w
            && !limit_w.is_finite()
        {
            return Err(HaresError::Equipment(format!(
                "{owner}: der_1547 checkpoint volt-watt ceiling {limit_w} is not \
                 a finite active power"
            )));
        }
        Ok(())
    }
}

/// The stateful autonomous voltage response of one inverter: the resolved
/// Volt-VAR and Volt-Watt curves with the ratings they scale by, and the
/// open-loop-response filters that shape them. Owned by
/// [`crate::der1547::Der1547Controller`], which exposes the step drivers and
/// checkpoints the filters through [`VoltageResponseState`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VoltageResponse {
    volt_var: Option<VoltVarCurve>,
    volt_watt: Option<VoltWattCurve>,
    rating: DerRating,
    state: VoltageResponseState,
}

impl VoltageResponse {
    /// Builds the response for a resolved profile and the inverter's
    /// ratings.
    #[must_use]
    pub(crate) fn new(
        volt_var: Option<VoltVarCurve>,
        volt_watt: Option<VoltWattCurve>,
        rating: DerRating,
    ) -> Self {
        Self {
            volt_var,
            volt_watt,
            rating,
            state: VoltageResponseState::default(),
        }
    }

    /// The filters' live state.
    #[must_use]
    pub(crate) fn state(&self) -> VoltageResponseState {
        self.state
    }

    /// Restores checkpointed filter state. Validate it first with
    /// [`VoltageResponseState::validate`].
    pub(crate) fn restore(&mut self, state: VoltageResponseState) {
        self.state = state;
    }

    /// Clears both filters: the inverter is tripped or its grid-code layer
    /// is disabled, so the excursion it rides no longer carries a response.
    pub(crate) fn reset(&mut self) {
        self.state = VoltageResponseState::default();
    }

    /// The autonomous Volt-VAR request for this step, in bus VAR (positive
    /// absorbing), or `None` when the profile configures no Volt-VAR curve.
    ///
    /// The request lags the curve's target by the profile's open-loop
    /// response time, starting from the reactive power the inverter
    /// delivered last step, so a voltage step produces the standard's
    /// response curve rather than a jump. `active_power_w` is the inverter's
    /// active-power throughput before the voltage response shapes it: at
    /// exactly zero the request is zero unless the profile opts into
    /// nighttime reactive support.
    ///
    /// `dt_s` must be positive and finite.
    pub(crate) fn volt_var_request_var(
        &mut self,
        v_pu: f64,
        dt_s: f64,
        active_power_w: f64,
    ) -> Option<f64> {
        let curve = self.volt_var?;
        debug_assert!(
            dt_s > 0.0 && dt_s.is_finite(),
            "the timestep is validated upstream"
        );
        debug_assert!(
            v_pu.is_finite(),
            "the caller trips on a non-finite bus voltage"
        );
        if active_power_w == 0.0 && !curve.q_at_night {
            self.state.vv_q_lpf_var = 0.0;
            return Some(0.0);
        }
        let target_var = curve.q_bus_var(v_pu, self.rating.s_rated_va);
        let alpha = open_loop_alpha(dt_s, curve.open_loop_response_time_s);
        self.state.vv_q_lpf_var = lag(self.state.vv_q_lpf_var, target_var, alpha);
        Some(self.state.vv_q_lpf_var)
    }

    /// Records the reactive power this step actually delivered, in bus VAR,
    /// so the next request ramps from the delivered value instead of from a
    /// request the VA circle or an external override replaced.
    pub(crate) fn volt_var_track_delivered(&mut self, q_var: f64) {
        debug_assert!(q_var.is_finite(), "a delivered reactive power is finite");
        self.state.vv_q_lpf_var = q_var;
    }

    /// The Volt-Watt active-power ceiling for this step, in W in IEEE
    /// injection-positive space (negative requests charging), or `None` when
    /// the profile configures no Volt-Watt curve.
    ///
    /// The ceiling lags the curve's target by the profile's open-loop
    /// response time. The ramp starts from the curve's continuous-operation
    /// plateau (`p1`), so an over-voltage curtails from the ceiling the
    /// inverter ran without rather than jumping to the new one; the ceiling
    /// is a limit, never a command, so an inverter delivering below it is
    /// untouched.
    ///
    /// `dt_s` must be positive and finite.
    pub(crate) fn volt_watt_ceiling_w(
        &mut self,
        v_pu: f64,
        dt_s: f64,
        p_charge_max_w: f64,
    ) -> Option<f64> {
        let curve = self.volt_watt?;
        debug_assert!(
            dt_s > 0.0 && dt_s.is_finite(),
            "the timestep is validated upstream"
        );
        debug_assert!(
            v_pu.is_finite(),
            "the caller trips on a non-finite bus voltage"
        );
        let target_w = curve.p_limit_w(v_pu, self.rating.p_max_w, p_charge_max_w);
        let from_w = self
            .state
            .vw_p_lpf_w
            .unwrap_or(curve.p1_pu * self.rating.p_max_w);
        let alpha = open_loop_alpha(dt_s, curve.open_loop_response_time_s);
        let ceiling_w = lag(from_w, target_w, alpha);
        self.state.vw_p_lpf_w = Some(ceiling_w);
        Some(ceiling_w)
    }
}

/// One step of a first-order lag. A coefficient of one snaps to the target
/// bitwise: the instant mode is algebraic, not a `from + (target - from)`
/// round trip that can land an ULP off the target.
fn lag(from: f64, target: f64, alpha: f64) -> f64 {
    if alpha >= 1.0 {
        target
    } else {
        from + alpha * (target - from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "TestDER";

    fn category_b_var() -> VoltVarCurve {
        VoltVarSettings::default()
            .resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
            .expect("the Category B defaults resolve")
    }

    fn category_b_watt(technology: Der1547Technology) -> VoltWattCurve {
        VoltWattSettings::default()
            .resolve_with_defaults(technology, OWNER)
            .expect("the Category B defaults resolve")
    }

    /// The resolved curve is the standard's own curve: every breakpoint and
    /// every segment between them, in IEEE injection-positive space, plus
    /// the single conversion to the bus convention. Reading the curve in the
    /// bus convention instead would flip every sign here.
    #[test]
    fn the_volt_var_curve_matches_the_category_b_table() {
        let curve = category_b_var();
        assert_eq!(
            (
                curve.v1_pu,
                curve.v2_pu,
                curve.v3_pu,
                curve.v4_pu,
                curve.q1_pu,
                curve.q2_pu,
                curve.q3_pu,
                curve.q4_pu
            ),
            (0.92, 0.98, 1.02, 1.08, 0.44, 0.0, 0.0, -0.44),
            "the Category B Table 8 coordinates"
        );
        assert_eq!(curve.open_loop_response_time_s, 5.0);
        assert!(!curve.q_at_night, "a generation inverter idles at night");

        // Below V1 the curve holds the injection limit; above V4 the
        // absorption limit; the segments between breakpoints interpolate.
        assert_eq!(curve.q_injection_pu(0.80), 0.44);
        assert_eq!(curve.q_injection_pu(0.92), 0.44);
        assert!((curve.q_injection_pu(0.95) - 0.22).abs() < 1e-12);
        assert_eq!(curve.q_injection_pu(0.98), 0.0);
        assert_eq!(curve.q_injection_pu(1.00), 0.0);
        assert_eq!(curve.q_injection_pu(1.02), 0.0);
        assert!((curve.q_injection_pu(1.05) + 0.22).abs() < 1e-12);
        assert_eq!(curve.q_injection_pu(1.08), -0.44);
        assert_eq!(curve.q_injection_pu(1.20), -0.44);

        // One conversion to the bus convention: +Q absorbs an over-voltage
        // and -Q injects on an under-voltage.
        assert_eq!(curve.q_bus_var(0.92, 10_000.0), -4_400.0);
        assert_eq!(curve.q_bus_var(1.08, 10_000.0), 4_400.0);
        assert_eq!(curve.q_bus_var(1.00, 10_000.0), 0.0);
    }

    /// A zero-width deadband (`V2 == V3`, the standard's zero-demand band
    /// collapsed) is representable and requests exactly zero at its single
    /// breakpoint, with the ramps on either side unchanged.
    #[test]
    fn a_zero_deadband_requests_zero_at_its_single_breakpoint() {
        let curve = VoltVarSettings {
            v2_pu: Some(1.0),
            v3_pu: Some(1.0),
            q2_pu: Some(0.0),
            q3_pu: Some(0.0),
            ..Default::default()
        }
        .resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
        .expect("a zero deadband is representable");
        assert_eq!(curve.q_injection_pu(1.0), 0.0);
        assert!(curve.q_injection_pu(0.999_999) > 0.0);
        assert!(curve.q_injection_pu(1.000_001) < 0.0);

        // The default deadband holds exactly zero across its whole width.
        let default = category_b_var();
        for v in [0.98, 1.0, 1.02] {
            assert_eq!(
                default.q_injection_pu(v),
                0.0,
                "no reactive demand at {v} pu"
            );
        }
        assert!(default.q_injection_pu(0.979_999) > 0.0);
        assert!(default.q_injection_pu(1.020_001) < 0.0);
    }

    /// The operator can shift the whole curve, and a curve that cannot
    /// describe a monotone droop fails closed naming the field.
    #[test]
    fn invalid_volt_var_coordinates_fail_closed() {
        let cases: [(&str, VoltVarSettings); 6] = [
            (
                "v1_pu",
                VoltVarSettings {
                    v1_pu: Some(0.0),
                    ..Default::default()
                },
            ),
            (
                "v1_pu",
                VoltVarSettings {
                    v1_pu: Some(1.05),
                    ..Default::default()
                },
            ),
            (
                "q1_pu",
                VoltVarSettings {
                    q1_pu: Some(1.5),
                    ..Default::default()
                },
            ),
            (
                "q4_pu",
                VoltVarSettings {
                    q4_pu: Some(0.1),
                    ..Default::default()
                },
            ),
            (
                "q2_pu",
                VoltVarSettings {
                    q2_pu: Some(0.5),
                    ..Default::default()
                },
            ),
            (
                "open_loop_response_time_s",
                VoltVarSettings {
                    open_loop_response_time_s: Some(-1.0),
                    ..Default::default()
                },
            ),
        ];
        for (field, settings) in cases {
            let err = settings
                .resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
                .expect_err("an invalid coordinate must fail closed");
            assert!(
                err.to_string().contains(field),
                "the error names {field}: {err}"
            );
        }
        let nan = VoltVarSettings {
            v2_pu: Some(f64::NAN),
            ..Default::default()
        };
        assert!(
            nan.resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
                .is_err()
        );

        // A narrower, weaker curve is a supported operator setting.
        let shifted = VoltVarSettings {
            v1_pu: Some(0.94),
            v4_pu: Some(1.06),
            q1_pu: Some(0.30),
            q4_pu: Some(-0.30),
            open_loop_response_time_s: Some(0.0),
            ..Default::default()
        }
        .resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
        .expect("a shifted curve resolves");
        assert_eq!(shifted.q_injection_pu(0.94), 0.30);
        assert_eq!(shifted.q_injection_pu(1.06), -0.30);
        assert_eq!(shifted.open_loop_response_time_s, 0.0);
    }

    #[test]
    fn a_custom_volt_var_profile_requires_every_field() {
        let err = VoltVarSettings {
            v1_pu: Some(0.9),
            q4_pu: Some(-0.4),
            ..Default::default()
        }
        .resolve_required(Der1547Technology::NonSynchronous, OWNER)
        .expect_err("a partial custom curve must fail closed");
        let message = err.to_string();
        assert!(message.contains("v2_pu"), "{message}");
        assert!(message.contains("q1_pu"), "{message}");
        assert!(message.contains("open_loop_response_time_s"), "{message}");
    }

    /// The nighttime policy is the technology's, not a fixed default: a
    /// storage inverter stays reactive at zero active power unless the
    /// operator opts out.
    #[test]
    fn the_nighttime_policy_defaults_to_the_technology() {
        let pv = category_b_var();
        assert!(!pv.q_at_night);
        let storage = VoltVarSettings::default()
            .resolve_with_defaults(Der1547Technology::EnergyStorage, OWNER)
            .expect("the defaults resolve");
        assert!(storage.q_at_night);
        let opt_out = VoltVarSettings {
            q_at_night: Some(false),
            ..Default::default()
        }
        .resolve_with_defaults(Der1547Technology::EnergyStorage, OWNER)
        .expect("the opt-out resolves");
        assert!(!opt_out.q_at_night);
    }

    /// The open-loop response time is the standard's 90-percent-at-T_r
    /// exponential: at `dt = T_r / 5` five steps reach 90 percent, a step
    /// spanning the response time lands on the target bitwise, and a zero
    /// response time is the algebraic instant mode.
    #[test]
    fn the_open_loop_response_reaches_ninety_percent_at_the_response_time() {
        let alpha = open_loop_alpha(1.0, 5.0);
        let mut value = 0.0;
        for _ in 0..5 {
            value = lag(value, 1.0, alpha);
        }
        assert!(
            (value - 0.9).abs() < 1e-12,
            "90 percent of a step change at t = T_r, got {value}"
        );
        // A 900 s step spans the 5 s and the 10 s response times: alpha is
        // exactly 1.0 (expm1 saturates at -1) and the target applies bitwise.
        for response_time_s in [5.0, 10.0] {
            assert_eq!(open_loop_alpha(900.0, response_time_s), 1.0);
        }
        assert_eq!(open_loop_alpha(1.0, 0.0), 1.0);
        assert_eq!(lag(0.25, 1.0, open_loop_alpha(1.0, 0.0)), 1.0);
        // The fraction is monotone in the step and exact in the small-step
        // limit where a `1 - exp(-x)` form would cancel.
        assert!(open_loop_alpha(0.5, 5.0) < alpha);
        assert!(open_loop_alpha(1.0, 5.0) < 1.0);
        assert!((open_loop_alpha(1e-9, 5.0) - 1e-9 * std::f64::consts::LN_10 / 5.0).abs() < 1e-18);
    }

    /// The request follows the curve target through the open-loop response
    /// time, and the delivered value is what the next step ramps from:
    /// anti-windup keeps the request at what the inverter actually produced
    /// through a VA-circle clip, so the release step cannot unwind a
    /// request the hardware never delivered.
    #[test]
    fn the_request_lags_the_curve_and_tracks_the_delivered_power() {
        let mut response = VoltageResponse::new(
            Some(category_b_var()),
            None,
            DerRating {
                p_max_w: 10_000.0,
                s_rated_va: 10_000.0,
            },
        );
        // A step to the V1 breakpoint asks for -4400 var (injecting). The
        // first 1 s step of a 5 s response covers 20 percent of the gap.
        let first = response
            .volt_var_request_var(0.92, 1.0, 5_000.0)
            .expect("a configured curve requests reactive power");
        let alpha = open_loop_alpha(1.0, 5.0);
        assert!((first - alpha * -4_400.0).abs() < 1e-9, "{first}");

        // The VA circle delivers less than requested: the tracker records
        // the delivered value, and the next request ramps from there.
        response.volt_var_track_delivered(-1_000.0);
        let second = response
            .volt_var_request_var(0.92, 1.0, 5_000.0)
            .expect("a configured curve requests reactive power");
        let expected = -1_000.0 + alpha * (-4_400.0 + 1_000.0);
        assert!((second - expected).abs() < 1e-9, "{second} vs {expected}");
        assert!(
            second > -4_400.0 && second < first,
            "a clipped step must not wind the request further than the delivered power"
        );

        // An external reactive override is the same tracker: releasing it
        // starts the autonomous response from what the inverter was actually
        // delivering, never from a request the override replaced.
        response.volt_var_track_delivered(2_500.0);
        let released = response
            .volt_var_request_var(0.92, 1.0, 5_000.0)
            .expect("a configured curve requests reactive power");
        assert!(
            released < 2_500.0 && released > -4_400.0,
            "the release ramps from the delivered override, got {released}"
        );
        assert!(
            (released - (2_500.0 + alpha * (-4_400.0 - 2_500.0))).abs() < 1e-9,
            "one open-loop step away from the override"
        );

        // Five unclipped seconds reach exactly 90 percent of the request.
        let mut response = VoltageResponse::new(
            Some(category_b_var()),
            None,
            DerRating {
                p_max_w: 10_000.0,
                s_rated_va: 10_000.0,
            },
        );
        let mut request = 0.0;
        for _ in 0..5 {
            request = response
                .volt_var_request_var(0.92, 1.0, 5_000.0)
                .expect("a configured curve requests reactive power");
            response.volt_var_track_delivered(request);
        }
        assert!((request - -3_960.0).abs() < 1e-9, "90 percent of -4400 var");
    }

    /// A profile without a curve requests nothing, and a generation inverter
    /// parked at zero active power provides nothing unless it opts into
    /// nighttime reactive support.
    #[test]
    fn the_request_is_absent_without_a_curve_and_zero_at_night() {
        let rating = DerRating {
            p_max_w: 10_000.0,
            s_rated_va: 10_000.0,
        };
        let mut bare = VoltageResponse::new(None, None, rating);
        assert_eq!(bare.volt_var_request_var(0.90, 1.0, 5_000.0), None);
        assert_eq!(bare.volt_watt_ceiling_w(1.20, 1.0, 0.0), None);

        let mut pv = VoltageResponse::new(Some(category_b_var()), None, rating);
        assert_eq!(
            pv.volt_var_request_var(0.90, 900.0, 0.0),
            Some(0.0),
            "a PV array at night idles its inverter"
        );
        assert_eq!(
            pv.volt_var_request_var(0.90, 900.0, 5_000.0),
            Some(-4_400.0),
            "the daylight response is unchanged"
        );

        let storage = VoltVarSettings::default()
            .resolve_with_defaults(Der1547Technology::EnergyStorage, OWNER)
            .expect("the defaults resolve");
        let mut statcom = VoltageResponse::new(Some(storage), None, rating);
        assert_eq!(
            statcom.volt_var_request_var(0.90, 900.0, 0.0),
            Some(-4_400.0),
            "a grid-connected storage inverter stays reactive at zero power"
        );
    }

    /// With nighttime support disabled, reaching zero active power suppresses
    /// a response that was already in flight instead of lagging it into the
    /// night. Clearing the filter also gives the next daylight response a
    /// fresh start rather than resuming the old excursion.
    #[test]
    fn zero_active_power_suppresses_an_existing_response_without_nighttime_support() {
        let mut response = VoltageResponse::new(
            Some(category_b_var()),
            None,
            DerRating {
                p_max_w: 10_000.0,
                s_rated_va: 10_000.0,
            },
        );
        let daylight = response
            .volt_var_request_var(0.90, 900.0, 5_000.0)
            .expect("a configured curve requests reactive power");
        assert_eq!(daylight, -4_400.0);
        response.volt_var_track_delivered(daylight);

        assert_eq!(
            response.volt_var_request_var(0.90, 1.0, 0.0),
            Some(0.0),
            "a generation inverter at zero active power idles its inverter"
        );
        assert_eq!(response.state().vv_q_lpf_var, 0.0);
    }

    /// The Volt-Watt ceiling holds at the continuous-operation plateau up to
    /// V1, reaches P2 at V2, and interpolates between them. The lag starts
    /// the ceiling at the plateau the inverter ran without, so an
    /// over-voltage curtails progressively rather than in one step.
    #[test]
    fn the_volt_watt_ceiling_matches_the_category_b_table() {
        let curve = category_b_watt(Der1547Technology::NonSynchronous);
        assert_eq!(
            (curve.v1_pu, curve.v2_pu, curve.p1_pu, curve.p2_pu),
            (1.06, 1.10, 1.0, 0.0)
        );
        assert_eq!(curve.open_loop_response_time_s, 10.0);
        let rate = (10_000.0, 0.0);
        assert_eq!(curve.p_limit_w(1.0, rate.0, rate.1), 10_000.0);
        assert_eq!(curve.p_limit_w(1.06, rate.0, rate.1), 10_000.0);
        assert!((curve.p_limit_w(1.08, rate.0, rate.1) - 5_000.0).abs() < 1e-9);
        assert_eq!(curve.p_limit_w(1.10, rate.0, rate.1), 0.0);
        assert_eq!(curve.p_limit_w(1.20, rate.0, rate.1), 0.0);

        // The 10 s response: the first 1 s step closes 20.57 percent of the
        // gap from the plateau to the new ceiling.
        let mut response = VoltageResponse::new(
            None,
            Some(curve),
            DerRating {
                p_max_w: 10_000.0,
                s_rated_va: 10_000.0,
            },
        );
        let alpha = open_loop_alpha(1.0, 10.0);
        let first = response
            .volt_watt_ceiling_w(1.10, 1.0, 0.0)
            .expect("a configured curve caps active power");
        assert!(
            (first - (10_000.0 - alpha * 10_000.0)).abs() < 1e-9,
            "{first}"
        );
        // Under the plateau voltage the ceiling climbs back to full without
        // ever exceeding it.
        let back = response
            .volt_watt_ceiling_w(1.0, 900.0, 0.0)
            .expect("a configured curve caps active power");
        assert_eq!(back, 10_000.0);
    }

    /// A storage Volt-Watt curve may request charging: the negative ceiling
    /// scales by the charge rating and the composition bounds it by the
    /// inverter's injection floor.
    #[test]
    fn a_signed_storage_ceiling_requests_charge_within_the_charge_rating() {
        let curve = VoltWattSettings {
            p2_pu: Some(-1.0),
            ..Default::default()
        }
        .resolve_with_defaults(Der1547Technology::EnergyStorage, OWNER)
        .expect("storage may request charging");
        let mut response = VoltageResponse::new(
            None,
            Some(curve),
            DerRating {
                p_max_w: 5_000.0,
                s_rated_va: 5_000.0,
            },
        );
        let ceiling = response
            .volt_watt_ceiling_w(1.20, 900.0, 3_000.0)
            .expect("a configured curve caps active power");
        assert_eq!(
            ceiling, -3_000.0,
            "a full charge request at the charge rating"
        );

        // The same curve is rejected for a generation inverter.
        let err = VoltWattSettings {
            p2_pu: Some(-1.0),
            ..Default::default()
        }
        .resolve_with_defaults(Der1547Technology::NonSynchronous, OWNER)
        .expect_err("a generator cannot charge");
        assert!(err.to_string().contains("p2_pu"), "{err}");
    }

    #[test]
    fn invalid_volt_watt_coordinates_fail_closed() {
        let cases: [(&str, VoltWattSettings); 4] = [
            (
                "v2_pu",
                VoltWattSettings {
                    v2_pu: Some(1.0),
                    ..Default::default()
                },
            ),
            (
                "p1_pu",
                VoltWattSettings {
                    p1_pu: Some(1.5),
                    ..Default::default()
                },
            ),
            (
                "p2_pu",
                VoltWattSettings {
                    p2_pu: Some(0.5),
                    p1_pu: Some(0.2),
                    ..Default::default()
                },
            ),
            (
                "open_loop_response_time_s",
                VoltWattSettings {
                    open_loop_response_time_s: Some(-1.0),
                    ..Default::default()
                },
            ),
        ];
        for (field, settings) in cases {
            let err = settings
                .resolve_with_defaults(Der1547Technology::EnergyStorage, OWNER)
                .expect_err("an invalid coordinate must fail closed");
            assert!(
                err.to_string().contains(field),
                "the error names {field}: {err}"
            );
        }
        let missing = VoltWattSettings::default()
            .resolve_required(Der1547Technology::NonSynchronous, OWNER)
            .expect_err("a custom curve needs every field");
        assert!(missing.to_string().contains("v1_pu"), "{missing}");
    }

    /// The signed composition: at the default ceiling of zero an existing
    /// charge is preserved and export stops; a negative ceiling requests
    /// charging the floor bounds; the availability caps last.
    #[test]
    fn the_signed_composition_preserves_charge_and_bounds_it_by_the_floor() {
        let window = PowerWindow {
            available_w: 5_000.0,
            floor_w: -3_000.0,
        };
        assert_eq!(
            compose_power_reference_w(-2_000.0, 0.0, window),
            -2_000.0,
            "a charging pack keeps charging while export is capped at zero"
        );
        assert_eq!(
            compose_power_reference_w(4_000.0, 0.0, window),
            0.0,
            "export is capped at the ceiling"
        );
        assert_eq!(
            compose_power_reference_w(-2_000.0, -5_000.0, window),
            -3_000.0,
            "a charge request stops at the injection floor"
        );
        assert_eq!(
            compose_power_reference_w(-500.0, -1_000.0, window),
            -1_000.0,
            "the tighter of the two grid-support references governs"
        );
        assert_eq!(
            compose_power_reference_w(4_000.0, 5_000.0, window),
            4_000.0,
            "the availability is the last cap"
        );
        // A contradictory window (availability below the floor) leaves the
        // reference at the availability: the cap composes last.
        assert_eq!(
            compose_power_reference_w(
                4_000.0,
                5_000.0,
                PowerWindow {
                    available_w: -1_000.0,
                    floor_w: -3_000.0,
                }
            ),
            -1_000.0
        );
    }

    #[test]
    fn the_filter_state_round_trips_and_rejects_a_poisoned_value() {
        let state = VoltageResponseState {
            vv_q_lpf_var: -1_200.0,
            vw_p_lpf_w: Some(4_000.0),
        };
        state.validate(OWNER).expect("a live state validates");
        let mut response = VoltageResponse::new(
            Some(category_b_var()),
            Some(category_b_watt(Der1547Technology::NonSynchronous)),
            DerRating {
                p_max_w: 10_000.0,
                s_rated_va: 10_000.0,
            },
        );
        response.restore(state);
        assert_eq!(response.state(), state);
        response.reset();
        assert_eq!(response.state(), VoltageResponseState::default());

        for poisoned in [
            VoltageResponseState {
                vv_q_lpf_var: f64::NAN,
                vw_p_lpf_w: None,
            },
            VoltageResponseState {
                vv_q_lpf_var: 0.0,
                vw_p_lpf_w: Some(f64::INFINITY),
            },
        ] {
            assert!(
                poisoned.validate(OWNER).is_err(),
                "{poisoned:?} cannot have come from a checkpoint"
            );
        }
    }
}
