//! Control signal enum and associated types.
//!
//! Typed setpoints, power targets, SOC targets, and mode overrides that
//! flow from the control layer to equipment.

use bitflags::bitflags;
use serde::{Deserialize, Serialize};

use crate::{
    EvConnectionState, HaresError, IdealCapacityMode, OperatingMode, ProtocolId, ZoneId,
    validate_thermal_setpoint_deadband,
};

/// Target component for split duty cycle control (HPWH compressor vs backup element).
///
/// When `None`, the duty cycle applies to the entire equipment (default, backward-compatible).
/// When `Some(Compressor)` or `Some(BackupElement)`, the duty cycle targets only that component,
/// enabling fine-grained demand response (e.g., curtail compressor during peak but allow backup
/// for freeze protection).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DutyCycleComponent {
    /// Heat pump compressor (HPWH, ASHP).
    Compressor,
    /// Backup electric resistance element.
    BackupElement,
}

/// Demand response severity levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum DRLevel {
    Normal = 0,
    Moderate = 1,
    High = 2,
    Critical = 3,
    GridEmergency = 4,
}

impl DRLevel {
    /// The canonical integer code, the same value `as u8` yields, so a
    /// caller reading a code and a caller casting agree.
    #[must_use]
    pub fn as_code(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for DRLevel {
    type Error = HaresError;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self::Normal),
            1 => Ok(Self::Moderate),
            2 => Ok(Self::High),
            3 => Ok(Self::Critical),
            4 => Ok(Self::GridEmergency),
            _ => Err(HaresError::Control(format!(
                "unknown DRLevel discriminant: {v}"
            ))),
        }
    }
}

/// The effective event a `DemandResponse` signal commands: the level and
/// the duration that govern it, with the zero-length boundary resolved.
///
/// A duration is the wall-clock window the event covers, and the classes
/// that keep a countdown shed every step whose interval overlaps it, so a
/// window that ends between two timesteps sheds the full step it touches
/// last. `Some(0.0)` is a legal signal (a finite duration of at least zero)
/// whose window overlaps no step, so it resolves to no event at all (level
/// `Normal`, no countdown) rather than to a one-step shed of the step it
/// lands in. A negative duration cannot pass
/// [`ControlSignal::validate_numeric_bounds`]
/// and resolves the same way, so an unvalidated path cannot shed a step for
/// it either.
#[must_use]
pub fn demand_response_command(level: DRLevel, duration_s: Option<f64>) -> (DRLevel, Option<f64>) {
    match duration_s {
        Some(duration) if duration <= 0.0 => (DRLevel::Normal, None),
        _ => (level, duration_s),
    }
}

/// The numeric domain a [`ControlSignal`] field accepts, shared by the
/// validator and the RL action schema so the two boundaries cannot drift.
///
/// Every domain rejects NaN and infinities. The representation is a plain
/// enum with no heap storage so checking a value is inline and zero
/// allocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumericDomain {
    /// Any finite value.
    Finite,
    /// Any finite value greater than or equal to zero.
    NonNegative,
    /// A finite value within the closed interval `[min, max]`.
    Inclusive { min: f64, max: f64 },
}

impl NumericDomain {
    /// Whether `value` lies inside the domain. NaN and infinities never do.
    #[must_use]
    pub const fn contains(self, value: f64) -> bool {
        if !value.is_finite() {
            return false;
        }
        match self {
            Self::Finite => true,
            Self::NonNegative => value >= 0.0,
            Self::Inclusive { min, max } => value >= min && value <= max,
        }
    }

    /// A short human-readable description of the domain for error messages.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Finite => "finite",
            Self::NonNegative => "finite and non-negative",
            Self::Inclusive { min, max } => {
                if min == -50.0 && max == 100.0 {
                    "[-50, 100]"
                } else if min == 0.0 && max == 60.0 {
                    "[0, 60]"
                } else if min == 0.0 && max == 1.0 {
                    "[0, 1]"
                } else if min == -20.0 && max == 20.0 {
                    "[-20, 20]"
                } else if min == 0.0 && max == 24.0 {
                    "[0, 24]"
                } else if min == 0.0 && max == 100.0 {
                    "[0, 100]"
                } else {
                    "a finite inclusive interval"
                }
            }
        }
    }
}

/// Any finite value.
pub const FINITE_DOMAIN: NumericDomain = NumericDomain::Finite;

/// Any finite value greater than or equal to zero.
pub const NON_NEGATIVE_DOMAIN: NumericDomain = NumericDomain::NonNegative;

/// A heating setpoint in degrees Celsius, `[-50, 100]`.
pub const HEATING_SETPOINT_DOMAIN: NumericDomain = NumericDomain::Inclusive {
    min: -50.0,
    max: 100.0,
};

/// A cooling setpoint in degrees Celsius, `[0, 60]`.
pub const COOLING_SETPOINT_DOMAIN: NumericDomain = NumericDomain::Inclusive {
    min: 0.0,
    max: 60.0,
};

/// A unit fraction, `[0, 1]`.
pub const UNIT_INTERVAL_DOMAIN: NumericDomain = NumericDomain::Inclusive { min: 0.0, max: 1.0 };

/// Ideal-capacity request for one zone of a multi-zone equipment unit.
///
/// The zone-scoped twin of [`ControlSignal::IdealCapacity`]: the same finite
/// capacity value and degraded flag, addressed to a specific [`ZoneId`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdealZoneCapacity {
    /// The zone the capacity request targets.
    pub zone: ZoneId,
    /// Required signed ideal capacity `[W]`: positive for heating, negative
    /// for cooling, and zero for no delivery.
    pub capacity_w: f64,
    /// True when the ideal capacity value is a degraded fallback
    /// (last-good capacity used after consecutive solver failures).
    /// False for normal, converged solver output.
    #[serde(default)]
    pub degraded: bool,
}

/// Typed external control signals consumed by equipment models.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlSignal {
    /// Absolute thermostat override.
    ///
    /// A named setpoint overrides that axis; an unnamed one follows the
    /// equipment's schedule. `deadband_c`, allowed only with a named
    /// setpoint, is the thermostat switching band the equipment adopts for
    /// the event, held to the range of its thermostat class (see
    /// [`crate::thermostat_band`]), and, on HVAC, the minimum
    /// cooling-heating gap. A signal that names no setpoint (and so no
    /// deadband), built by [`ControlSignal::thermal_release`], is the release
    /// form: it hands both axes back to the schedule and the band back to
    /// its configured value.
    ThermalSetpoint {
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        deadband_c: Option<f64>,
    },
    HumiditySetpoint {
        target_rh: f64,
        min_rh: Option<f64>,
        max_rh: Option<f64>,
    },
    PowerSetpoint {
        active_power_w: f64,
        reactive_power_var: Option<f64>,
        /// Minimum SOC floor constraint (e.g. from V2G/V2H discharge strategies).
        /// When set, equipment BMS should clamp discharge to respect this floor.
        #[serde(default)]
        min_soc: Option<f64>,
        /// Maximum SOC ceiling constraint.
        #[serde(default)]
        max_soc: Option<f64>,
    },
    PowerLimit {
        max_power_w: f64,
        ramp_rate_w_per_s: Option<f64>,
    },
    /// Pack-only charge-rate cap \[W\] for storage management schedules (for
    /// example `BmsMode::BackupReserve`'s `charge_rate_fraction * max_charge_w`).
    /// Caps battery pack charging without restricting discharge or a hybrid
    /// battery's shared-inverter PV delivery and export. `None` clears the cap.
    ChargePowerLimit {
        max_charge_w: Option<f64>,
    },
    SOCTarget {
        target_soc: f64,
        min_soc: Option<f64>,
        max_soc: Option<f64>,
    },
    ModeOverride {
        mode: OperatingMode,
    },
    /// The release form of [`ControlSignal::ModeOverride`]: it clears a
    /// stored mode override and hands the unit back to its own control
    /// (its thermostat, schedule, or load command). An event that forced a
    /// mode dispatches this when it ends, the way
    /// [`ControlSignal::thermal_release`] releases a setpoint override.
    ModeOverrideRelease,
    DutyCycle {
        on_fraction: f64,
        period_s: Option<f64>,
        /// Optional component target for split duty cycle control.
        /// `None` = apply to entire equipment (default). `Some(Compressor)` or
        /// `Some(BackupElement)` targets a single component (HPWH/ASHP).
        #[serde(default)]
        component: Option<DutyCycleComponent>,
    },
    LoadFraction {
        fraction: f64,
    },
    GridConnect {
        connected: bool,
    },
    SelfConsumption {
        enabled: bool,
        solar_only_charging: bool,
    },
    DemandResponse {
        level: DRLevel,
        /// The event's window \[s\]. `None` holds until an explicit `Normal`
        /// arrives; a positive duration sheds every step its window
        /// overlaps, a partial final step included (see
        /// [`demand_response_command`]), so `Some(0.0)` is an event that
        /// covers no step.
        duration_s: Option<f64>,
    },
    ProtocolNative {
        protocol: ProtocolId,
        payload: Vec<u8>,
    },
    CurtailmentPercent {
        percent: f64,
    },
    ReactiveSetpoint {
        var: f64,
    },
    PowerFactorSetpoint {
        power_factor: f64,
    },
    InverterPriorityMode {
        priority: InverterPriority,
    },
    IdealCapacity {
        capacity_w: f64,
        /// True when the ideal capacity value is a degraded fallback
        /// (last-good capacity used after consecutive solver failures).
        /// False for normal, converged solver output.
        #[serde(default)]
        degraded: bool,
    },
    /// Relative setpoint adjustment applied on top of the equipment's current
    /// effective setpoints. Positive `heating_delta_c` raises the heating
    /// setpoint; positive `cooling_delta_c` raises the cooling setpoint.
    ThermalSetpointDelta {
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    },
    /// Override the ideal capacity mode at runtime (Auto/On/Off).
    IdealCapacityModeOverride {
        mode: IdealCapacityMode,
    },
    /// Set EV connection state (HomePluggedIn, AwayPluggedIn, Disconnected).
    EvPlugIn {
        state: EvConnectionState,
    },
    /// Deduct driving energy from EV SOC. Only valid when Disconnected.
    EvDrive {
        energy_j: f64,
    },
    /// Set external charger power for away charging. Only valid when AwayPluggedIn.
    EvAwayCharge {
        power_w: f64,
    },
    /// Tell EV BMS to be at target_soc by departure_hour.
    EvSetReadyBy {
        departure_hour: f64,
        target_soc: f64,
    },
    /// Clear the EV BMS's latched ready-by deadline. A deadline whose trip
    /// was cancelled must not keep raising the charging destination,
    /// pacing the pack, or holding the discharge floor: the driver's
    /// trip-cancellation path dispatches this beside consuming the day's
    /// event.
    EvClearReadyBy,
    /// Defer the next event/cycle start by `delay_s` seconds. Cannot be applied
    /// to an already-active event.
    EventDelay {
        delay_s: f64,
    },
    /// Limit maximum capacity to a fraction of rated capacity [0, 1].
    /// OCHRE HVAC.py: `ext_capacity_frac` -- clips ideal capacity output to
    /// `capacity_max * fraction`. Only meaningful for ideal-capacity equipment.
    MaxCapacityFraction {
        fraction: f64,
    },
    /// Legacy per-zone non-HVAC convective share of the sensible input
    /// column (W). Built-in actors no longer dispatch this signal and
    /// built-in HVAC accepts it as a no-op. It remains available to external
    /// controllers and custom equipment; equipment serving another zone
    /// ignores the signal.
    NonHvacZoneInput {
        zone: ZoneId,
        watts: f64,
    },
    /// The release form of the external reactive-power overrides
    /// ([`ControlSignal::ReactiveSetpoint`],
    /// [`ControlSignal::PowerSetpoint`]'s `reactive_power_var`, and
    /// [`ControlSignal::PowerFactorSetpoint`]). It carries no value and
    /// hands the inverter's reactive output back to its own control, which
    /// is the autonomous Volt-VAR curve when one is configured and the
    /// baseline power-factor curve otherwise. A controller that commanded
    /// an external Q or PF override dispatches this when the override ends,
    /// the way [`ControlSignal::mode_release`] releases a mode override.
    ReactiveModeRelease,
    /// Persistent zero-order-hold multiplier applied to a load's runtime
    /// draw, independent of its configured baseline and of `LoadFraction`.
    ///
    /// Finite values `>= 0.0` are valid, including values above `1.0`; `-0.0`
    /// is canonicalized to `+0.0` where a consumer latches the value.
    UsageMultiplier {
        multiplier: f64,
    },
    /// Zone-scoped ideal-capacity request for one zone of a multi-zone unit.
    IdealCapacityForZone(IdealZoneCapacity),
    /// Zone-scoped absolute thermostat override for one zone of a multi-zone
    /// unit; the fields and bounds match [`ControlSignal::ThermalSetpoint`].
    ZoneThermalSetpoint {
        zone: ZoneId,
        heating_setpoint_c: Option<f64>,
        cooling_setpoint_c: Option<f64>,
        deadband_c: Option<f64>,
    },
    /// Zone-scoped relative setpoint adjustment for one zone of a multi-zone
    /// unit; the fields and bounds match [`ControlSignal::ThermalSetpointDelta`].
    ZoneThermalSetpointDelta {
        zone: ZoneId,
        heating_delta_c: Option<f64>,
        cooling_delta_c: Option<f64>,
    },
    /// Zone-scoped mode override for one zone of a multi-zone unit. `None`
    /// releases the zone head's mode override back to normal control.
    ZoneModeOverride {
        zone: ZoneId,
        mode: Option<OperatingMode>,
    },
}

/// Inverter priority mode for smart inverter Watt/Var/CPF dispatch.
///
/// Within the apparent-power rating a request passes unchanged in every
/// mode; the modes govern only an overloaded request:
///
/// - [`InverterPriority::Watt`]: hold active power and clip reactive power
///   to the remaining VA-circle headroom.
/// - [`InverterPriority::Var`]: hold reactive power and curtail active power
///   to the remaining VA-circle headroom.
/// - [`InverterPriority::Cpf`]: scale both components to the rating while
///   preserving their requested ratio.
///
/// Under the continuous circle, zero active power does not by itself suppress
/// reactive power in any mode. Legacy paths without a configured voltage
/// response may additionally apply their minimum-power-factor limit. The
/// constructed default is Watt: active-power priority, matching the battery's
/// and EV's legacy kVA clamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InverterPriority {
    Watt,
    Var,
    Cpf,
}

bitflags! {
    /// Equipment-declared set of supported control signal families.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct ControlCapabilities: u32 {
        const POWER_SETPOINT = 1 << 0;
        const SOC_TARGET = 1 << 1;
        const THERMAL_SETPOINT = 1 << 2;
        const POWER_LIMIT = 1 << 3;
        const MODE_OVERRIDE = 1 << 4;
        const DUTY_CYCLE = 1 << 5;
        const LOAD_FRACTION = 1 << 6;
        const GRID_CONNECT = 1 << 7;
        const SELF_CONSUMPTION = 1 << 8;
        const DEMAND_RESPONSE = 1 << 9;
        const PROTOCOL_NATIVE = 1 << 10;
        const HUMIDITY_SETPOINT = 1 << 11;
        const CURTAILMENT_PERCENT = 1 << 12;
        const REACTIVE_SETPOINT = 1 << 13;
        const POWER_FACTOR_SETPOINT = 1 << 14;
        const INVERTER_PRIORITY_MODE = 1 << 15;
        const IDEAL_CAPACITY = 1 << 16;
        const THERMAL_SETPOINT_DELTA = 1 << 17;
        const IDEAL_CAPACITY_MODE_OVERRIDE = 1 << 18;
        const EV_PLUG_IN = 1 << 19;
        const EV_DRIVE = 1 << 20;
        const EV_AWAY_CHARGE = 1 << 21;
        const EV_SET_READY_BY = 1 << 22;
        const EVENT_DELAY = 1 << 23;
        const MAX_CAPACITY_FRACTION = 1 << 24;
        const NON_HVAC_ZONE_INPUT = 1 << 25;
        const USAGE_MULTIPLIER = 1 << 26;
        const ZONE_SCOPED_CONTROL = 1 << 27;
    }
}

impl ControlSignal {
    /// The release form of [`ControlSignal::ThermalSetpoint`]: it names no
    /// setpoint and carries no band, and hands the thermostat back to its
    /// schedule (a water heater: its configured setpoint) and its configured
    /// band. OCHRE keeps an external water-heater setpoint until a
    /// `{'Setpoint': None}` (`WaterHeater.py`); this release is that reset,
    /// applied to every thermostat alike.
    #[must_use]
    pub const fn thermal_release() -> Self {
        Self::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            deadband_c: None,
        }
    }

    /// The release form of [`ControlSignal::ModeOverride`]; see the
    /// variant. OCHRE's external controls re-apply (and so release) their
    /// forcing every timestep (`HVAC.py` `update_external_control`), and
    /// EnergyPlus availability schedules force a unit only while the
    /// schedule holds the unit unavailable; this release is that end of
    /// the forcing, applied to a stored override.
    #[must_use]
    pub const fn mode_release() -> Self {
        Self::ModeOverrideRelease
    }

    /// Returns `true` for signals whose only effect is updating connection or
    /// mode state (idempotent assignments). These can be applied eagerly before
    /// queuing so that subsequent signals in the same timestep see the updated
    /// state when validated.
    pub fn is_immediate_state_update(&self) -> bool {
        matches!(self, Self::EvPlugIn { .. })
    }

    /// Validate numeric bounds for every `ControlSignal` variant.
    ///
    /// Per-variant range checks reject physically impossible or numerically
    /// dangerous values (NaN, ±∞, out-of-range) that would corrupt simulation
    /// state. The trait boundary (`Equipment::apply_control`) calls this
    /// before dispatching to equipment-specific logic.
    ///
    /// Variants with no numeric fields (mode/boolean/enum signals) trivially
    /// return `Ok(())`.
    pub fn validate_numeric_bounds(&self) -> Result<(), HaresError> {
        match self {
            Self::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => validate_thermal_setpoint_signal(
                "ThermalSetpoint",
                *heating_setpoint_c,
                *cooling_setpoint_c,
                *deadband_c,
            )?,
            Self::ZoneThermalSetpoint {
                zone: _,
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c,
            } => validate_thermal_setpoint_signal(
                "ZoneThermalSetpoint",
                *heating_setpoint_c,
                *cooling_setpoint_c,
                *deadband_c,
            )?,
            Self::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*target_rh) {
                    return Err(HaresError::Control(format!(
                        "HumiditySetpoint target_rh invalid: {target_rh}, expected [0, 1]"
                    )));
                }
                if let Some(r) = min_rh {
                    if !UNIT_INTERVAL_DOMAIN.contains(*r) {
                        return Err(HaresError::Control(format!(
                            "HumiditySetpoint min_rh invalid: {r}, expected [0, 1]"
                        )));
                    }
                    if *r >= *target_rh {
                        return Err(HaresError::Control(format!(
                            "HumiditySetpoint min_rh ({r}) must be < target_rh ({target_rh})"
                        )));
                    }
                }
                if let Some(r) = max_rh {
                    if !UNIT_INTERVAL_DOMAIN.contains(*r) {
                        return Err(HaresError::Control(format!(
                            "HumiditySetpoint max_rh invalid: {r}, expected [0, 1]"
                        )));
                    }
                    if *r <= *target_rh {
                        return Err(HaresError::Control(format!(
                            "HumiditySetpoint max_rh ({r}) must be > target_rh ({target_rh})"
                        )));
                    }
                }
            }
            Self::PowerSetpoint {
                active_power_w,
                reactive_power_var,
                min_soc,
                max_soc,
            } => {
                if !FINITE_DOMAIN.contains(*active_power_w) {
                    return Err(HaresError::Control(format!(
                        "PowerSetpoint active_power_w must be finite, got {active_power_w}"
                    )));
                }
                if let Some(r) = reactive_power_var
                    && !FINITE_DOMAIN.contains(*r)
                {
                    return Err(HaresError::Control(format!(
                        "PowerSetpoint reactive_power_var must be finite, got {r}"
                    )));
                }
                // The SOC window carries the same semantics as SOCTarget's
                // window (a discharge floor / charge ceiling); validate it
                // with the same rules so a garbage window cannot reach any
                // equipment arm and be silently substituted downstream.
                if let Some(m) = min_soc
                    && !UNIT_INTERVAL_DOMAIN.contains(*m)
                {
                    return Err(HaresError::Control(format!(
                        "PowerSetpoint min_soc invalid: {m}, expected [0, 1]"
                    )));
                }
                if let Some(m) = max_soc
                    && !UNIT_INTERVAL_DOMAIN.contains(*m)
                {
                    return Err(HaresError::Control(format!(
                        "PowerSetpoint max_soc invalid: {m}, expected [0, 1]"
                    )));
                }
                if let (Some(min), Some(max)) = (min_soc, max_soc)
                    && min >= max
                {
                    return Err(HaresError::Control(format!(
                        "PowerSetpoint min_soc ({min}) must be < max_soc ({max})"
                    )));
                }
            }
            Self::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s,
            } => {
                if !NON_NEGATIVE_DOMAIN.contains(*max_power_w) {
                    return Err(HaresError::Control(format!(
                        "PowerLimit max_power_w must be finite and >= 0, got {max_power_w}"
                    )));
                }
                if let Some(r) = ramp_rate_w_per_s
                    && !NON_NEGATIVE_DOMAIN.contains(*r)
                {
                    return Err(HaresError::Control(format!(
                        "PowerLimit ramp_rate_w_per_s must be finite and >= 0, got {r}"
                    )));
                }
            }
            Self::ChargePowerLimit { max_charge_w } => {
                if let Some(w) = max_charge_w
                    && !NON_NEGATIVE_DOMAIN.contains(*w)
                {
                    return Err(HaresError::Control(format!(
                        "ChargePowerLimit max_charge_w must be finite and >= 0, got {w}"
                    )));
                }
            }
            Self::SOCTarget {
                target_soc,
                min_soc,
                max_soc,
            } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*target_soc) {
                    return Err(HaresError::Control(format!(
                        "SOCTarget target_soc invalid: {target_soc}, expected [0, 1]"
                    )));
                }
                if let Some(m) = min_soc
                    && !UNIT_INTERVAL_DOMAIN.contains(*m)
                {
                    return Err(HaresError::Control(format!(
                        "SOCTarget min_soc invalid: {m}, expected [0, 1]"
                    )));
                }
                if let Some(m) = max_soc
                    && !UNIT_INTERVAL_DOMAIN.contains(*m)
                {
                    return Err(HaresError::Control(format!(
                        "SOCTarget max_soc invalid: {m}, expected [0, 1]"
                    )));
                }
                if let (Some(min), Some(max)) = (min_soc, max_soc) {
                    if *min >= *max {
                        return Err(HaresError::Control(format!(
                            "SOCTarget min_soc ({min}) must be < max_soc ({max})"
                        )));
                    }
                    if *target_soc <= *min || *target_soc >= *max {
                        return Err(HaresError::Control(format!(
                            "SOCTarget target_soc ({target_soc}) must be in ({min}, {max})"
                        )));
                    }
                }
            }
            Self::ModeOverride { .. } => {}
            Self::ModeOverrideRelease => {}
            Self::DutyCycle {
                on_fraction,
                period_s,
                ..
            } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*on_fraction) {
                    return Err(HaresError::Control(format!(
                        "DutyCycle on_fraction invalid: {on_fraction}, expected [0, 1]"
                    )));
                }
                if let Some(p) = period_s
                    && !NON_NEGATIVE_DOMAIN.contains(*p)
                {
                    return Err(HaresError::Control(format!(
                        "DutyCycle period_s must be finite and >= 0, got {p}"
                    )));
                }
            }
            Self::LoadFraction { fraction } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*fraction) {
                    return Err(HaresError::Control(format!(
                        "LoadFraction fraction invalid: {fraction}, expected [0, 1]"
                    )));
                }
            }
            Self::GridConnect { .. } => {}
            Self::SelfConsumption { .. } => {}
            Self::DemandResponse {
                level: _,
                duration_s,
            } => {
                if let Some(d) = duration_s
                    && !NON_NEGATIVE_DOMAIN.contains(*d)
                {
                    return Err(HaresError::Control(format!(
                        "DemandResponse duration_s must be finite and >= 0, got {d}"
                    )));
                }
            }
            Self::ProtocolNative { .. } => {}
            Self::CurtailmentPercent { percent } => {
                if !(NumericDomain::Inclusive {
                    min: 0.0,
                    max: 100.0,
                })
                .contains(*percent)
                {
                    return Err(HaresError::Control(format!(
                        "CurtailmentPercent percent invalid: {percent}, expected [0, 100]"
                    )));
                }
            }
            Self::ReactiveSetpoint { var } => {
                if !FINITE_DOMAIN.contains(*var) {
                    return Err(HaresError::Control(format!(
                        "ReactiveSetpoint var must be finite, got {var}"
                    )));
                }
            }
            Self::PowerFactorSetpoint { power_factor } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*power_factor) {
                    return Err(HaresError::Control(format!(
                        "PowerFactorSetpoint power_factor invalid: {power_factor}, expected [0, 1]"
                    )));
                }
            }
            Self::InverterPriorityMode { .. } => {}
            Self::IdealCapacity {
                capacity_w,
                degraded: _,
            } => validate_finite_capacity("IdealCapacity", *capacity_w)?,
            Self::IdealCapacityForZone(IdealZoneCapacity { capacity_w, .. }) => {
                validate_finite_capacity("IdealCapacityForZone", *capacity_w)?;
            }
            Self::ThermalSetpointDelta {
                heating_delta_c,
                cooling_delta_c,
            } => validate_thermal_setpoint_delta_signal(
                "ThermalSetpointDelta",
                *heating_delta_c,
                *cooling_delta_c,
            )?,
            Self::ZoneThermalSetpointDelta {
                zone: _,
                heating_delta_c,
                cooling_delta_c,
            } => validate_thermal_setpoint_delta_signal(
                "ZoneThermalSetpointDelta",
                *heating_delta_c,
                *cooling_delta_c,
            )?,
            Self::ZoneModeOverride { .. } => {}
            Self::IdealCapacityModeOverride { .. } => {}
            Self::EvPlugIn { .. } => {}
            Self::EvDrive { energy_j } => {
                if !NON_NEGATIVE_DOMAIN.contains(*energy_j) {
                    return Err(HaresError::Control(format!(
                        "EvDrive energy_j must be finite and >= 0, got {energy_j}"
                    )));
                }
            }
            Self::EvAwayCharge { power_w } => {
                if !NON_NEGATIVE_DOMAIN.contains(*power_w) {
                    return Err(HaresError::Control(format!(
                        "EvAwayCharge power_w must be finite and >= 0, got {power_w}"
                    )));
                }
            }
            Self::EvSetReadyBy {
                departure_hour,
                target_soc,
            } => {
                if !(NumericDomain::Inclusive {
                    min: 0.0,
                    max: 24.0,
                })
                .contains(*departure_hour)
                {
                    return Err(HaresError::Control(format!(
                        "EvSetReadyBy departure_hour invalid: {departure_hour}, expected [0, 24]"
                    )));
                }
                if !UNIT_INTERVAL_DOMAIN.contains(*target_soc) {
                    return Err(HaresError::Control(format!(
                        "EvSetReadyBy target_soc invalid: {target_soc}, expected [0, 1]"
                    )));
                }
            }
            Self::EvClearReadyBy => {}
            Self::EventDelay { delay_s } => {
                if !NON_NEGATIVE_DOMAIN.contains(*delay_s) {
                    return Err(HaresError::Control(format!(
                        "EventDelay delay_s must be finite and >= 0, got {delay_s}"
                    )));
                }
            }
            Self::MaxCapacityFraction { fraction } => {
                if !UNIT_INTERVAL_DOMAIN.contains(*fraction) {
                    return Err(HaresError::Control(format!(
                        "MaxCapacityFraction fraction invalid: {fraction}, expected [0, 1]"
                    )));
                }
            }
            Self::NonHvacZoneInput { watts, .. } => {
                if !FINITE_DOMAIN.contains(*watts) {
                    return Err(HaresError::Control(format!(
                        "NonHvacZoneInput watts must be finite, got {watts}"
                    )));
                }
            }
            Self::ReactiveModeRelease => {}
            Self::UsageMultiplier { multiplier } => {
                validate_usage_multiplier(*multiplier)?;
            }
        }
        Ok(())
    }

    pub fn required_capability(&self) -> ControlCapabilities {
        match self {
            Self::ThermalSetpoint { .. } => ControlCapabilities::THERMAL_SETPOINT,
            Self::HumiditySetpoint { .. } => ControlCapabilities::HUMIDITY_SETPOINT,
            Self::PowerSetpoint { .. } => ControlCapabilities::POWER_SETPOINT,
            Self::PowerLimit { .. } => ControlCapabilities::POWER_LIMIT,
            Self::ChargePowerLimit { .. } => ControlCapabilities::POWER_LIMIT,
            Self::SOCTarget { .. } => ControlCapabilities::SOC_TARGET,
            Self::ModeOverride { .. } => ControlCapabilities::MODE_OVERRIDE,
            Self::ModeOverrideRelease => ControlCapabilities::MODE_OVERRIDE,
            Self::DutyCycle { .. } => ControlCapabilities::DUTY_CYCLE,
            Self::LoadFraction { .. } => ControlCapabilities::LOAD_FRACTION,
            Self::GridConnect { .. } => ControlCapabilities::GRID_CONNECT,
            Self::SelfConsumption { .. } => ControlCapabilities::SELF_CONSUMPTION,
            Self::DemandResponse { .. } => ControlCapabilities::DEMAND_RESPONSE,
            Self::ProtocolNative { .. } => ControlCapabilities::PROTOCOL_NATIVE,
            Self::CurtailmentPercent { .. } => ControlCapabilities::CURTAILMENT_PERCENT,
            Self::ReactiveSetpoint { .. } => ControlCapabilities::REACTIVE_SETPOINT,
            Self::PowerFactorSetpoint { .. } => ControlCapabilities::POWER_FACTOR_SETPOINT,
            Self::InverterPriorityMode { .. } => ControlCapabilities::INVERTER_PRIORITY_MODE,
            Self::IdealCapacity { .. } => ControlCapabilities::IDEAL_CAPACITY,
            Self::ThermalSetpointDelta { .. } => ControlCapabilities::THERMAL_SETPOINT_DELTA,
            Self::IdealCapacityModeOverride { .. } => {
                ControlCapabilities::IDEAL_CAPACITY_MODE_OVERRIDE
            }
            Self::EvPlugIn { .. } => ControlCapabilities::EV_PLUG_IN,
            Self::EvDrive { .. } => ControlCapabilities::EV_DRIVE,
            Self::EvAwayCharge { .. } => ControlCapabilities::EV_AWAY_CHARGE,
            Self::EvSetReadyBy { .. } => ControlCapabilities::EV_SET_READY_BY,
            Self::EvClearReadyBy => ControlCapabilities::EV_SET_READY_BY,
            Self::EventDelay { .. } => ControlCapabilities::EVENT_DELAY,
            Self::MaxCapacityFraction { .. } => ControlCapabilities::MAX_CAPACITY_FRACTION,
            Self::NonHvacZoneInput { .. } => ControlCapabilities::NON_HVAC_ZONE_INPUT,
            Self::ReactiveModeRelease => ControlCapabilities::REACTIVE_SETPOINT,
            Self::UsageMultiplier { .. } => ControlCapabilities::USAGE_MULTIPLIER,
            Self::IdealCapacityForZone(_) => {
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::IDEAL_CAPACITY
            }
            Self::ZoneThermalSetpoint { .. } => {
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::THERMAL_SETPOINT
            }
            Self::ZoneThermalSetpointDelta { .. } => {
                ControlCapabilities::ZONE_SCOPED_CONTROL
                    | ControlCapabilities::THERMAL_SETPOINT_DELTA
            }
            Self::ZoneModeOverride { .. } => {
                ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::MODE_OVERRIDE
            }
        }
    }
}

/// Validate the setpoint fields shared by [`ControlSignal::ThermalSetpoint`]
/// and [`ControlSignal::ZoneThermalSetpoint`].
fn validate_thermal_setpoint_signal(
    variant: &str,
    heating_setpoint_c: Option<f64>,
    cooling_setpoint_c: Option<f64>,
    deadband_c: Option<f64>,
) -> Result<(), HaresError> {
    if let Some(h) = heating_setpoint_c
        && !HEATING_SETPOINT_DOMAIN.contains(h)
    {
        return Err(HaresError::Control(format!(
            "{variant} heating_setpoint_c invalid: {h}, expected [-50, 100] °C"
        )));
    }
    if let Some(c) = cooling_setpoint_c
        && !COOLING_SETPOINT_DOMAIN.contains(c)
    {
        return Err(HaresError::Control(format!(
            "{variant} cooling_setpoint_c invalid: {c}, expected [0, 60] °C"
        )));
    }
    validate_thermal_setpoint_deadband(heating_setpoint_c, cooling_setpoint_c, deadband_c)?;
    if let (Some(h), Some(c), Some(db)) = (heating_setpoint_c, cooling_setpoint_c, deadband_c)
        && c - h < db
    {
        return Err(HaresError::Control(format!(
            "{variant}: the cooling-heating gap {} °C (heating {h}, cooling {c}) \
             is below deadband_c {db} °C",
            c - h
        )));
    }
    Ok(())
}

/// Validate the relative setpoint deltas shared by
/// [`ControlSignal::ThermalSetpointDelta`] and
/// [`ControlSignal::ZoneThermalSetpointDelta`].
fn validate_thermal_setpoint_delta_signal(
    variant: &str,
    heating_delta_c: Option<f64>,
    cooling_delta_c: Option<f64>,
) -> Result<(), HaresError> {
    for (field, delta) in [
        ("heating_delta_c", heating_delta_c),
        ("cooling_delta_c", cooling_delta_c),
    ] {
        if let Some(d) = delta
            && !(NumericDomain::Inclusive {
                min: -20.0,
                max: 20.0,
            })
            .contains(d)
        {
            return Err(HaresError::Control(format!(
                "{variant} {field} invalid: {d}, expected ±20 °C"
            )));
        }
    }
    Ok(())
}

/// Validate the finite capacity field shared by [`ControlSignal::IdealCapacity`]
/// and [`ControlSignal::IdealCapacityForZone`].
fn validate_finite_capacity(variant: &str, capacity_w: f64) -> Result<(), HaresError> {
    if !FINITE_DOMAIN.contains(capacity_w) {
        return Err(HaresError::Control(format!(
            "{variant} capacity_w must be finite, got {capacity_w}"
        )));
    }
    Ok(())
}

/// Canonicalize a signed zero to `+0.0`, leaving every other value unchanged.
#[inline]
#[must_use]
pub fn canonicalize_signed_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

/// Validate a runtime usage multiplier and return its canonical form.
///
/// The multiplier is finite and `>= 0.0` (values above `1.0` are valid), with
/// `-0.0` canonicalized to `+0.0`.
pub fn validate_usage_multiplier(multiplier: f64) -> Result<f64, HaresError> {
    if !NON_NEGATIVE_DOMAIN.contains(multiplier) {
        return Err(HaresError::Control(format!(
            "UsageMultiplier multiplier must be finite and >= 0, got {multiplier}"
        )));
    }
    Ok(canonicalize_signed_zero(multiplier))
}

pub fn ensure_signal_supported(
    capabilities: ControlCapabilities,
    signal: &ControlSignal,
) -> Result<(), HaresError> {
    let required = signal.required_capability();
    if capabilities.contains(required) {
        Ok(())
    } else {
        Err(HaresError::Control(format!(
            "unsupported control signal: requires {:?}, available {:?}",
            required, capabilities
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_compose_and_contains_work() {
        let caps = ControlCapabilities::POWER_SETPOINT
            | ControlCapabilities::SOC_TARGET
            | ControlCapabilities::GRID_CONNECT;
        assert!(caps.contains(ControlCapabilities::POWER_SETPOINT));
        assert!(caps.contains(ControlCapabilities::SOC_TARGET));
        assert!(caps.contains(ControlCapabilities::GRID_CONNECT));
        assert!(!caps.contains(ControlCapabilities::MODE_OVERRIDE));
    }

    #[test]
    fn control_signal_variants_round_trip_through_json() {
        let signals = vec![
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(1.0),
            },
            ControlSignal::HumiditySetpoint {
                target_rh: 0.45,
                min_rh: Some(0.30),
                max_rh: Some(0.60),
            },
            ControlSignal::PowerSetpoint {
                active_power_w: 4.2,
                reactive_power_var: Some(0.5),
                min_soc: None,
                max_soc: None,
            },
            ControlSignal::PowerLimit {
                max_power_w: 5.0,
                ramp_rate_w_per_s: Some(0.2),
            },
            ControlSignal::ChargePowerLimit {
                max_charge_w: Some(2500.0),
            },
            ControlSignal::SOCTarget {
                target_soc: 0.7,
                min_soc: Some(0.2),
                max_soc: Some(0.9),
            },
            ControlSignal::ModeOverride {
                mode: OperatingMode::Standby,
            },
            ControlSignal::ModeOverrideRelease,
            ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: Some(900.0),
                component: None,
            },
            ControlSignal::LoadFraction { fraction: 0.8 },
            ControlSignal::GridConnect { connected: true },
            ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: false,
            },
            ControlSignal::DemandResponse {
                level: DRLevel::High,
                duration_s: Some(3600.0),
            },
            ControlSignal::ProtocolNative {
                protocol: ProtocolId(17),
                payload: vec![1, 2, 3, 4, 5],
            },
            ControlSignal::CurtailmentPercent { percent: 25.0 },
            ControlSignal::ReactiveSetpoint { var: 10.0 },
            ControlSignal::PowerFactorSetpoint { power_factor: 0.95 },
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Watt,
            },
            ControlSignal::IdealCapacity {
                capacity_w: 3500.0,
                degraded: false,
            },
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c: Some(2.0),
                cooling_delta_c: Some(-2.0),
            },
            ControlSignal::IdealCapacityModeOverride {
                mode: crate::IdealCapacityMode::On,
            },
            ControlSignal::EvPlugIn {
                state: EvConnectionState::HomePluggedIn,
            },
            ControlSignal::EvDrive { energy_j: 5.0e6 },
            ControlSignal::EvAwayCharge { power_w: 11_500.0 },
            ControlSignal::EvSetReadyBy {
                departure_hour: 7.0,
                target_soc: 0.8,
            },
            ControlSignal::EvClearReadyBy,
            ControlSignal::EventDelay { delay_s: 300.0 },
            ControlSignal::MaxCapacityFraction { fraction: 0.5 },
            ControlSignal::NonHvacZoneInput {
                zone: ZoneId(1),
                watts: 100.0,
            },
            ControlSignal::ReactiveModeRelease,
            ControlSignal::UsageMultiplier { multiplier: 2.0 },
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(1),
                capacity_w: 0.0,
                degraded: false,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(1),
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(1),
                heating_delta_c: None,
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(1),
                mode: None,
            },
        ];
        // The list is an enumeration witness: one entry per ControlSignal
        // variant, so a new variant cannot slip past the round-trip.
        assert_eq!(signals.len(), 35, "one entry per ControlSignal variant");

        for signal in signals {
            let json = serde_json::to_string(&signal).expect("serialize signal");
            let decoded: ControlSignal = serde_json::from_str(&json).expect("deserialize signal");
            assert_eq!(decoded, signal);
        }
    }

    #[test]
    fn control_capabilities_round_trip_through_json() {
        let caps = ControlCapabilities::POWER_SETPOINT
            | ControlCapabilities::SOC_TARGET
            | ControlCapabilities::PROTOCOL_NATIVE;
        let json = serde_json::to_string(&caps).expect("serialize capabilities");
        let decoded: ControlCapabilities =
            serde_json::from_str(&json).expect("deserialize capabilities");
        assert_eq!(decoded, caps);
    }

    #[test]
    fn control_capabilities_with_ideal_capacity_round_trip_through_json() {
        let caps = ControlCapabilities::IDEAL_CAPACITY | ControlCapabilities::THERMAL_SETPOINT;
        let json = serde_json::to_string(&caps).expect("serialize capabilities");
        let decoded: ControlCapabilities =
            serde_json::from_str(&json).expect("deserialize capabilities");
        assert_eq!(decoded, caps);
        assert!(decoded.contains(ControlCapabilities::IDEAL_CAPACITY));
        assert!(decoded.contains(ControlCapabilities::THERMAL_SETPOINT));
    }

    #[test]
    fn unsupported_signal_returns_error() {
        let capabilities = ControlCapabilities::POWER_SETPOINT;
        let signal = ControlSignal::SOCTarget {
            target_soc: 0.6,
            min_soc: None,
            max_soc: None,
        };
        let result = ensure_signal_supported(capabilities, &signal);
        assert!(result.is_err());
    }

    #[test]
    fn supported_signal_succeeds() {
        let capabilities = ControlCapabilities::SOC_TARGET;
        let signal = ControlSignal::SOCTarget {
            target_soc: 0.6,
            min_soc: None,
            max_soc: None,
        };
        let result = ensure_signal_supported(capabilities, &signal);
        assert!(result.is_ok());
    }

    #[test]
    fn ideal_capacity_variant_constructs_and_matches() {
        let signal = ControlSignal::IdealCapacity {
            capacity_w: 1000.0,
            degraded: false,
        };
        match signal {
            ControlSignal::IdealCapacity { capacity_w, .. } => assert_eq!(capacity_w, 1000.0),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn ideal_capacity_capability_flag_is_valid() {
        let caps = ControlCapabilities::IDEAL_CAPACITY;
        assert!(caps.contains(ControlCapabilities::IDEAL_CAPACITY));
        assert!(!caps.contains(ControlCapabilities::POWER_SETPOINT));
    }

    #[test]
    fn ideal_capacity_signal_requires_ideal_capacity_capability() {
        let signal = ControlSignal::IdealCapacity {
            capacity_w: 500.0,
            degraded: false,
        };
        assert_eq!(
            signal.required_capability(),
            ControlCapabilities::IDEAL_CAPACITY
        );
    }

    #[test]
    fn ideal_capacity_signal_rejected_without_capability() {
        let capabilities = ControlCapabilities::POWER_SETPOINT;
        let signal = ControlSignal::IdealCapacity {
            capacity_w: 500.0,
            degraded: false,
        };
        let result = ensure_signal_supported(capabilities, &signal);
        assert!(result.is_err());
    }

    #[test]
    fn ideal_capacity_signal_accepted_with_capability() {
        let capabilities = ControlCapabilities::IDEAL_CAPACITY;
        let signal = ControlSignal::IdealCapacity {
            capacity_w: 500.0,
            degraded: false,
        };
        let result = ensure_signal_supported(capabilities, &signal);
        assert!(result.is_ok());
    }

    // -----------------------------------------------------------------
    // validate_numeric_bounds tests
    // -----------------------------------------------------------------

    fn assert_ok(signal: &ControlSignal) {
        assert!(
            signal.validate_numeric_bounds().is_ok(),
            "expected Ok for {signal:?}"
        );
    }

    fn assert_err(signal: &ControlSignal) {
        assert!(
            signal.validate_numeric_bounds().is_err(),
            "expected Err for {signal:?}"
        );
    }

    #[test]
    fn thermal_setpoint_valid() {
        assert_ok(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: Some(1.0),
        });
    }

    #[test]
    fn thermal_setpoint_all_none_is_valid() {
        assert_ok(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
            deadband_c: None,
        });
    }

    #[test]
    fn thermal_setpoint_heating_out_of_range() {
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(-51.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(101.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        });
    }

    #[test]
    fn thermal_setpoint_cooling_out_of_range() {
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(-1.0),
            deadband_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(61.0),
            deadband_c: None,
        });
    }

    #[test]
    fn thermal_setpoint_deadband_out_of_range() {
        for db in [-0.1, -1e-17, 44.5, f64::INFINITY] {
            assert_err(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: Some(db),
            });
        }
    }

    #[test]
    fn thermal_setpoint_deadband_collision() {
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(22.0),
            cooling_setpoint_c: Some(23.0),
            deadband_c: Some(2.0),
        });
    }

    /// The validator cannot know the receiving device, so it holds a named
    /// deadband to the union of the class ranges: a band below a cycling
    /// thermostat's floor passes here (an ideal unit may hold it) and the
    /// cycling device rejects it on application.
    #[test]
    fn thermal_setpoint_named_deadband_is_held_to_some_thermostat_class() {
        for db in [0.0, 5e-324, 1e-17, 0.05, 30.0, 44.4] {
            assert_ok(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: Some(db),
            });
        }
    }

    #[test]
    fn thermal_release_is_the_release_form() {
        assert_eq!(
            ControlSignal::thermal_release(),
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
                deadband_c: None,
            }
        );
        assert_ok(&ControlSignal::thermal_release());
    }

    #[test]
    fn thermal_setpoint_deadband_without_a_named_setpoint_rejected() {
        for db in [0.0, 1.0, 5.0] {
            assert_err(&ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
                deadband_c: Some(db),
            });
        }
    }

    #[test]
    fn thermal_setpoint_accepts_a_water_heater_deadband() {
        // The heat pump water heater's default tank deadband, 14.7 °F.
        assert_ok(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(51.7),
            cooling_setpoint_c: None,
            deadband_c: Some(8.166_666_667),
        });
    }

    #[test]
    fn thermal_setpoint_gap_equal_to_the_deadband_accepted() {
        assert_ok(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(21.0),
            cooling_setpoint_c: Some(23.0),
            deadband_c: Some(2.0),
        });
    }

    #[test]
    fn thermal_setpoint_nan_rejected() {
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(f64::NAN),
            cooling_setpoint_c: None,
            deadband_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(f64::NAN),
            deadband_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(20.0),
            cooling_setpoint_c: None,
            deadband_c: Some(f64::NAN),
        });
    }

    #[test]
    fn humidity_setpoint_valid() {
        assert_ok(&ControlSignal::HumiditySetpoint {
            target_rh: 0.5,
            min_rh: None,
            max_rh: None,
        });
    }

    #[test]
    fn humidity_setpoint_target_out_of_range() {
        assert_err(&ControlSignal::HumiditySetpoint {
            target_rh: -0.1,
            min_rh: None,
            max_rh: None,
        });
        assert_err(&ControlSignal::HumiditySetpoint {
            target_rh: 1.5,
            min_rh: None,
            max_rh: None,
        });
        assert_err(&ControlSignal::HumiditySetpoint {
            target_rh: f64::NAN,
            min_rh: None,
            max_rh: None,
        });
    }

    #[test]
    fn humidity_setpoint_min_max_ordering() {
        assert_err(&ControlSignal::HumiditySetpoint {
            target_rh: 0.5,
            min_rh: Some(0.6),
            max_rh: None,
        });
        assert_err(&ControlSignal::HumiditySetpoint {
            target_rh: 0.5,
            min_rh: None,
            max_rh: Some(0.4),
        });
    }

    #[test]
    fn power_setpoint_valid() {
        assert_ok(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: Some(1.0),
            min_soc: None,
            max_soc: None,
        });
        assert_ok(&ControlSignal::PowerSetpoint {
            active_power_w: -3.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        });
    }

    #[test]
    fn power_setpoint_nan_inf_rejected() {
        assert_err(&ControlSignal::PowerSetpoint {
            active_power_w: f64::NAN,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        });
        assert_err(&ControlSignal::PowerSetpoint {
            active_power_w: f64::INFINITY,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        });
        assert_err(&ControlSignal::PowerSetpoint {
            active_power_w: 0.0,
            reactive_power_var: Some(f64::NAN),
            min_soc: None,
            max_soc: None,
        });
    }

    #[test]
    fn power_setpoint_soc_window_valid() {
        assert_ok(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: None,
            min_soc: Some(0.2),
            max_soc: Some(0.9),
        });
        // Bounds are inclusive; a single-sided window is valid.
        assert_ok(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: None,
            min_soc: Some(0.0),
            max_soc: Some(1.0),
        });
        assert_ok(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: None,
            min_soc: Some(0.5),
            max_soc: None,
        });
    }

    #[test]
    fn power_setpoint_soc_window_out_of_range() {
        for (min_soc, max_soc) in [
            (Some(-0.1), None),
            (Some(1.5), None),
            (Some(f64::NAN), None),
            (None, Some(1.1)),
            (None, Some(f64::NEG_INFINITY)),
        ] {
            assert_err(&ControlSignal::PowerSetpoint {
                active_power_w: 5.0,
                reactive_power_var: None,
                min_soc,
                max_soc,
            });
        }
    }

    #[test]
    fn power_setpoint_soc_window_inverted_or_empty_rejected() {
        // An inverted or empty window would silently substitute downstream:
        // every equipment arm treats the pair as a discharge floor / charge
        // ceiling and none re-checks the ordering.
        assert_err(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: None,
            min_soc: Some(0.8),
            max_soc: Some(0.2),
        });
        assert_err(&ControlSignal::PowerSetpoint {
            active_power_w: 5.0,
            reactive_power_var: None,
            min_soc: Some(0.5),
            max_soc: Some(0.5),
        });
    }

    #[test]
    fn power_limit_valid() {
        assert_ok(&ControlSignal::PowerLimit {
            max_power_w: 5.0,
            ramp_rate_w_per_s: Some(0.5),
        });
        assert_ok(&ControlSignal::PowerLimit {
            max_power_w: 0.0,
            ramp_rate_w_per_s: None,
        });
    }

    #[test]
    fn power_limit_negative_rejected() {
        assert_err(&ControlSignal::PowerLimit {
            max_power_w: -1.0,
            ramp_rate_w_per_s: None,
        });
        assert_err(&ControlSignal::PowerLimit {
            max_power_w: 5.0,
            ramp_rate_w_per_s: Some(-0.1),
        });
    }

    #[test]
    fn power_limit_nan_inf_rejected() {
        assert_err(&ControlSignal::PowerLimit {
            max_power_w: f64::NAN,
            ramp_rate_w_per_s: None,
        });
        assert_err(&ControlSignal::PowerLimit {
            max_power_w: f64::INFINITY,
            ramp_rate_w_per_s: Some(0.5),
        });
    }

    #[test]
    fn charge_power_limit_bounds() {
        assert_ok(&ControlSignal::ChargePowerLimit {
            max_charge_w: Some(2500.0),
        });
        assert_ok(&ControlSignal::ChargePowerLimit {
            max_charge_w: Some(0.0),
        });
        assert_ok(&ControlSignal::ChargePowerLimit { max_charge_w: None });
        assert_err(&ControlSignal::ChargePowerLimit {
            max_charge_w: Some(-1.0),
        });
        assert_err(&ControlSignal::ChargePowerLimit {
            max_charge_w: Some(f64::NAN),
        });
        assert_err(&ControlSignal::ChargePowerLimit {
            max_charge_w: Some(f64::INFINITY),
        });
    }

    #[test]
    fn soc_target_valid() {
        assert_ok(&ControlSignal::SOCTarget {
            target_soc: 0.5,
            min_soc: None,
            max_soc: None,
        });
        assert_ok(&ControlSignal::SOCTarget {
            target_soc: 0.5,
            min_soc: Some(0.2),
            max_soc: Some(0.8),
        });
    }

    #[test]
    fn soc_target_out_of_range() {
        assert_err(&ControlSignal::SOCTarget {
            target_soc: -0.1,
            min_soc: None,
            max_soc: None,
        });
        assert_err(&ControlSignal::SOCTarget {
            target_soc: 1.5,
            min_soc: None,
            max_soc: None,
        });
        assert_err(&ControlSignal::SOCTarget {
            target_soc: f64::NAN,
            min_soc: None,
            max_soc: None,
        });
    }

    #[test]
    fn soc_target_ordering() {
        assert_err(&ControlSignal::SOCTarget {
            target_soc: 0.5,
            min_soc: Some(0.8),
            max_soc: Some(0.2),
        });
        assert_err(&ControlSignal::SOCTarget {
            target_soc: 0.1,
            min_soc: Some(0.2),
            max_soc: Some(0.8),
        });
        assert_err(&ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: Some(0.2),
            max_soc: Some(0.8),
        });
    }

    #[test]
    fn load_fraction_valid() {
        assert_ok(&ControlSignal::LoadFraction { fraction: 0.5 });
        assert_ok(&ControlSignal::LoadFraction { fraction: 0.01 });
        assert_ok(&ControlSignal::LoadFraction { fraction: 0.99 });
    }

    #[test]
    fn load_fraction_invalid() {
        assert_err(&ControlSignal::LoadFraction { fraction: -0.1 });
        assert_err(&ControlSignal::LoadFraction { fraction: 1.1 });
        assert_err(&ControlSignal::LoadFraction { fraction: 5.0 });
        assert_err(&ControlSignal::LoadFraction { fraction: f64::NAN });
    }

    #[test]
    fn usage_multiplier_accepts_non_negative_finite_and_canonicalizes_zero() {
        assert_ok(&ControlSignal::UsageMultiplier { multiplier: 0.0 });
        assert_ok(&ControlSignal::UsageMultiplier { multiplier: 0.5 });
        assert_ok(&ControlSignal::UsageMultiplier { multiplier: 1.0 });
        assert_ok(&ControlSignal::UsageMultiplier { multiplier: 2.0 });
        assert_ok(&ControlSignal::UsageMultiplier { multiplier: -0.0 });
        assert_eq!(
            validate_usage_multiplier(-0.0).expect("signed zero is valid"),
            canonicalize_signed_zero(-0.0)
        );
        assert_eq!(canonicalize_signed_zero(-0.0).to_bits(), 0.0_f64.to_bits());
        assert_eq!(validate_usage_multiplier(2.0), Ok(2.0));
    }

    #[test]
    fn usage_multiplier_rejects_negative_nan_and_infinite() {
        for bad in [-0.001, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_err(&ControlSignal::UsageMultiplier { multiplier: bad });
            assert!(
                validate_usage_multiplier(bad).is_err(),
                "multiplier {bad} must be rejected"
            );
        }
    }

    #[test]
    fn usage_multiplier_requires_usage_multiplier_capability() {
        let signal = ControlSignal::UsageMultiplier { multiplier: 2.0 };
        assert_eq!(
            signal.required_capability(),
            ControlCapabilities::USAGE_MULTIPLIER
        );
        assert_eq!(ControlCapabilities::USAGE_MULTIPLIER.bits(), 1 << 26);
        assert!(ensure_signal_supported(ControlCapabilities::USAGE_MULTIPLIER, &signal).is_ok());
        assert!(ensure_signal_supported(ControlCapabilities::LOAD_FRACTION, &signal).is_err());
    }

    #[test]
    fn numeric_domains_bound_their_members_and_reject_non_finite_values() {
        for domain in [
            FINITE_DOMAIN,
            NON_NEGATIVE_DOMAIN,
            HEATING_SETPOINT_DOMAIN,
            COOLING_SETPOINT_DOMAIN,
            UNIT_INTERVAL_DOMAIN,
        ] {
            assert!(!domain.contains(f64::NAN), "{domain:?}");
            assert!(!domain.contains(f64::INFINITY), "{domain:?}");
            assert!(!domain.contains(f64::NEG_INFINITY), "{domain:?}");
            assert!(!domain.description().is_empty(), "{domain:?}");
        }
        assert!(FINITE_DOMAIN.contains(-1.0e9));
        assert!(NON_NEGATIVE_DOMAIN.contains(0.0));
        assert!(NON_NEGATIVE_DOMAIN.contains(-0.0));
        assert!(!NON_NEGATIVE_DOMAIN.contains(-1.0e-9));
        for (domain, inside, outside) in [
            (HEATING_SETPOINT_DOMAIN, -50.0, -50.1),
            (HEATING_SETPOINT_DOMAIN, 100.0, 100.1),
            (COOLING_SETPOINT_DOMAIN, 0.0, -0.1),
            (COOLING_SETPOINT_DOMAIN, 60.0, 60.1),
            (UNIT_INTERVAL_DOMAIN, 0.5, 1.1),
        ] {
            assert!(domain.contains(inside), "{domain:?} {inside}");
            assert!(!domain.contains(outside), "{domain:?} {outside}");
        }
        assert_eq!(HEATING_SETPOINT_DOMAIN.description(), "[-50, 100]");
        assert_eq!(COOLING_SETPOINT_DOMAIN.description(), "[0, 60]");
        assert_eq!(UNIT_INTERVAL_DOMAIN.description(), "[0, 1]");
        assert_eq!(NON_NEGATIVE_DOMAIN.description(), "finite and non-negative");
        assert_eq!(FINITE_DOMAIN.description(), "finite");

        // The validator consumes the same named domains and keeps its exact
        // messages, including the deliberately loose single-bound SOCTarget.
        let heating = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(101.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        };
        assert_eq!(
            heating.validate_numeric_bounds().unwrap_err().to_string(),
            "control error: ThermalSetpoint heating_setpoint_c invalid: 101, expected [-50, 100] °C"
        );
        let cooling = ControlSignal::ThermalSetpoint {
            heating_setpoint_c: None,
            cooling_setpoint_c: Some(-1.0),
            deadband_c: None,
        };
        assert_eq!(
            cooling.validate_numeric_bounds().unwrap_err().to_string(),
            "control error: ThermalSetpoint cooling_setpoint_c invalid: -1, expected [0, 60] °C"
        );
        assert_ok(&ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: None,
            max_soc: Some(0.5),
        });
    }

    /// Appending a variant keeps the postcard variant index of every
    /// existing signal unchanged, so queued binary dispatch requests decode
    /// to the same variant they encoded from.
    #[test]
    fn postcard_variant_indices_match_declaration_order() {
        let signals = [
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::HumiditySetpoint {
                target_rh: 0.5,
                min_rh: None,
                max_rh: None,
            },
            ControlSignal::PowerSetpoint {
                active_power_w: 0.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            },
            ControlSignal::PowerLimit {
                max_power_w: 0.0,
                ramp_rate_w_per_s: None,
            },
            ControlSignal::ChargePowerLimit { max_charge_w: None },
            ControlSignal::SOCTarget {
                target_soc: 0.5,
                min_soc: None,
                max_soc: None,
            },
            ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            ControlSignal::ModeOverrideRelease,
            ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: None,
                component: None,
            },
            ControlSignal::LoadFraction { fraction: 0.5 },
            ControlSignal::GridConnect { connected: false },
            ControlSignal::SelfConsumption {
                enabled: false,
                solar_only_charging: false,
            },
            ControlSignal::DemandResponse {
                level: DRLevel::Normal,
                duration_s: None,
            },
            ControlSignal::ProtocolNative {
                protocol: ProtocolId(0),
                payload: Vec::new(),
            },
            ControlSignal::CurtailmentPercent { percent: 0.0 },
            ControlSignal::ReactiveSetpoint { var: 0.0 },
            ControlSignal::PowerFactorSetpoint { power_factor: 1.0 },
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Watt,
            },
            ControlSignal::IdealCapacity {
                capacity_w: 0.0,
                degraded: false,
            },
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c: None,
                cooling_delta_c: None,
            },
            ControlSignal::IdealCapacityModeOverride {
                mode: IdealCapacityMode::Auto,
            },
            ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            },
            ControlSignal::EvDrive { energy_j: 0.0 },
            ControlSignal::EvAwayCharge { power_w: 0.0 },
            ControlSignal::EvSetReadyBy {
                departure_hour: 0.0,
                target_soc: 0.0,
            },
            ControlSignal::EvClearReadyBy,
            ControlSignal::EventDelay { delay_s: 1.0 },
            ControlSignal::MaxCapacityFraction { fraction: 0.5 },
            ControlSignal::NonHvacZoneInput {
                zone: ZoneId(1),
                watts: 0.0,
            },
            ControlSignal::ReactiveModeRelease,
            ControlSignal::UsageMultiplier { multiplier: 2.0 },
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(2),
                capacity_w: 1500.0,
                degraded: true,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(2),
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(1.0),
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(2),
                heating_delta_c: Some(1.0),
                cooling_delta_c: Some(-1.0),
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(2),
                mode: Some(OperatingMode::Heating),
            },
        ];
        for (index, signal) in signals.iter().enumerate() {
            let encoded = postcard::to_allocvec(signal).expect("postcard serialize");
            assert_eq!(
                encoded.first().copied(),
                Some(index as u8),
                "variant {signal:?} must encode at postcard index {index}"
            );
            let decoded: ControlSignal =
                postcard::from_bytes(&encoded).expect("postcard deserialize");
            assert_eq!(&decoded, signal);
        }
    }

    #[test]
    fn duty_cycle_valid() {
        assert_ok(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: Some(900.0),
            component: None,
        });
        assert_ok(&ControlSignal::DutyCycle {
            on_fraction: 0.01,
            period_s: None,
            component: None,
        });
    }

    #[test]
    fn duty_cycle_invalid() {
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: -0.1,
            period_s: None,
            component: None,
        });
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: 1.1,
            period_s: None,
            component: None,
        });
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: 2.0,
            period_s: None,
            component: None,
        });
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: f64::NAN,
            period_s: None,
            component: None,
        });
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: Some(-1.0),
            component: None,
        });
        assert_err(&ControlSignal::DutyCycle {
            on_fraction: 0.5,
            period_s: Some(f64::NAN),
            component: None,
        });
    }

    #[test]
    fn max_capacity_fraction_valid() {
        assert_ok(&ControlSignal::MaxCapacityFraction { fraction: 0.5 });
        assert_ok(&ControlSignal::MaxCapacityFraction { fraction: 0.01 });
    }

    #[test]
    fn max_capacity_fraction_invalid() {
        assert_err(&ControlSignal::MaxCapacityFraction { fraction: -0.1 });
        assert_err(&ControlSignal::MaxCapacityFraction { fraction: 1.1 });
        assert_err(&ControlSignal::MaxCapacityFraction { fraction: 5.0 });
        assert_err(&ControlSignal::MaxCapacityFraction { fraction: f64::NAN });
    }

    #[test]
    fn curtailment_percent_valid() {
        assert_ok(&ControlSignal::CurtailmentPercent { percent: 50.0 });
        assert_ok(&ControlSignal::CurtailmentPercent { percent: 0.0 });
        assert_ok(&ControlSignal::CurtailmentPercent { percent: 100.0 });
    }

    #[test]
    fn curtailment_percent_invalid() {
        assert_err(&ControlSignal::CurtailmentPercent { percent: -5.0 });
        assert_err(&ControlSignal::CurtailmentPercent { percent: 150.0 });
        assert_err(&ControlSignal::CurtailmentPercent { percent: f64::NAN });
    }

    #[test]
    fn power_factor_setpoint_valid() {
        assert_ok(&ControlSignal::PowerFactorSetpoint { power_factor: 0.95 });
        assert_ok(&ControlSignal::PowerFactorSetpoint { power_factor: 0.0 });
        assert_ok(&ControlSignal::PowerFactorSetpoint { power_factor: 1.0 });
    }

    #[test]
    fn power_factor_setpoint_invalid() {
        assert_err(&ControlSignal::PowerFactorSetpoint { power_factor: -0.1 });
        assert_err(&ControlSignal::PowerFactorSetpoint { power_factor: 1.1 });
        assert_err(&ControlSignal::PowerFactorSetpoint {
            power_factor: f64::NAN,
        });
    }

    #[test]
    fn ev_drive_valid() {
        assert_ok(&ControlSignal::EvDrive { energy_j: 5.0e6 });
        assert_ok(&ControlSignal::EvDrive { energy_j: 0.0 });
    }

    #[test]
    fn ev_drive_invalid() {
        assert_err(&ControlSignal::EvDrive { energy_j: -1.0 });
        assert_err(&ControlSignal::EvDrive { energy_j: f64::NAN });
        assert_err(&ControlSignal::EvDrive {
            energy_j: f64::INFINITY,
        });
    }

    #[test]
    fn ev_away_charge_valid() {
        assert_ok(&ControlSignal::EvAwayCharge { power_w: 7_200.0 });
        assert_ok(&ControlSignal::EvAwayCharge { power_w: 0.0 });
    }

    #[test]
    fn ev_away_charge_invalid() {
        assert_err(&ControlSignal::EvAwayCharge { power_w: -1.0 });
        assert_err(&ControlSignal::EvAwayCharge { power_w: f64::NAN });
    }

    #[test]
    fn ev_set_ready_by_valid() {
        assert_ok(&ControlSignal::EvSetReadyBy {
            departure_hour: 7.0,
            target_soc: 0.8,
        });
        assert_ok(&ControlSignal::EvSetReadyBy {
            departure_hour: 0.0,
            target_soc: 0.0,
        });
        assert_ok(&ControlSignal::EvSetReadyBy {
            departure_hour: 24.0,
            target_soc: 1.0,
        });
    }

    #[test]
    fn ev_set_ready_by_invalid() {
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: -1.0,
            target_soc: 0.8,
        });
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: 25.0,
            target_soc: 0.8,
        });
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: 7.0,
            target_soc: -0.1,
        });
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: 7.0,
            target_soc: 1.5,
        });
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: f64::NAN,
            target_soc: 0.8,
        });
        assert_err(&ControlSignal::EvSetReadyBy {
            departure_hour: 7.0,
            target_soc: f64::NAN,
        });
    }

    #[test]
    fn event_delay_valid() {
        assert_ok(&ControlSignal::EventDelay { delay_s: 300.0 });
        assert_ok(&ControlSignal::EventDelay { delay_s: 0.0 });
    }

    #[test]
    fn event_delay_invalid() {
        assert_err(&ControlSignal::EventDelay { delay_s: -1.0 });
        assert_err(&ControlSignal::EventDelay { delay_s: f64::NAN });
    }

    #[test]
    fn ideal_capacity_valid() {
        assert_ok(&ControlSignal::IdealCapacity {
            capacity_w: 3500.0,
            degraded: false,
        });
        assert_ok(&ControlSignal::IdealCapacity {
            capacity_w: 0.0,
            degraded: true,
        });
    }

    #[test]
    fn ideal_capacity_invalid() {
        assert_err(&ControlSignal::IdealCapacity {
            capacity_w: f64::NAN,
            degraded: false,
        });
        assert_err(&ControlSignal::IdealCapacity {
            capacity_w: f64::INFINITY,
            degraded: false,
        });
    }

    #[test]
    fn thermal_setpoint_delta_valid() {
        assert_ok(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(2.0),
            cooling_delta_c: Some(-2.0),
        });
        assert_ok(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(-20.0),
            cooling_delta_c: Some(20.0),
        });
        assert_ok(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: None,
            cooling_delta_c: None,
        });
    }

    #[test]
    fn thermal_setpoint_delta_out_of_range() {
        assert_err(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(25.0),
            cooling_delta_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(-25.0),
            cooling_delta_c: None,
        });
        assert_err(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: None,
            cooling_delta_c: Some(30.0),
        });
        assert_err(&ControlSignal::ThermalSetpointDelta {
            heating_delta_c: Some(f64::NAN),
            cooling_delta_c: None,
        });
    }

    #[test]
    fn reactive_setpoint_nan_rejected() {
        assert_err(&ControlSignal::ReactiveSetpoint { var: f64::NAN });
        assert_err(&ControlSignal::ReactiveSetpoint { var: f64::INFINITY });
    }

    #[test]
    fn reactive_setpoint_valid() {
        assert_ok(&ControlSignal::ReactiveSetpoint { var: 5.0 });
        assert_ok(&ControlSignal::ReactiveSetpoint { var: -3.0 });
    }

    #[test]
    fn reactive_mode_release_is_the_release_form_of_the_reactive_overrides() {
        assert_ok(&ControlSignal::ReactiveModeRelease);
        assert_eq!(
            ControlSignal::ReactiveModeRelease.required_capability(),
            ControlCapabilities::REACTIVE_SETPOINT,
            "the release is gated by REACTIVE_SETPOINT"
        );
        assert!(
            ensure_signal_supported(
                ControlCapabilities::REACTIVE_SETPOINT,
                &ControlSignal::ReactiveModeRelease
            )
            .is_ok()
        );
        assert!(
            ensure_signal_supported(
                ControlCapabilities::POWER_FACTOR_SETPOINT,
                &ControlSignal::ReactiveModeRelease
            )
            .is_err()
        );
    }

    /// Postcard encodes an enum variant as its declaration index, so the
    /// release form is appended after every existing variant: a build that
    /// inserted it mid-enum would renumber the variants a stored fleet
    /// snapshot already wrote.
    #[test]
    fn reactive_mode_release_occupies_the_appended_postcard_index() {
        let encoded = postcard::to_allocvec(&ControlSignal::ReactiveModeRelease)
            .expect("a unit variant encodes");
        assert_eq!(encoded, [29], "the appended variant's postcard index");
        let (decoded, rest) = postcard::take_from_bytes::<ControlSignal>(&encoded)
            .expect("the encoded index decodes");
        assert_eq!(decoded, ControlSignal::ReactiveModeRelease);
        assert!(rest.is_empty(), "the unit variant encodes no payload");
    }

    #[test]
    fn demand_response_duration_invalid() {
        assert_err(&ControlSignal::DemandResponse {
            level: DRLevel::Moderate,
            duration_s: Some(-1.0),
        });
        assert_err(&ControlSignal::DemandResponse {
            level: DRLevel::Moderate,
            duration_s: Some(f64::NAN),
        });
    }

    #[test]
    fn demand_response_valid() {
        assert_ok(&ControlSignal::DemandResponse {
            level: DRLevel::High,
            duration_s: Some(3600.0),
        });
        assert_ok(&ControlSignal::DemandResponse {
            level: DRLevel::Normal,
            duration_s: None,
        });
    }

    #[test]
    fn dr_level_round_trips_through_its_canonical_code() {
        for level in [
            DRLevel::Normal,
            DRLevel::Moderate,
            DRLevel::High,
            DRLevel::Critical,
            DRLevel::GridEmergency,
        ] {
            let code = level.as_code();
            assert_eq!(code, level as u8);
            assert_eq!(DRLevel::try_from(code).expect("valid code"), level);
        }
        assert!(DRLevel::try_from(5).is_err());
        assert!(DRLevel::try_from(255).is_err());
    }

    /// The duration is the wall-clock window the event covers, so the
    /// boundary resolves to no event: zero names no step, a positive one
    /// (shorter than any timestep included) names the step it lands in, and
    /// `None` holds indefinitely. The level rides unchanged for every
    /// duration that names a step.
    #[test]
    fn a_zero_length_demand_response_resolves_to_no_event() {
        assert_eq!(
            demand_response_command(DRLevel::GridEmergency, Some(0.0)),
            (DRLevel::Normal, None),
            "a zero-second event covers no step"
        );
        assert_eq!(
            demand_response_command(DRLevel::GridEmergency, Some(-1.0)),
            (DRLevel::Normal, None),
            "an unvalidated negative duration cannot shed a step either"
        );
        assert_eq!(
            demand_response_command(DRLevel::GridEmergency, Some(0.5)),
            (DRLevel::GridEmergency, Some(0.5)),
            "a positive duration keeps the event it names"
        );
        assert_eq!(
            demand_response_command(DRLevel::High, None),
            (DRLevel::High, None),
            "an indefinite event holds its level"
        );
    }

    #[test]
    fn non_numeric_signals_always_valid() {
        assert_ok(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        });
        assert_ok(&ControlSignal::GridConnect { connected: true });
        assert_ok(&ControlSignal::SelfConsumption {
            enabled: true,
            solar_only_charging: false,
        });
        assert_ok(&ControlSignal::InverterPriorityMode {
            priority: InverterPriority::Watt,
        });
        assert_ok(&ControlSignal::IdealCapacityModeOverride {
            mode: IdealCapacityMode::On,
        });
        assert_ok(&ControlSignal::EvPlugIn {
            state: EvConnectionState::HomePluggedIn,
        });
        assert_ok(&ControlSignal::ProtocolNative {
            protocol: ProtocolId(1),
            payload: vec![1, 2, 3],
        });
    }

    #[test]
    fn zone_scoped_signals_serde_defaults_and_optional_mode_round_trip() {
        let default_degraded: IdealZoneCapacity =
            serde_json::from_str(r#"{"zone":7,"capacity_w":1500.0}"#)
                .expect("degraded defaults to false");
        assert!(!default_degraded.degraded);

        let signal = ControlSignal::ZoneModeOverride {
            zone: ZoneId(5),
            mode: Some(OperatingMode::Heating),
        };
        let json = serde_json::to_string(&signal).expect("serialize signal");
        let decoded: ControlSignal = serde_json::from_str(&json).expect("deserialize signal");
        assert_eq!(decoded, signal);
    }

    #[test]
    fn zone_thermal_setpoint_matches_its_legacy_twin_bounds() {
        let cases = [
            (None, None, None),
            (Some(20.0), Some(24.0), Some(1.0)),
            (Some(-50.0), Some(60.0), None),
            (Some(-51.0), None, None),
            (Some(101.0), None, None),
            (None, Some(-1.0), None),
            (None, Some(61.0), None),
            (Some(f64::NAN), None, None),
            (None, Some(f64::INFINITY), None),
            (Some(20.0), None, Some(-0.1)),
            (Some(20.0), None, Some(44.5)),
            (Some(20.0), None, Some(f64::NAN)),
            (Some(22.0), Some(23.0), Some(2.0)),
            (None, None, Some(1.0)),
        ];
        for (heating, cooling, deadband) in cases {
            let legacy = ControlSignal::ThermalSetpoint {
                heating_setpoint_c: heating,
                cooling_setpoint_c: cooling,
                deadband_c: deadband,
            };
            let zoned = ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(9),
                heating_setpoint_c: heating,
                cooling_setpoint_c: cooling,
                deadband_c: deadband,
            };
            assert_eq!(
                zoned.validate_numeric_bounds().is_ok(),
                legacy.validate_numeric_bounds().is_ok(),
                "zone and legacy setpoints must agree on ({heating:?}, {cooling:?}, {deadband:?})"
            );
        }
        let err = ControlSignal::ZoneThermalSetpoint {
            zone: ZoneId(9),
            heating_setpoint_c: Some(101.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        }
        .validate_numeric_bounds()
        .expect_err("out-of-range heating setpoint rejected");
        assert!(
            err.to_string()
                .contains("ZoneThermalSetpoint heating_setpoint_c invalid"),
            "{err}"
        );
    }

    #[test]
    fn zone_thermal_setpoint_delta_matches_its_legacy_twin_bounds() {
        let cases = [
            (None, None),
            (Some(0.0), Some(0.0)),
            (Some(-20.0), Some(20.0)),
            (Some(20.1), None),
            (Some(-20.1), None),
            (None, Some(20.1)),
            (None, Some(-20.1)),
            (Some(f64::NAN), None),
            (None, Some(f64::INFINITY)),
        ];
        for (heating_delta, cooling_delta) in cases {
            let legacy = ControlSignal::ThermalSetpointDelta {
                heating_delta_c: heating_delta,
                cooling_delta_c: cooling_delta,
            };
            let zoned = ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(9),
                heating_delta_c: heating_delta,
                cooling_delta_c: cooling_delta,
            };
            assert_eq!(
                zoned.validate_numeric_bounds().is_ok(),
                legacy.validate_numeric_bounds().is_ok(),
                "zone and legacy deltas must agree on ({heating_delta:?}, {cooling_delta:?})"
            );
        }
    }

    #[test]
    fn zone_ideal_capacity_and_mode_override_match_their_legacy_twins() {
        for capacity_w in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let legacy = ControlSignal::IdealCapacity {
                capacity_w,
                degraded: false,
            };
            let zoned = ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(1),
                capacity_w,
                degraded: false,
            });
            assert!(legacy.validate_numeric_bounds().is_err());
            assert!(zoned.validate_numeric_bounds().is_err());
        }
        for capacity_w in [0.0, -1.0, 5000.0] {
            assert_ok(&ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(1),
                capacity_w,
                degraded: false,
            }));
        }
        assert_ok(&ControlSignal::ZoneModeOverride {
            zone: ZoneId(1),
            mode: Some(OperatingMode::Cooling),
        });
        assert_ok(&ControlSignal::ZoneModeOverride {
            zone: ZoneId(1),
            mode: None,
        });
    }

    #[test]
    fn zone_scoped_signals_require_zone_bit_and_family_bit_together() {
        assert_eq!(ControlCapabilities::ZONE_SCOPED_CONTROL.bits(), 1 << 27);
        let signals = [
            (
                ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                    zone: ZoneId(1),
                    capacity_w: 1000.0,
                    degraded: false,
                }),
                ControlCapabilities::IDEAL_CAPACITY,
            ),
            (
                ControlSignal::ZoneThermalSetpoint {
                    zone: ZoneId(1),
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                ControlCapabilities::THERMAL_SETPOINT,
            ),
            (
                ControlSignal::ZoneThermalSetpointDelta {
                    zone: ZoneId(1),
                    heating_delta_c: Some(1.0),
                    cooling_delta_c: None,
                },
                ControlCapabilities::THERMAL_SETPOINT_DELTA,
            ),
            (
                ControlSignal::ZoneModeOverride {
                    zone: ZoneId(1),
                    mode: Some(OperatingMode::Heating),
                },
                ControlCapabilities::MODE_OVERRIDE,
            ),
        ];
        for (signal, family) in signals {
            let required = signal.required_capability();
            assert_eq!(
                required,
                ControlCapabilities::ZONE_SCOPED_CONTROL | family,
                "{signal:?}"
            );
            assert!(
                ensure_signal_supported(ControlCapabilities::ZONE_SCOPED_CONTROL | family, &signal)
                    .is_ok()
            );
            assert!(
                ensure_signal_supported(family, &signal).is_err(),
                "the family bit alone must not admit a zone-scoped signal: {signal:?}"
            );
            assert!(
                ensure_signal_supported(ControlCapabilities::ZONE_SCOPED_CONTROL, &signal).is_err(),
                "the zone bit alone must not admit a zone-scoped signal: {signal:?}"
            );
            assert!(
                ensure_signal_supported(
                    ControlCapabilities::ZONE_SCOPED_CONTROL | ControlCapabilities::POWER_SETPOINT,
                    &signal,
                )
                .is_err(),
                "a mismatched family bit must not admit a zone-scoped signal: {signal:?}"
            );
        }
    }

    #[test]
    fn legacy_capability_set_rejects_every_zone_scoped_signal() {
        let legacy = ControlCapabilities::all() & !ControlCapabilities::ZONE_SCOPED_CONTROL;
        let zone = ZoneId(1);
        let signals = [
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone,
                capacity_w: 1000.0,
                degraded: false,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone,
                heating_delta_c: Some(1.0),
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone,
                mode: Some(OperatingMode::Heating),
            },
        ];
        for signal in signals {
            assert!(
                ensure_signal_supported(legacy, &signal).is_err(),
                "legacy equipment must reject {signal:?}"
            );
        }
    }
}
