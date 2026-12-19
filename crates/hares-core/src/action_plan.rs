//! The frozen RL action plan: the compiled, immutable mapping from a flat
//! action row to typed control signals and dwelling-level setters, built once
//! and reused every step.
//!
//! The plan pre-resolves what the legacy per-step path recomputed on every
//! call: the `(target, field)` columns in `BTreeMap` order, the normalized
//! field roles, the signal kind per target, the clip bounds, and the shared
//! target names. Five reserved `@`-prefixed targets address sets and dwelling
//! state instead of one named equipment instance: `@plug_loads`,
//! `@appliances`, and `@water_heaters` expand through
//! [`hares_equipment::Equipment::usage_group`] into named
//! `ControlSignal::UsageMultiplier` dispatches, while `@occupancy` and
//! `@natural_ventilation` apply the dwelling's persistent occupancy
//! multiplier and operable-window override. Compilation validates what can be
//! decided without a dwelling across all fifteen signal kinds: duplicate and
//! case-variant duplicate fields, duplicate aliases of one slot, removed
//! keys, unknown signal types and reserved targets, unknown fields, required
//! fields, a deadband without a setpoint, and custom bounds held to each
//! field's numeric or discrete-code domain (including the
//! [`NAT_VENT_RELEASE`] sentinel); the per-dwelling checks stay in the
//! batch's Phase 1.
//!
//! Clamping is on the fly into a caller-owned [`PreparedActionRow`], so the
//! plan never copies the action matrix. Continuous fields are clamped to
//! their declared bounds; discrete fields (`mode`, `level`,
//! `duration_s_present`, `release`) are validated as exact integers and
//! never clamped, and `@natural_ventilation` rejects every negative value
//! except its exact release sentinel on a release-enabled column. Only
//! [`ActionPlan::prepare_row`] produces a `PreparedActionRow`, so the signal
//! builder can trust the discrete values it reads.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hares_types::removed_keys::{KeyScope, removed_key};
use hares_types::{
    COOLING_SETPOINT_DOMAIN, ControlSignal, DRLevel, FINITE_DOMAIN, HEATING_SETPOINT_DOMAIN,
    HaresError, NON_NEGATIVE_DOMAIN, NumericDomain, OperatingMode, UNIT_INTERVAL_DOMAIN,
    UsageGroup,
};

use crate::dwelling::Dwelling;

/// The action value that releases a stored mode override, the only negative
/// value a `ModeOverride` column accepts.
pub const MODE_RELEASE: f64 = -1.0;

/// The action value that releases a dwelling's operable-window override back
/// to its configured natural-ventilation policy. Accepted only by
/// `@natural_ventilation` columns whose declared lower bound is exactly this
/// value; every other negative value fails closed.
pub const NAT_VENT_RELEASE: f64 = -1.0;

/// The lower fallback bound the standalone compatibility lookup returns for
/// a field outside the canonical schema table.
pub const BROAD_ACTION_LOW: f64 = -1.0e6;

/// The upper fallback bound the standalone compatibility lookup returns for
/// a field outside the canonical schema table.
pub const BROAD_ACTION_HIGH: f64 = 1.0e6;

/// The canonical RL action-field bounds table: one finite `(low, high)` pair
/// per non-dynamic schema field, alphabetically sorted. The Python gym and
/// the batch stepping paths all read this table, so the advertised action
/// space, the clip bounds, and the typed signal's numeric domain cannot
/// drift apart. `deadband_c` is dynamic and resolved per dwelling from its
/// thermostat class.
#[must_use]
pub fn action_field_bounds_entries() -> &'static [(&'static str, (f64, f64))] {
    &[
        ("active_power_w", (-1.0e6, 1.0e6)),
        ("connected", (0.0, 1.0)),
        ("cool_c", (0.0, 60.0)),
        ("cooling_setpoint_c", (0.0, 60.0)),
        ("duration_s", (0.0, 1.0e6)),
        ("duration_s_present", (0.0, 1.0)),
        ("duty_cycle", (0.0, 1.0)),
        ("enabled", (0.0, 1.0)),
        ("fraction", (0.0, 1.0)),
        ("heat_c", (-50.0, 80.0)),
        ("heating_setpoint_c", (-50.0, 80.0)),
        ("level", (0.0, 4.0)),
        ("load_fraction", (0.0, 1.0)),
        ("max_power_w", (0.0, 1.0e6)),
        ("max_rh", (0.0, 1.0)),
        ("max_soc", (0.0, 1.0)),
        ("min_rh", (0.0, 1.0)),
        ("min_soc", (0.0, 1.0)),
        ("mode", (-1.0, 12.0)),
        ("multiplier", (0.0, 1.0e6)),
        ("natural_ventilation_open_fraction", (0.0, 1.0)),
        ("occupancy_multiplier", (0.0, 1.0e6)),
        ("on_fraction", (0.0, 1.0)),
        ("open_fraction", (0.0, 1.0)),
        ("period_s", (0.0, 1.0e6)),
        ("ramp_rate_w_per_s", (0.0, 1.0e6)),
        ("reactive_power_var", (-1.0e6, 1.0e6)),
        ("release", (0.0, 1.0)),
        ("setpoint_c", (-50.0, 80.0)),
        ("soc", (0.0, 1.0)),
        ("solar_only_charging", (0.0, 1.0)),
        ("target_rh", (0.0, 1.0)),
        ("target_soc", (0.0, 1.0)),
        ("usage_multiplier", (0.0, 1.0e6)),
        ("var", (-1.0e6, 1.0e6)),
    ]
}

/// The canonical bounds of one action field, case-insensitively. A field
/// outside the table falls back to the broad compatibility interval; the
/// compiled [`ActionPlan`] never uses that fallback because its schema
/// refuses unknown fields and out-of-domain bounds.
#[must_use]
pub fn action_field_bounds(field: &str) -> (f64, f64) {
    action_field_bounds_entries()
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(field))
        .map_or((BROAD_ACTION_LOW, BROAD_ACTION_HIGH), |(_, bounds)| *bounds)
}

/// The source of [`ActionPlan`]'s process-unique identity: every compilation
/// takes the next value, so two distinct plan instances never share a cache
/// identity.
static NEXT_ACTION_PLAN_ID: AtomicU64 = AtomicU64::new(1);

fn next_action_plan_id() -> u64 {
    NEXT_ACTION_PLAN_ID.fetch_add(1, Ordering::Relaxed)
}

/// The five reserved `@`-prefixed targets and their action vocabulary.
const PLUG_LOADS_TARGET: &str = "@plug_loads";
const APPLIANCES_TARGET: &str = "@appliances";
const WATER_HEATERS_TARGET: &str = "@water_heaters";
const OCCUPANCY_TARGET: &str = "@occupancy";
const NATURAL_VENTILATION_TARGET: &str = "@natural_ventilation";

/// The canonical field name for each new action signal kind.
const MULTIPLIER_FIELD: &str = "multiplier";
const OCCUPANCY_MULTIPLIER_FIELD: &str = "occupancy_multiplier";
const OPEN_FRACTION_FIELD: &str = "open_fraction";

/// The usage group a reserved equipment-group target addresses, or `None`
/// for a dwelling target or an unknown target name. The canonical mapping
/// for callers (such as the Python bindings) that expand a reserved target
/// against a live roster without compiling an [`ActionPlan`].
#[must_use]
pub fn usage_group_for_reserved_target(target: &str) -> Option<UsageGroup> {
    match target {
        PLUG_LOADS_TARGET => Some(UsageGroup::PlugLoads),
        APPLIANCES_TARGET => Some(UsageGroup::Appliances),
        WATER_HEATERS_TARGET => Some(UsageGroup::WaterHeaters),
        _ => None,
    }
}

/// The legacy control-signal shapes plus the usage multiplier and the two
/// dwelling-level reserved-target shapes. A signal type outside the set is a
/// compile error naming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalKind {
    ThermalSetpoint,
    PowerSetpoint,
    PowerLimit,
    SoCTarget,
    LoadFraction,
    DutyCycle,
    HumiditySetpoint,
    GridConnect,
    SelfConsumption,
    ReactiveSetpoint,
    ModeOverride,
    DemandResponse,
    UsageMultiplier,
    OccupancyMultiplier,
    NaturalVentilationOpenFraction,
}

impl SignalKind {
    fn parse(name: &str) -> Result<Self, ActionPlanError> {
        match name {
            "ThermalSetpoint" => Ok(Self::ThermalSetpoint),
            "PowerSetpoint" => Ok(Self::PowerSetpoint),
            "PowerLimit" => Ok(Self::PowerLimit),
            "SOCTarget" => Ok(Self::SoCTarget),
            "LoadFraction" => Ok(Self::LoadFraction),
            "DutyCycle" => Ok(Self::DutyCycle),
            "HumiditySetpoint" => Ok(Self::HumiditySetpoint),
            "GridConnect" => Ok(Self::GridConnect),
            "SelfConsumption" => Ok(Self::SelfConsumption),
            "ReactiveSetpoint" => Ok(Self::ReactiveSetpoint),
            "ModeOverride" => Ok(Self::ModeOverride),
            "DemandResponse" => Ok(Self::DemandResponse),
            "UsageMultiplier" => Ok(Self::UsageMultiplier),
            "OccupancyMultiplier" => Ok(Self::OccupancyMultiplier),
            "NaturalVentilationOpenFraction" => Ok(Self::NaturalVentilationOpenFraction),
            other => Err(ActionPlanError::UnsupportedSignalType {
                signal_type: other.to_string(),
            }),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ThermalSetpoint => "ThermalSetpoint",
            Self::PowerSetpoint => "PowerSetpoint",
            Self::PowerLimit => "PowerLimit",
            Self::SoCTarget => "SOCTarget",
            Self::LoadFraction => "LoadFraction",
            Self::DutyCycle => "DutyCycle",
            Self::HumiditySetpoint => "HumiditySetpoint",
            Self::GridConnect => "GridConnect",
            Self::SelfConsumption => "SelfConsumption",
            Self::ReactiveSetpoint => "ReactiveSetpoint",
            Self::ModeOverride => "ModeOverride",
            Self::DemandResponse => "DemandResponse",
            Self::UsageMultiplier => "UsageMultiplier",
            Self::OccupancyMultiplier => "OccupancyMultiplier",
            Self::NaturalVentilationOpenFraction => "NaturalVentilationOpenFraction",
        }
    }
}

/// One field of a built control signal: the slot an action column feeds.
/// Resolving columns to slots is what lets a plan build a signal from a flat
/// row without rebuilding a per-equipment field map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FieldSlot {
    HeatingSetpoint,
    CoolingSetpoint,
    Deadband,
    ActivePower,
    ReactivePower,
    MaxPower,
    RampRate,
    TargetSoc,
    MinSoc,
    MaxSoc,
    Fraction,
    OnFraction,
    PeriodS,
    TargetRh,
    MinRh,
    MaxRh,
    Connected,
    Enabled,
    SolarOnlyCharging,
    ReactiveVar,
    Release,
    Mode,
    Level,
    Duration,
    DurationPresent,
    Multiplier,
    OccupancyMultiplier,
    OpenFraction,
}

/// A discrete action column: its raw value must be an exact integer and is
/// never clamped. The variant names the canonical code it converts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscreteKind {
    Mode,
    Level,
    DurationPresent,
    Release,
}

impl DiscreteKind {
    fn for_slot(slot: FieldSlot) -> Option<Self> {
        match slot {
            FieldSlot::Mode => Some(Self::Mode),
            FieldSlot::Level => Some(Self::Level),
            FieldSlot::DurationPresent => Some(Self::DurationPresent),
            FieldSlot::Release => Some(Self::Release),
            _ => None,
        }
    }

    /// Whether the integral value is a valid code for this column.
    fn accepts(self, value: f64) -> bool {
        match self {
            Self::Mode => {
                value == MODE_RELEASE
                    || ((0.0..=12.0).contains(&value)
                        && OperatingMode::try_from(value as u8).is_ok())
            }
            Self::Level => (0.0..=4.0).contains(&value) && DRLevel::try_from(value as u8).is_ok(),
            Self::DurationPresent | Self::Release => value == 0.0 || value == 1.0,
        }
    }

    /// The code vocabulary the error names.
    fn allowed(self) -> &'static str {
        match self {
            Self::Mode => "[-1, 12]",
            Self::Level => "[0, 4]",
            Self::DurationPresent | Self::Release => "{0, 1}",
        }
    }

    /// The inclusive outer range a declared bounds pair must lie within.
    fn outer_range(self) -> (f64, f64) {
        match self {
            Self::Mode => (-1.0, 12.0),
            Self::Level => (0.0, 4.0),
            Self::DurationPresent | Self::Release => (0.0, 1.0),
        }
    }

    /// The domain description a bounds error names.
    fn domain_description(self) -> &'static str {
        match self {
            Self::Mode => "integer codes in [-1, 12]",
            Self::Level => "integer codes in [0, 4]",
            Self::DurationPresent | Self::Release => "integer codes in {0, 1}",
        }
    }
}

/// Build one typed [`ControlSignal`] from a per-slot value lookup. Shared by
/// the compiled [`ActionSignal::build`] hot path (which passes a stack
/// closure over its prepared row, allocating nothing) and the standalone
/// [`build_control_signal`] helper (which passes a map lookup). Every
/// required slot is present by schema validation, so the `expect` calls are
/// invariants rather than input handling.
#[inline]
fn build_signal(
    kind: SignalKind,
    mut value: impl FnMut(FieldSlot) -> Option<f64>,
) -> ControlSignal {
    match kind {
        SignalKind::ThermalSetpoint => ControlSignal::ThermalSetpoint {
            heating_setpoint_c: value(FieldSlot::HeatingSetpoint),
            cooling_setpoint_c: value(FieldSlot::CoolingSetpoint),
            deadband_c: value(FieldSlot::Deadband),
        },
        SignalKind::PowerSetpoint => ControlSignal::PowerSetpoint {
            active_power_w: value(FieldSlot::ActivePower)
                .expect("PowerSetpoint carries a required active_power_w column"),
            reactive_power_var: value(FieldSlot::ReactivePower),
            min_soc: value(FieldSlot::MinSoc),
            max_soc: value(FieldSlot::MaxSoc),
        },
        SignalKind::PowerLimit => ControlSignal::PowerLimit {
            max_power_w: value(FieldSlot::MaxPower)
                .expect("PowerLimit carries a required max_power_w column"),
            ramp_rate_w_per_s: value(FieldSlot::RampRate),
        },
        SignalKind::SoCTarget => ControlSignal::SOCTarget {
            target_soc: value(FieldSlot::TargetSoc)
                .expect("SOCTarget carries a required target_soc column"),
            min_soc: value(FieldSlot::MinSoc),
            max_soc: value(FieldSlot::MaxSoc),
        },
        SignalKind::LoadFraction => ControlSignal::LoadFraction {
            fraction: value(FieldSlot::Fraction)
                .expect("LoadFraction carries a required fraction column"),
        },
        SignalKind::DutyCycle => ControlSignal::DutyCycle {
            on_fraction: value(FieldSlot::OnFraction)
                .expect("DutyCycle carries a required on_fraction column"),
            period_s: value(FieldSlot::PeriodS),
            component: None,
        },
        SignalKind::HumiditySetpoint => ControlSignal::HumiditySetpoint {
            target_rh: value(FieldSlot::TargetRh)
                .expect("HumiditySetpoint carries a required target_rh column"),
            min_rh: value(FieldSlot::MinRh),
            max_rh: value(FieldSlot::MaxRh),
        },
        SignalKind::GridConnect => ControlSignal::GridConnect {
            connected: value(FieldSlot::Connected)
                .expect("GridConnect carries a required connected column")
                >= 0.5,
        },
        SignalKind::SelfConsumption => ControlSignal::SelfConsumption {
            enabled: value(FieldSlot::Enabled)
                .expect("SelfConsumption carries a required enabled column")
                >= 0.5,
            solar_only_charging: value(FieldSlot::SolarOnlyCharging).is_some_and(|v| v >= 0.5),
        },
        SignalKind::ReactiveSetpoint => {
            // `release == 1` drops a latched external Q override instead
            // of commanding one. The row's `var` column is required and
            // validated even on a release row, so a release cannot smuggle
            // a non-finite value past the boundary.
            let release = value(FieldSlot::Release);
            let var = value(FieldSlot::ReactiveVar)
                .expect("ReactiveSetpoint carries a required var column");
            if release == Some(1.0) {
                ControlSignal::ReactiveModeRelease
            } else {
                ControlSignal::ReactiveSetpoint { var }
            }
        }
        SignalKind::ModeOverride => {
            let raw = value(FieldSlot::Mode).expect("ModeOverride carries a required mode column");
            if raw == MODE_RELEASE {
                ControlSignal::ModeOverrideRelease
            } else {
                ControlSignal::ModeOverride {
                    mode: OperatingMode::try_from(raw as u8)
                        .expect("prepare_row validated the mode code"),
                }
            }
        }
        SignalKind::DemandResponse => {
            let level = DRLevel::try_from(
                value(FieldSlot::Level).expect("DemandResponse carries a required level column")
                    as u8,
            )
            .expect("prepare_row validated the level code");
            // `duration_s_present == 0` names an absent duration; a missing
            // presence column means the declared duration column is
            // authoritative.
            let duration_s = match value(FieldSlot::DurationPresent) {
                Some(present) if present < 0.5 => None,
                _ => value(FieldSlot::Duration),
            };
            ControlSignal::DemandResponse { level, duration_s }
        }
        SignalKind::UsageMultiplier => ControlSignal::UsageMultiplier {
            multiplier: value(FieldSlot::Multiplier)
                .expect("UsageMultiplier carries a required multiplier column"),
        },
        SignalKind::OccupancyMultiplier | SignalKind::NaturalVentilationOpenFraction => {
            unreachable!("dwelling-target signals are applied by the row methods")
        }
    }
}

/// How [`ActionPlan::prepare_row`] decodes one column before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnEncoding {
    /// A continuous column clamped into its declared bounds.
    Continuous,
    /// A discrete code validated as an exact integer and never clamped.
    Discrete(DiscreteKind),
    /// A dwelling operable-window fraction with the special release sentinel.
    NaturalVentilation { release_enabled: bool },
}

/// The dispatch destination of one compiled action signal.
#[derive(Debug, Clone)]
enum SignalTarget {
    /// One named equipment instance.
    Equipment(Arc<str>),
    /// A reserved equipment group expanded per dwelling in Phase 1.
    UsageGroup(UsageGroup),
    /// The dwelling's persistent occupancy multiplier.
    Occupancy,
    /// The dwelling's persistent operable-window open-fraction override.
    NaturalVentilation,
}

/// The canonical slot a normalized field name feeds for `kind`, or `None`
/// when the field is not part of the signal. Aliases resolve to the same
/// slot, and the compiler refuses a layout naming two aliases of one slot.
fn slot_for(kind: SignalKind, field: &str) -> Option<FieldSlot> {
    let slot = match kind {
        SignalKind::ThermalSetpoint => match field {
            "heating_setpoint_c" | "heat_c" | "setpoint_c" => FieldSlot::HeatingSetpoint,
            "cooling_setpoint_c" | "cool_c" => FieldSlot::CoolingSetpoint,
            "deadband_c" => FieldSlot::Deadband,
            _ => return None,
        },
        SignalKind::PowerSetpoint => match field {
            "active_power_w" => FieldSlot::ActivePower,
            "reactive_power_var" => FieldSlot::ReactivePower,
            "min_soc" => FieldSlot::MinSoc,
            "max_soc" => FieldSlot::MaxSoc,
            _ => return None,
        },
        SignalKind::PowerLimit => match field {
            "max_power_w" => FieldSlot::MaxPower,
            "ramp_rate_w_per_s" => FieldSlot::RampRate,
            _ => return None,
        },
        SignalKind::SoCTarget => match field {
            "target_soc" | "soc" => FieldSlot::TargetSoc,
            "min_soc" => FieldSlot::MinSoc,
            "max_soc" => FieldSlot::MaxSoc,
            _ => return None,
        },
        SignalKind::LoadFraction => match field {
            "fraction" | "load_fraction" => FieldSlot::Fraction,
            _ => return None,
        },
        SignalKind::DutyCycle => match field {
            "on_fraction" | "duty_cycle" => FieldSlot::OnFraction,
            "period_s" => FieldSlot::PeriodS,
            _ => return None,
        },
        SignalKind::HumiditySetpoint => match field {
            "target_rh" => FieldSlot::TargetRh,
            "min_rh" => FieldSlot::MinRh,
            "max_rh" => FieldSlot::MaxRh,
            _ => return None,
        },
        SignalKind::GridConnect => match field {
            "connected" => FieldSlot::Connected,
            _ => return None,
        },
        SignalKind::SelfConsumption => match field {
            "enabled" => FieldSlot::Enabled,
            "solar_only_charging" => FieldSlot::SolarOnlyCharging,
            _ => return None,
        },
        SignalKind::ReactiveSetpoint => match field {
            "var" | "reactive_power_var" => FieldSlot::ReactiveVar,
            "release" => FieldSlot::Release,
            _ => return None,
        },
        SignalKind::ModeOverride => match field {
            "mode" => FieldSlot::Mode,
            _ => return None,
        },
        SignalKind::DemandResponse => match field {
            "level" => FieldSlot::Level,
            "duration_s" => FieldSlot::Duration,
            "duration_s_present" => FieldSlot::DurationPresent,
            _ => return None,
        },
        SignalKind::UsageMultiplier => match field {
            "multiplier" | "usage_multiplier" => FieldSlot::Multiplier,
            _ => return None,
        },
        SignalKind::OccupancyMultiplier => match field {
            "occupancy_multiplier" | "multiplier" => FieldSlot::OccupancyMultiplier,
            _ => return None,
        },
        SignalKind::NaturalVentilationOpenFraction => match field {
            "open_fraction" | "natural_ventilation_open_fraction" => FieldSlot::OpenFraction,
            _ => return None,
        },
    };
    Some(slot)
}

/// One compiled action column: the shared target name, the original field
/// name (for error messages), the clip bounds and whether the column is a
/// `deadband_c` (whose per-dwelling band range Phase 1 checks).
#[derive(Debug, Clone)]
pub struct ActionColumn {
    /// The shared target name the signal dispatches to.
    pub equipment: Arc<str>,
    /// The original field name, as declared in the layout.
    pub field: String,
    /// The declared `(low, high)` bounds. Continuous columns are clamped to
    /// them; discrete columns are range-checked against them and never
    /// clamped.
    pub bounds: (f64, f64),
    is_deadband: bool,
    encoding: ColumnEncoding,
}

/// One compiled signal: its dispatch destination, the signal kind, the
/// winning column index for each field the signal reads, and (for a reserved
/// equipment group) its slot in an [`ActionTargetCache`]'s expansion list.
#[derive(Debug, Clone)]
struct ActionSignal {
    target: SignalTarget,
    kind: SignalKind,
    fields: Vec<(FieldSlot, usize)>,
    group_slot: Option<usize>,
}

impl ActionSignal {
    /// The prepared value at `slot`, or `None` when the column is absent.
    fn value(&self, row: &[f64], slot: FieldSlot) -> Option<f64> {
        self.fields
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|(_, idx)| row[*idx])
    }

    /// Build the typed signal from a prepared row. Every column the signal
    /// reads is present in the plan and validated by
    /// [`ActionPlan::prepare_row`], so the field values match what the
    /// legacy map-based builder produced and the discrete conversions
    /// cannot fail.
    fn build(&self, row: &[f64]) -> ControlSignal {
        let signal = build_signal(self.kind, |slot| self.value(row, slot));
        // A prepared row is finite and clamped to finite bounds, so every
        // numeric field is finite; this is the invariant check.
        assert_no_nan_inf_in_signal(&signal);
        signal
    }

    /// The prepared occupancy multiplier this signal carries.
    fn occupancy_multiplier(&self, row: &[f64]) -> f64 {
        self.value(row, FieldSlot::OccupancyMultiplier)
            .expect("OccupancyMultiplier carries a required occupancy_multiplier column")
    }

    /// The prepared operable-window override this signal carries: the exact
    /// release sentinel decodes to `None`, every other prepared value to
    /// `Some(fraction)`.
    fn natural_ventilation_override(&self, row: &[f64]) -> Option<f64> {
        let raw = self
            .value(row, FieldSlot::OpenFraction)
            .expect("NaturalVentilationOpenFraction carries a required open_fraction column");
        if raw == NAT_VENT_RELEASE {
            None
        } else {
            Some(raw)
        }
    }
}

/// A reusable scratch row: the prepared (validated, continuous-clamped)
/// values for one action row. Only [`ActionPlan::prepare_row`] fills it, so
/// a `PreparedActionRow` handed to [`ActionPlan::try_for_each_signal`] is
/// always the plan's own validated output.
#[derive(Debug, Default)]
pub struct PreparedActionRow {
    values: Vec<f64>,
}

impl PreparedActionRow {
    /// An empty scratch row; `prepare_row` sizes it to the plan's width.
    #[must_use]
    pub fn new() -> Self {
        Self { values: Vec::new() }
    }

    /// The prepared values, in layout order.
    fn values(&self) -> &[f64] {
        &self.values
    }
}

/// The compiled action plan: the columns in layout order and the signals in
/// `BTreeMap` (sorted target) order, matching Python's
/// `sorted(action_values)` and making target order deterministic.
#[derive(Debug)]
pub struct ActionPlan {
    columns: Vec<ActionColumn>,
    signals: Vec<ActionSignal>,
    layout: Vec<(String, String)>,
    action_plan_id: u64,
    /// Reserved equipment groups in the order their signals appear; parallel
    /// to an [`ActionTargetCache`]'s expanded member lists.
    group_targets: Vec<UsageGroup>,
}

impl Clone for ActionPlan {
    /// A clone is a distinct plan instance and takes its own cache identity,
    /// so a cache keyed on either plan always names one immutable plan.
    fn clone(&self) -> Self {
        Self {
            columns: self.columns.clone(),
            signals: self.signals.clone(),
            layout: self.layout.clone(),
            action_plan_id: next_action_plan_id(),
            group_targets: self.group_targets.clone(),
        }
    }
}

/// Per-dwelling resolved target expansions for one immutable [`ActionPlan`].
///
/// The plan's equipment-group targets expand against the dwelling's live
/// roster; this cache holds the sorted matched names so steady-state rows
/// reuse them without per-step allocation. The cache is keyed by
/// `(action_plan_id, dwelling_id, roster_epoch)` ([`ActionPlan::action_plan_id`],
/// [`Dwelling::dwelling_id`], and [`Dwelling::roster_epoch`]); changing the
/// plan, reusing the cache against another dwelling instance (even one with
/// an equal `roster_epoch`), or mutating the dwelling's roster rebuilds it.
#[derive(Debug, Default)]
pub struct ActionTargetCache {
    plan_id: Option<u64>,
    dwelling_id: u64,
    roster_epoch: u64,
    groups: Vec<Vec<Arc<str>>>,
}

impl ActionTargetCache {
    /// Drops the cached plan identity while retaining buffer capacity,
    /// forcing the next use to rebuild the plan's group expansions against
    /// the current roster.
    pub fn invalidate(&mut self) {
        self.plan_id = None;
    }

    /// Ensures the cache holds `plan`'s group expansions for `dwelling`.
    fn ensure_for(&mut self, plan: &ActionPlan, dwelling: &Dwelling) {
        let plan_changed = self.plan_id != Some(plan.action_plan_id);
        if plan_changed {
            self.plan_id = Some(plan.action_plan_id);
            self.groups.resize_with(plan.group_targets.len(), Vec::new);
        }
        let dwelling_id = dwelling.dwelling_id();
        let epoch = dwelling.roster_epoch();
        if !plan_changed && self.dwelling_id == dwelling_id && self.roster_epoch == epoch {
            return;
        }
        self.dwelling_id = dwelling_id;
        self.roster_epoch = epoch;
        for (group, members) in plan.group_targets.iter().zip(self.groups.iter_mut()) {
            members.clear();
            for equipment in dwelling.equipment() {
                if equipment.usage_group() == Some(*group) {
                    members.push(Arc::from(equipment.descriptor().name.as_str()));
                }
            }
            members.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
        }
    }
}

impl ActionPlan {
    /// Compile and validate an action layout.
    ///
    /// The static checks run once here rather than on every step: bounds
    /// length and shape, duplicate and case-variant duplicate fields,
    /// duplicate aliases of one canonical slot, removed action keys, unknown
    /// signal types and unknown reserved targets, unknown fields across all
    /// fifteen signal kinds, a `ThermalSetpoint` deadband that names no
    /// setpoint, a missing required field for any signal kind, a
    /// `duration_s_present` without a `duration_s`, and custom bounds held to
    /// the field's numeric domain or canonical discrete code domain
    /// (including the target-specific natural-ventilation release bounds).
    /// Per-dwelling checks (the deadband band range, equipment-group
    /// expansion and capability checks, the equipment's queue-time
    /// acceptance) stay in Phase 1 because only a dwelling can decide them.
    ///
    /// # Errors
    ///
    /// An [`ActionPlanError`] naming the first fault.
    pub fn compile(
        action_layout: &[(String, String)],
        signal_type_by_equipment: &HashMap<String, String>,
        action_bounds: &[(f64, f64)],
    ) -> Result<Self, ActionPlanError> {
        validate_action_bounds(action_layout, action_bounds)?;

        // Columns grouped by target, preserving layout order for the
        // finite-check index and the duplicate count.
        let mut by_equipment: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (idx, (equipment, _)) in action_layout.iter().enumerate() {
            by_equipment
                .entry(equipment.as_str())
                .or_default()
                .push(idx);
        }

        // Duplicate detection: per target a normalized (lowercased) field
        // may appear once. Case-variant duplicates collapse to one field and
        // are refused, where the legacy HashMap builder silently kept one at
        // nondeterministic iteration order.
        let mut consumed = 0usize;
        for columns in by_equipment.values() {
            let unique: BTreeSet<String> = columns
                .iter()
                .map(|&idx| action_layout[idx].1.to_lowercase())
                .collect();
            consumed += unique.len();
        }
        if consumed != action_layout.len() {
            return Err(ActionPlanError::DuplicateFields {
                unique: consumed,
                total: action_layout.len(),
            });
        }

        // One shared target name per target, so a compiled concrete signal
        // holds the Arc the dispatcher queues without re-allocating it.
        let mut target_names: BTreeMap<&str, Arc<str>> = BTreeMap::new();
        for (equipment, _) in action_layout {
            target_names
                .entry(equipment.as_str())
                .or_insert_with(|| Arc::from(equipment.as_str()));
        }

        let mut kind_by_equipment: HashMap<&str, SignalKind> = HashMap::new();
        let mut signals = Vec::with_capacity(by_equipment.len());
        let mut group_targets: Vec<UsageGroup> = Vec::new();
        for (equipment, column_indices) in &by_equipment {
            let signal_type = signal_type_by_equipment.get(*equipment).ok_or_else(|| {
                ActionPlanError::NoSignalType {
                    equipment: (*equipment).to_string(),
                }
            })?;

            // Removed action keys are refused before the signal type is
            // parsed, naming the replacement, in layout order.
            for &idx in column_indices {
                let field = action_layout[idx].1.to_lowercase();
                if let Some(replacement) = removed_key(KeyScope::ControlSignal, &field) {
                    return Err(ActionPlanError::RemovedKey {
                        field,
                        replacement: replacement.to_string(),
                    });
                }
            }

            let kind = SignalKind::parse(signal_type)?;
            let target = target_for(equipment, kind, &target_names)?;

            // Resolve each column to its canonical field slot. Unknown
            // fields fail closed uniformly across every signal kind, and two
            // aliases of one slot are refused rather than silently ranked.
            let slots = collect_slots(
                kind,
                equipment,
                column_indices
                    .iter()
                    .map(|&idx| (action_layout[idx].1.to_lowercase(), idx)),
            )?;
            validate_schema(kind, equipment, &slots)?;

            kind_by_equipment.insert(equipment, kind);
            let group_slot = match &target {
                SignalTarget::UsageGroup(group) => {
                    let slot = group_targets.len();
                    group_targets.push(*group);
                    Some(slot)
                }
                _ => None,
            };
            signals.push(ActionSignal {
                target,
                kind,
                fields: slots.into_iter().collect(),
                group_slot,
            });
        }

        let mut columns = Vec::with_capacity(action_layout.len());
        for (idx, (equipment, field)) in action_layout.iter().enumerate() {
            let kind = kind_by_equipment[equipment.as_str()];
            let (low, high) = action_bounds[idx];
            let is_deadband = field.eq_ignore_ascii_case("deadband_c");
            let slot = slot_for(kind, &field.to_lowercase())
                .expect("compile validated every layout field");
            if !is_deadband {
                if kind == SignalKind::NaturalVentilationOpenFraction {
                    validate_natural_ventilation_bounds(equipment, field, low, high)?;
                } else if let Some(discrete) = DiscreteKind::for_slot(slot) {
                    validate_discrete_bounds(discrete, equipment, field, low, high)?;
                } else {
                    let domain = slot_domain(slot);
                    if !domain.contains(low) || !domain.contains(high) {
                        return Err(ActionPlanError::BoundsOutsideDomain {
                            equipment: equipment.clone(),
                            field: field.clone(),
                            low,
                            high,
                            domain: domain.description(),
                        });
                    }
                }
            }
            let encoding = match kind {
                SignalKind::NaturalVentilationOpenFraction => ColumnEncoding::NaturalVentilation {
                    release_enabled: low == NAT_VENT_RELEASE,
                },
                _ => DiscreteKind::for_slot(slot)
                    .map_or(ColumnEncoding::Continuous, ColumnEncoding::Discrete),
            };
            columns.push(ActionColumn {
                equipment: Arc::clone(&target_names[equipment.as_str()]),
                field: field.clone(),
                bounds: action_bounds[idx],
                is_deadband,
                encoding,
            });
        }

        Ok(Self {
            columns,
            signals,
            layout: action_layout.to_vec(),
            action_plan_id: next_action_plan_id(),
            group_targets,
        })
    }

    /// The plan's process-unique identity, assigned at compilation and
    /// unchanged by a clone-free reference; cache entries key on it so two
    /// distinct plans never share a resolved-target cache.
    #[must_use]
    pub fn action_plan_id(&self) -> u64 {
        self.action_plan_id
    }

    /// The number of action columns.
    #[must_use]
    pub fn n_columns(&self) -> usize {
        self.columns.len()
    }

    /// The columns whose field is `deadband_c`, whose bounds Phase 1 checks
    /// against the dwelling's thermostat band.
    pub fn deadband_columns(&self) -> impl Iterator<Item = &ActionColumn> {
        self.columns.iter().filter(|column| column.is_deadband)
    }

    /// The original layout.
    #[must_use]
    pub fn layout(&self) -> &[(String, String)] {
        &self.layout
    }

    /// Validate `raw` and write the prepared row into `out`, returning how
    /// many continuous values were clamped. Continuous columns are clamped
    /// to their declared bounds; discrete columns must be exact integers
    /// within their declared bounds and are copied unchanged, never clamped.
    /// The plan is not mutated and no dwelling is touched, so a refused row
    /// leaves the caller free to try another.
    ///
    /// # Errors
    ///
    /// An [`ActionPlanError`] naming the first fault. `out` may be partially
    /// written; it is scratch, and only a successful return makes it the
    /// plan's prepared output.
    pub fn prepare_row(
        &self,
        raw: &[f64],
        out: &mut PreparedActionRow,
    ) -> Result<u64, ActionPlanError> {
        if raw.len() != self.columns.len() {
            return Err(ActionPlanError::RowLength {
                expected: self.columns.len(),
                got: raw.len(),
            });
        }
        out.values.clear();
        out.values.resize(self.columns.len(), 0.0);
        let mut clamped = 0u64;
        for (idx, column) in self.columns.iter().enumerate() {
            let raw_value = raw[idx];
            if !raw_value.is_finite() {
                return Err(ActionPlanError::NonFiniteAction {
                    index: idx,
                    equipment: column.equipment.to_string(),
                    field: column.field.clone(),
                    value: raw_value,
                });
            }
            match column.encoding {
                ColumnEncoding::Discrete(kind) => {
                    if raw_value.fract() != 0.0 {
                        return Err(ActionPlanError::FractionalDiscrete {
                            index: idx,
                            equipment: column.equipment.to_string(),
                            field: column.field.clone(),
                            value: raw_value,
                        });
                    }
                    let (low, high) = column.bounds;
                    if raw_value < low || raw_value > high {
                        return Err(ActionPlanError::DiscreteOutOfRange {
                            index: idx,
                            equipment: column.equipment.to_string(),
                            field: column.field.clone(),
                            value: raw_value,
                            low,
                            high,
                        });
                    }
                    if !kind.accepts(raw_value) {
                        return Err(ActionPlanError::DiscreteNotConvertible {
                            index: idx,
                            equipment: column.equipment.to_string(),
                            field: column.field.clone(),
                            value: raw_value,
                            allowed: kind.allowed(),
                        });
                    }
                    out.values[idx] = raw_value;
                }
                ColumnEncoding::NaturalVentilation { release_enabled } => {
                    if raw_value < 0.0 {
                        if release_enabled && raw_value == NAT_VENT_RELEASE {
                            out.values[idx] = raw_value;
                            continue;
                        }
                        return Err(ActionPlanError::NegativeNaturalVentilation {
                            index: idx,
                            equipment: column.equipment.to_string(),
                            field: column.field.clone(),
                            value: raw_value,
                            release_enabled,
                        });
                    }
                    let (low, high) = if release_enabled {
                        (0.0, column.bounds.1)
                    } else {
                        column.bounds
                    };
                    let clipped = raw_value.clamp(low, high);
                    if clipped != raw_value {
                        clamped += 1;
                    }
                    out.values[idx] = hares_types::canonicalize_signed_zero(clipped);
                }
                ColumnEncoding::Continuous => {
                    let clipped = raw_value.clamp(column.bounds.0, column.bounds.1);
                    if clipped != raw_value {
                        clamped += 1;
                    }
                    out.values[idx] = clipped;
                }
            }
        }
        Ok(clamped)
    }

    /// Validate one dwelling's raw action row against this plan, writing the
    /// prepared row into `prepared` and returning how many continuous values
    /// were clamped. This is the whole of a batch's per-dwelling Phase-1
    /// check, run before anything is queued: each `deadband_c` column's hold
    /// against its target's thermostat band in this dwelling, the
    /// finite/discrete screen and continuous clamp of
    /// [`Self::prepare_row`], the reserved equipment-group expansion, the
    /// dwelling-target bounds, and the queue-time acceptance of every built
    /// signal. No dwelling state changes, so a refused row leaves the caller
    /// free to try another.
    ///
    /// The prepared row and the clamp count belong to the plan and the raw
    /// row rather than to the dwelling: bounds belong to the plan, so two
    /// dwellings handed the same raw row prepare identical values and count
    /// the same clamps. Only the band hold, group expansion, and queue-time
    /// acceptance are per-dwelling, which is why a batch validates one row
    /// per home.
    ///
    /// # Errors
    ///
    /// [`ActionRowError`] naming the first fault.
    pub fn validate_row(
        &self,
        dwelling: &Dwelling,
        raw: &[f64],
        prepared: &mut PreparedActionRow,
    ) -> Result<u64, ActionRowError> {
        let mut cache = ActionTargetCache::default();
        self.validate_row_with_check_cached(
            dwelling,
            raw,
            prepared,
            &mut cache,
            |equipment, signal| dwelling.check_control(equipment, signal),
        )
    }

    /// Validate one dwelling's raw action row against this plan, delegating
    /// each built signal's queue-time check to `check_control`.
    ///
    /// This holds the single canonical Phase-1 check (deadband band range,
    /// [`Self::prepare_row`], reserved-target expansion and dwelling-target
    /// validation, and queue-time signal validation) so callers that wrap
    /// `dwelling.check_control` (for example, to scope a host exception
    /// slot) share the exact same validation policy.
    ///
    /// # Errors
    ///
    /// [`ActionRowError`] naming the first fault.
    pub fn validate_row_with_check(
        &self,
        dwelling: &Dwelling,
        raw: &[f64],
        prepared: &mut PreparedActionRow,
        check_control: impl FnMut(&Arc<str>, &ControlSignal) -> Result<(), HaresError>,
    ) -> Result<u64, ActionRowError> {
        let mut cache = ActionTargetCache::default();
        self.validate_row_with_check_cached(dwelling, raw, prepared, &mut cache, check_control)
    }

    /// Validate one dwelling's raw action row against this plan, reusing
    /// `cache`'s resolved group expansions for this plan, dwelling, and roster
    /// epoch.
    ///
    /// # Errors
    ///
    /// [`ActionRowError`] naming the first fault.
    pub fn validate_row_cached(
        &self,
        dwelling: &Dwelling,
        raw: &[f64],
        prepared: &mut PreparedActionRow,
        cache: &mut ActionTargetCache,
    ) -> Result<u64, ActionRowError> {
        self.validate_row_with_check_cached(dwelling, raw, prepared, cache, |equipment, signal| {
            dwelling.check_control(equipment, signal)
        })
    }

    /// [`Self::validate_row_with_check`] reusing `cache`'s resolved group
    /// expansions for this plan, dwelling, and roster epoch.
    ///
    /// # Errors
    ///
    /// [`ActionRowError`] naming the first fault.
    pub fn validate_row_with_check_cached(
        &self,
        dwelling: &Dwelling,
        raw: &[f64],
        prepared: &mut PreparedActionRow,
        cache: &mut ActionTargetCache,
        mut check_control: impl FnMut(&Arc<str>, &ControlSignal) -> Result<(), HaresError>,
    ) -> Result<u64, ActionRowError> {
        for column in self.deadband_columns() {
            let band = dwelling
                .band_range_of(&column.equipment)
                .map_err(|source| ActionRowError::Dwelling { source })?
                .ok_or_else(|| ActionRowError::DeadbandWithoutThermostat {
                    equipment: column.equipment.to_string(),
                    field: column.field.clone(),
                })?;
            let (low, high) = column.bounds;
            let (band_low, band_high) = band;
            if low < band_low || high > band_high {
                return Err(ActionRowError::DeadbandOutsideBand {
                    equipment: column.equipment.to_string(),
                    field: column.field.clone(),
                    low,
                    high,
                    band,
                });
            }
        }
        let clamped = self
            .prepare_row(raw, prepared)
            .map_err(ActionRowError::Plan)?;
        cache.ensure_for(self, dwelling);
        let values = prepared.values();
        for signal in &self.signals {
            match &signal.target {
                SignalTarget::Equipment(equipment) => {
                    let control = signal.build(values);
                    check_control(equipment, &control)
                        .map_err(|source| ActionRowError::Dwelling { source })?;
                }
                SignalTarget::UsageGroup(_) => {
                    let control = signal.build(values);
                    let slot = signal
                        .group_slot
                        .expect("a usage-group signal carries its expansion slot");
                    for equipment in &cache.groups[slot] {
                        check_control(equipment, &control)
                            .map_err(|source| ActionRowError::Dwelling { source })?;
                    }
                }
                SignalTarget::Occupancy => {
                    let multiplier = signal.occupancy_multiplier(values);
                    Dwelling::checked_occupancy_multiplier(multiplier)
                        .map_err(|source| ActionRowError::Dwelling { source })?;
                }
                SignalTarget::NaturalVentilation => {
                    let override_fraction = signal.natural_ventilation_override(values);
                    validate_natural_ventilation_override(override_fraction).map_err(
                        |message| ActionRowError::Dwelling {
                            source: HaresError::InvalidState(message),
                        },
                    )?;
                }
            }
        }
        Ok(clamped)
    }

    /// Apply a row this plan validated to one dwelling: record the row's
    /// clamp count against the run's health counters, then queue every
    /// compiled signal in sorted target order (expanding reserved equipment
    /// groups against the dwelling's live roster and applying the dwelling
    /// targets). `prepared` and `clamped` must be the ones
    /// [`Self::validate_row`] produced for this dwelling's raw row.
    ///
    /// # Errors
    ///
    /// [`ActionRowError::Dwelling`] when the run's health policy ends on the
    /// row's clamp count, or when an equipment that updates its state eagerly
    /// refuses its signal.
    pub fn apply_row(
        &self,
        dwelling: &mut Dwelling,
        prepared: &PreparedActionRow,
        clamped: u64,
    ) -> Result<(), ActionRowError> {
        self.apply_row_with(
            dwelling,
            prepared,
            clamped,
            |dwelling, equipment, signal| {
                dwelling.apply_control_validated_arc(Arc::clone(equipment), signal, None)
            },
        )
    }

    /// Apply a validated row to one dwelling, delegating every expanded
    /// equipment signal to `apply_control` while applying the dwelling-level
    /// `@occupancy` and `@natural_ventilation` setters directly. Symmetric
    /// with [`Self::validate_row_with_check`], so a caller that wraps control
    /// dispatch (for example to scope host-equipment exceptions) shares the
    /// exact dispatch semantics of [`Self::apply_row`].
    ///
    /// # Errors
    ///
    /// As [`Self::apply_row`], plus any error the caller's closure returns.
    pub fn apply_row_with(
        &self,
        dwelling: &mut Dwelling,
        prepared: &PreparedActionRow,
        clamped: u64,
        apply_control: impl FnMut(&mut Dwelling, &Arc<str>, ControlSignal) -> Result<(), HaresError>,
    ) -> Result<(), ActionRowError> {
        let mut cache = ActionTargetCache::default();
        self.apply_row_with_cached(dwelling, prepared, clamped, &mut cache, apply_control)
    }

    /// [`Self::apply_row`] reusing `cache`'s resolved group expansions for
    /// this plan, dwelling, and roster epoch.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_row`].
    pub fn apply_row_cached(
        &self,
        dwelling: &mut Dwelling,
        prepared: &PreparedActionRow,
        clamped: u64,
        cache: &mut ActionTargetCache,
    ) -> Result<(), ActionRowError> {
        self.apply_row_with_cached(
            dwelling,
            prepared,
            clamped,
            cache,
            |dwelling, equipment, signal| {
                dwelling.apply_control_validated_arc(Arc::clone(equipment), signal, None)
            },
        )
    }

    /// [`Self::apply_row_with`] reusing `cache`'s resolved group expansions
    /// for this plan, dwelling, and roster epoch.
    ///
    /// # Errors
    ///
    /// As [`Self::apply_row_with`].
    pub fn apply_row_with_cached(
        &self,
        dwelling: &mut Dwelling,
        prepared: &PreparedActionRow,
        clamped: u64,
        cache: &mut ActionTargetCache,
        mut apply_control: impl FnMut(&mut Dwelling, &Arc<str>, ControlSignal) -> Result<(), HaresError>,
    ) -> Result<(), ActionRowError> {
        let values = prepared.values();
        assert_eq!(
            values.len(),
            self.columns.len(),
            "PreparedActionRow width {} does not match the plan's {} columns: call prepare_row first",
            values.len(),
            self.columns.len(),
        );
        cache.ensure_for(self, dwelling);
        dwelling
            .record_clamped_actions(clamped)
            .map_err(|source| ActionRowError::Dwelling { source })?;
        for signal in &self.signals {
            match &signal.target {
                SignalTarget::Equipment(equipment) => {
                    let control = signal.build(values);
                    apply_control(dwelling, equipment, control)
                        .map_err(|source| ActionRowError::Dwelling { source })?;
                }
                SignalTarget::UsageGroup(_) => {
                    let slot = signal
                        .group_slot
                        .expect("a usage-group signal carries its expansion slot");
                    for equipment in &cache.groups[slot] {
                        let control = signal.build(values);
                        apply_control(dwelling, equipment, control)
                            .map_err(|source| ActionRowError::Dwelling { source })?;
                    }
                }
                SignalTarget::Occupancy => {
                    dwelling
                        .set_occupancy_multiplier(signal.occupancy_multiplier(values))
                        .map_err(|source| ActionRowError::Dwelling { source })?;
                }
                SignalTarget::NaturalVentilation => {
                    dwelling
                        .set_natural_ventilation_open_fraction_override(
                            signal.natural_ventilation_override(values),
                        )
                        .map_err(|source| ActionRowError::Dwelling { source })?;
                }
            }
        }
        Ok(())
    }

    /// Build every concrete-equipment signal from a prepared row and hand
    /// each to `f` with its shared target name, in sorted target order. No
    /// per-call heap allocation: the signals are constructed on the stack.
    ///
    /// Plans carrying reserved targets (`@`-prefixed groups or dwelling
    /// setters) must be applied through [`Self::validate_row`] and
    /// [`Self::apply_row`] (or their `_with` / `_cached` forms), which expand
    /// and validate them against a dwelling; calling this method on such a
    /// plan is a loud invariant violation rather than a silent skip.
    ///
    /// The row must be the one this plan's [`ActionPlan::prepare_row`]
    /// produced; a row of another width is a loud invariant violation rather
    /// than a silently wrong signal.
    ///
    /// # Panics
    ///
    /// Panics when the plan carries a reserved target, which requires a
    /// dwelling to expand or apply; use the row validation and apply methods
    /// instead.
    pub fn try_for_each_signal<E>(
        &self,
        row: &PreparedActionRow,
        mut f: impl FnMut(&Arc<str>, ControlSignal) -> Result<(), E>,
    ) -> Result<(), E> {
        let values = row.values();
        assert_eq!(
            values.len(),
            self.columns.len(),
            "PreparedActionRow width {} does not match the plan's {} columns: call prepare_row first",
            values.len(),
            self.columns.len(),
        );
        for signal in &self.signals {
            match &signal.target {
                SignalTarget::Equipment(equipment) => {
                    f(equipment, signal.build(values))?;
                }
                SignalTarget::UsageGroup(_)
                | SignalTarget::Occupancy
                | SignalTarget::NaturalVentilation => {
                    panic!(
                        "ActionPlan::try_for_each_signal only dispatches concrete equipment \
                         targets; use validate_row/apply_row or apply_row_with for reserved targets"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Resolves one compiled target string and parsed signal kind into its
/// dispatch destination, enforcing the reserved `@`-target vocabulary and
/// target/signal-kind pairing.
fn target_for(
    equipment: &str,
    kind: SignalKind,
    target_names: &BTreeMap<&str, Arc<str>>,
) -> Result<SignalTarget, ActionPlanError> {
    if equipment.starts_with('@') {
        let (target, expected_kind) =
            if let Some(group) = usage_group_for_reserved_target(equipment) {
                (SignalTarget::UsageGroup(group), SignalKind::UsageMultiplier)
            } else {
                match equipment {
                    OCCUPANCY_TARGET => (SignalTarget::Occupancy, SignalKind::OccupancyMultiplier),
                    NATURAL_VENTILATION_TARGET => (
                        SignalTarget::NaturalVentilation,
                        SignalKind::NaturalVentilationOpenFraction,
                    ),
                    other => {
                        return Err(ActionPlanError::UnknownReservedTarget {
                            target: other.to_string(),
                        });
                    }
                }
            };
        if kind != expected_kind {
            return Err(ActionPlanError::ReservedTargetSignalType {
                target: equipment.to_string(),
                expected: expected_kind.name(),
                got: kind.name(),
            });
        }
        return Ok(target);
    }
    if matches!(
        kind,
        SignalKind::OccupancyMultiplier | SignalKind::NaturalVentilationOpenFraction
    ) {
        return Err(ActionPlanError::SignalTypeRequiresReservedTarget {
            equipment: equipment.to_string(),
            signal_type: kind.name(),
        });
    }
    Ok(SignalTarget::Equipment(Arc::clone(
        &target_names[equipment],
    )))
}

/// Resolve a signal kind's normalized layout fields to their canonical slots.
///
/// Unknown fields fail closed uniformly across every signal kind, and two
/// aliases of one slot are refused rather than silently ranked.
fn collect_slots(
    kind: SignalKind,
    equipment: &str,
    columns: impl Iterator<Item = (String, usize)>,
) -> Result<BTreeMap<FieldSlot, usize>, ActionPlanError> {
    let mut slots = BTreeMap::new();
    let mut slot_fields: BTreeMap<FieldSlot, String> = BTreeMap::new();
    for (field, idx) in columns {
        let Some(slot) = slot_for(kind, &field) else {
            return Err(ActionPlanError::UnknownField {
                equipment: equipment.to_string(),
                field,
                signal_type: kind.name().to_string(),
            });
        };
        if let Some(first) = slot_fields.get(&slot) {
            return Err(ActionPlanError::DuplicateSlotAlias {
                equipment: equipment.to_string(),
                first: first.clone(),
                second: field,
                canonical: slot_name(slot),
            });
        }
        slot_fields.insert(slot, field);
        slots.insert(slot, idx);
    }
    Ok(slots)
}

/// The required field a signal kind is missing, naming the canonical field
/// (or the setpoint pair for `ThermalSetpoint`), or `None` when complete.
fn missing_required_field(
    kind: SignalKind,
    slots: &BTreeMap<FieldSlot, usize>,
) -> Option<&'static str> {
    let has = |slot| slots.contains_key(&slot);
    match kind {
        SignalKind::ThermalSetpoint => {
            if !has(FieldSlot::HeatingSetpoint) && !has(FieldSlot::CoolingSetpoint) {
                Some("heating_setpoint_c or cooling_setpoint_c")
            } else {
                None
            }
        }
        SignalKind::PowerSetpoint => (!has(FieldSlot::ActivePower)).then_some("active_power_w"),
        SignalKind::PowerLimit => (!has(FieldSlot::MaxPower)).then_some("max_power_w"),
        SignalKind::SoCTarget => (!has(FieldSlot::TargetSoc)).then_some("target_soc"),
        SignalKind::LoadFraction => (!has(FieldSlot::Fraction)).then_some("fraction"),
        SignalKind::DutyCycle => (!has(FieldSlot::OnFraction)).then_some("on_fraction"),
        SignalKind::HumiditySetpoint => (!has(FieldSlot::TargetRh)).then_some("target_rh"),
        SignalKind::GridConnect => (!has(FieldSlot::Connected)).then_some("connected"),
        SignalKind::SelfConsumption => (!has(FieldSlot::Enabled)).then_some("enabled"),
        SignalKind::ReactiveSetpoint => (!has(FieldSlot::ReactiveVar)).then_some("var"),
        SignalKind::ModeOverride => (!has(FieldSlot::Mode)).then_some("mode"),
        SignalKind::DemandResponse => (!has(FieldSlot::Level)).then_some("level"),
        SignalKind::UsageMultiplier => (!has(FieldSlot::Multiplier)).then_some("multiplier"),
        SignalKind::OccupancyMultiplier => {
            (!has(FieldSlot::OccupancyMultiplier)).then_some("occupancy_multiplier")
        }
        SignalKind::NaturalVentilationOpenFraction => {
            (!has(FieldSlot::OpenFraction)).then_some("open_fraction")
        }
    }
}

/// Validate a signal kind's required fields and cross-field layout rules.
fn validate_schema(
    kind: SignalKind,
    equipment: &str,
    slots: &BTreeMap<FieldSlot, usize>,
) -> Result<(), ActionPlanError> {
    // A deadband on a ThermalSetpoint applies only with a named setpoint:
    // the release form carries none.
    if kind == SignalKind::ThermalSetpoint
        && slots.contains_key(&FieldSlot::Deadband)
        && !slots.contains_key(&FieldSlot::HeatingSetpoint)
        && !slots.contains_key(&FieldSlot::CoolingSetpoint)
    {
        return Err(ActionPlanError::DeadbandWithoutSetpoint);
    }
    if let Some(field) = missing_required_field(kind, slots) {
        return Err(ActionPlanError::MissingField {
            equipment: equipment.to_string(),
            signal_type: kind.name().to_string(),
            field: field.to_string(),
        });
    }
    if kind == SignalKind::DemandResponse
        && slots.contains_key(&FieldSlot::DurationPresent)
        && !slots.contains_key(&FieldSlot::Duration)
    {
        return Err(ActionPlanError::DurationPresentWithoutDuration {
            equipment: equipment.to_string(),
        });
    }
    Ok(())
}

/// Infer one signal kind from a layout's field set and validate its complete
/// schema. Used by the Python gym's `sorted_action_layout`
/// so concrete layouts are validated by the same rules the compiled plan
/// enforces.
pub fn infer_signal_type(fields: &[String]) -> Result<&'static str, ActionPlanError> {
    let normalized: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    let unique: BTreeSet<&str> = normalized.iter().map(String::as_str).collect();
    if unique.len() != normalized.len() {
        return Err(ActionPlanError::DuplicateFields {
            unique: unique.len(),
            total: normalized.len(),
        });
    }
    let has = |name: &str| unique.contains(name);
    let kind = if has("release") {
        SignalKind::ReactiveSetpoint
    } else if has("heating_setpoint_c")
        || has("heat_c")
        || has("setpoint_c")
        || has("cooling_setpoint_c")
        || has("cool_c")
        || has("deadband_c")
    {
        SignalKind::ThermalSetpoint
    } else if has("active_power_w") {
        SignalKind::PowerSetpoint
    } else if has("max_power_w") || has("ramp_rate_w_per_s") {
        SignalKind::PowerLimit
    } else if has("target_soc") || has("soc") || has("min_soc") || has("max_soc") {
        SignalKind::SoCTarget
    } else if has("occupancy_multiplier") {
        SignalKind::OccupancyMultiplier
    } else if has("multiplier") || has("usage_multiplier") {
        SignalKind::UsageMultiplier
    } else if has("open_fraction") || has("natural_ventilation_open_fraction") {
        SignalKind::NaturalVentilationOpenFraction
    } else if has("fraction") || has("load_fraction") {
        SignalKind::LoadFraction
    } else if has("on_fraction") || has("duty_cycle") || has("period_s") {
        SignalKind::DutyCycle
    } else if has("target_rh") || has("min_rh") || has("max_rh") {
        SignalKind::HumiditySetpoint
    } else if has("connected") {
        SignalKind::GridConnect
    } else if has("enabled") || has("solar_only_charging") {
        SignalKind::SelfConsumption
    } else if has("reactive_power_var") || has("var") {
        SignalKind::ReactiveSetpoint
    } else if has("mode") {
        SignalKind::ModeOverride
    } else if has("level") || has("duration_s") || has("duration_s_present") {
        SignalKind::DemandResponse
    } else {
        return Err(ActionPlanError::UnsupportedActionFields {
            fields: normalized
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        });
    };
    let slots = collect_slots(
        kind,
        "",
        normalized
            .into_iter()
            .enumerate()
            .map(|(idx, field)| (field, idx)),
    )?;
    validate_schema(kind, "", &slots)?;
    Ok(kind.name())
}

/// Validate a raw discrete action column before any continuous clamping
/// runs. Only the declared discrete columns of `signal_type` are checked;
/// continuous columns pass through untouched.
pub fn validate_discrete_action(
    signal_type: &str,
    field: &str,
    value: f64,
) -> Result<(), ActionPlanError> {
    validate_discrete_action_with_optional_bounds(signal_type, field, value, None)
}

/// Validate declared `(low, high)` bounds syntax and, for declared discrete
/// columns of `signal_type`, validate the raw action value against both its
/// canonical code vocabulary and those bounds. Malformed `(low, high)` pairs
/// (non-finite or `low > high`) are rejected before checking whether `field`
/// is discrete; valid bounds on continuous columns pass through untouched.
pub fn validate_discrete_action_with_bounds(
    signal_type: &str,
    field: &str,
    value: f64,
    low: f64,
    high: f64,
) -> Result<(), ActionPlanError> {
    validate_bounds_pair("", field, low, high)?;
    validate_discrete_action_with_optional_bounds(signal_type, field, value, Some((low, high)))
}

fn validate_discrete_action_with_optional_bounds(
    signal_type: &str,
    field: &str,
    value: f64,
    declared_bounds: Option<(f64, f64)>,
) -> Result<(), ActionPlanError> {
    let kind = SignalKind::parse(signal_type)?;
    let field = field.to_lowercase();
    let Some(slot) = slot_for(kind, &field) else {
        return Ok(());
    };
    let Some(discrete) = DiscreteKind::for_slot(slot) else {
        return Ok(());
    };
    if !value.is_finite() || value.fract() != 0.0 {
        return Err(ActionPlanError::DiscreteActionFractional { field, value });
    }
    let (canonical_low, canonical_high) = discrete.outer_range();
    if value < canonical_low || value > canonical_high {
        return Err(ActionPlanError::DiscreteActionOutOfRange {
            field,
            value,
            low: canonical_low,
            high: canonical_high,
        });
    }
    if let Some((low, high)) = declared_bounds {
        validate_discrete_bounds(discrete, "", &field, low, high)?;
        if value < low || value > high {
            return Err(ActionPlanError::DiscreteActionOutOfRange {
                field,
                value,
                low,
                high,
            });
        }
    }
    Ok(())
}

/// Build a typed [`ControlSignal`] from a signal type name and field values,
/// sharing the compiled plan's signal builder and strict schema rules.
pub fn build_control_signal(
    signal_type: &str,
    values: &[(String, f64)],
) -> Result<ControlSignal, ActionPlanError> {
    let kind = SignalKind::parse(signal_type)?;
    let normalized: Vec<(String, usize)> = values
        .iter()
        .enumerate()
        .map(|(idx, (field, _))| (field.to_lowercase(), idx))
        .collect();
    let unique: BTreeSet<&str> = normalized.iter().map(|(field, _)| field.as_str()).collect();
    if unique.len() != normalized.len() {
        return Err(ActionPlanError::DuplicateFields {
            unique: unique.len(),
            total: normalized.len(),
        });
    }
    for (field, idx) in &normalized {
        let value = values[*idx].1;
        if !value.is_finite() {
            return Err(ActionPlanError::InvalidSignal {
                message: format!("{field} must be finite, got {value}"),
            });
        }
    }
    let slots = collect_slots(
        kind,
        "",
        normalized.iter().map(|(field, idx)| (field.clone(), *idx)),
    )?;
    validate_schema(kind, "", &slots)?;
    for (field, idx) in &normalized {
        let slot = slot_for(kind, field).expect("schema validation accepted every field");
        if DiscreteKind::for_slot(slot).is_some() {
            validate_discrete_action(signal_type, field, values[*idx].1)?;
            continue;
        }
        let value = values[*idx].1;
        let domain_is_erased = matches!(
            slot,
            FieldSlot::Connected | FieldSlot::Enabled | FieldSlot::SolarOnlyCharging
        ) || (slot == FieldSlot::Duration
            && slots
                .get(&FieldSlot::DurationPresent)
                .is_some_and(|&present| values[present].1 == 0.0));
        // Boolean conversion and a suppressed duration erase the raw value
        // before ControlSignal's validator can check it. Validate those
        // values here; every other field stays on that central validator.
        if domain_is_erased {
            let domain = slot_domain(slot);
            if !domain.contains(value) {
                return Err(ActionPlanError::InvalidSignal {
                    message: format!(
                        "{field} invalid: {value}, expected {}",
                        domain.description()
                    ),
                });
            }
        }
    }
    if matches!(
        kind,
        SignalKind::OccupancyMultiplier | SignalKind::NaturalVentilationOpenFraction
    ) {
        return Err(ActionPlanError::UnsupportedSignalType {
            signal_type: signal_type.to_string(),
        });
    }
    let signal = build_signal(kind, |slot| slots.get(&slot).map(|&idx| values[idx].1));
    signal
        .validate_numeric_bounds()
        .map_err(|err| ActionPlanError::InvalidSignal {
            message: err.to_string(),
        })?;
    Ok(signal)
}

/// The continuous numeric domain of one field slot. Discrete slots are
/// validated against their code vocabulary instead and are unreachable here.
fn slot_domain(slot: FieldSlot) -> NumericDomain {
    match slot {
        FieldSlot::HeatingSetpoint => HEATING_SETPOINT_DOMAIN,
        FieldSlot::CoolingSetpoint => COOLING_SETPOINT_DOMAIN,
        FieldSlot::ActivePower | FieldSlot::ReactivePower | FieldSlot::ReactiveVar => FINITE_DOMAIN,
        FieldSlot::MaxPower
        | FieldSlot::RampRate
        | FieldSlot::PeriodS
        | FieldSlot::Duration
        | FieldSlot::Multiplier
        | FieldSlot::OccupancyMultiplier => NON_NEGATIVE_DOMAIN,
        FieldSlot::TargetSoc
        | FieldSlot::MinSoc
        | FieldSlot::MaxSoc
        | FieldSlot::Fraction
        | FieldSlot::OnFraction
        | FieldSlot::TargetRh
        | FieldSlot::MinRh
        | FieldSlot::MaxRh
        | FieldSlot::Connected
        | FieldSlot::Enabled
        | FieldSlot::SolarOnlyCharging
        | FieldSlot::OpenFraction => UNIT_INTERVAL_DOMAIN,
        FieldSlot::Deadband
        | FieldSlot::Release
        | FieldSlot::Mode
        | FieldSlot::Level
        | FieldSlot::DurationPresent => {
            unreachable!("slot {slot:?} has a dynamic or discrete bound domain")
        }
    }
}

/// The canonical field name a slot error names.
fn slot_name(slot: FieldSlot) -> &'static str {
    match slot {
        FieldSlot::HeatingSetpoint => "heating_setpoint_c",
        FieldSlot::CoolingSetpoint => "cooling_setpoint_c",
        FieldSlot::Deadband => "deadband_c",
        FieldSlot::ActivePower => "active_power_w",
        FieldSlot::ReactivePower => "reactive_power_var",
        FieldSlot::MaxPower => "max_power_w",
        FieldSlot::RampRate => "ramp_rate_w_per_s",
        FieldSlot::TargetSoc => "target_soc",
        FieldSlot::MinSoc => "min_soc",
        FieldSlot::MaxSoc => "max_soc",
        FieldSlot::Fraction => "fraction",
        FieldSlot::OnFraction => "on_fraction",
        FieldSlot::PeriodS => "period_s",
        FieldSlot::TargetRh => "target_rh",
        FieldSlot::MinRh => "min_rh",
        FieldSlot::MaxRh => "max_rh",
        FieldSlot::Connected => "connected",
        FieldSlot::Enabled => "enabled",
        FieldSlot::SolarOnlyCharging => "solar_only_charging",
        FieldSlot::ReactiveVar => "var",
        FieldSlot::Release => "release",
        FieldSlot::Mode => "mode",
        FieldSlot::Level => "level",
        FieldSlot::Duration => "duration_s",
        FieldSlot::DurationPresent => "duration_s_present",
        FieldSlot::Multiplier => MULTIPLIER_FIELD,
        FieldSlot::OccupancyMultiplier => OCCUPANCY_MULTIPLIER_FIELD,
        FieldSlot::OpenFraction => OPEN_FRACTION_FIELD,
    }
}

/// Validate a discrete column's custom bounds: within the kind's canonical
/// outer range and containing at least one valid integer code.
fn validate_discrete_bounds(
    discrete: DiscreteKind,
    equipment: &str,
    field: &str,
    low: f64,
    high: f64,
) -> Result<(), ActionPlanError> {
    let outside = || ActionPlanError::BoundsOutsideDomain {
        equipment: equipment.to_string(),
        field: field.to_string(),
        low,
        high,
        domain: discrete.domain_description(),
    };
    let (outer_low, outer_high) = discrete.outer_range();
    if low < outer_low || high > outer_high {
        return Err(outside());
    }
    let first = low.ceil();
    let last = high.floor();
    if first > last {
        return Err(outside());
    }
    let mut code = first;
    while code <= last {
        if discrete.accepts(code) {
            return Ok(());
        }
        code += 1.0;
    }
    Err(outside())
}

/// Validate a `@natural_ventilation` column's declared bounds: ordinary
/// `[lo, hi]` inside `[0, 1]`, or a release-enabled `lo == -1.0` with
/// `0.0 <= hi <= 1.0`.
fn validate_natural_ventilation_bounds(
    equipment: &str,
    field: &str,
    low: f64,
    high: f64,
) -> Result<(), ActionPlanError> {
    let valid = if low == NAT_VENT_RELEASE {
        (0.0..=1.0).contains(&high)
    } else {
        (0.0..=1.0).contains(&low) && (0.0..=1.0).contains(&high)
    };
    if valid {
        Ok(())
    } else {
        Err(ActionPlanError::BoundsOutsideDomain {
            equipment: equipment.to_string(),
            field: field.to_string(),
            low,
            high,
            domain: "[-1, 1] with -1.0 release, or [0, 1]",
        })
    }
}

/// Validates a prepared operable-window override against the same `[0, 1]`
/// finite rule the dwelling setter enforces.
fn validate_natural_ventilation_override(value: Option<f64>) -> Result<(), String> {
    match value {
        None => Ok(()),
        Some(fraction) if fraction.is_finite() && (0.0..=1.0).contains(&fraction) => Ok(()),
        Some(fraction) => Err(format!(
            "natural_ventilation_open_fraction_override must be finite and in [0, 1], got {fraction}"
        )),
    }
}

/// The faults an [`ActionPlan`] can report, at compile time or when
/// preparing a row.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ActionPlanError {
    /// The bounds slice length does not match the layout length.
    BoundsLength { bounds: usize, layout: usize },
    /// A declared bounds pair is not finite.
    BoundsNotFinite {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
    },
    /// A declared bounds pair has `low > high`.
    BoundsLowAboveHigh {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
    },
    /// A normalized field appears more than once on one equipment.
    DuplicateFields { unique: usize, total: usize },
    /// Two aliases of one canonical field slot appear for one equipment.
    DuplicateSlotAlias {
        equipment: String,
        first: String,
        second: String,
        canonical: &'static str,
    },
    /// An equipment in the layout has no signal-type mapping.
    NoSignalType { equipment: String },
    /// A layout field names a removed action key.
    RemovedKey { field: String, replacement: String },
    /// A signal-type name is outside the supported vocabulary.
    UnsupportedSignalType { signal_type: String },
    /// A layout names a field its signal kind does not accept.
    UnknownField {
        equipment: String,
        field: String,
        signal_type: String,
    },
    /// A signal requires a field the layout does not carry.
    MissingField {
        equipment: String,
        signal_type: String,
        field: String,
    },
    /// A `ThermalSetpoint` carries a deadband but names no setpoint.
    DeadbandWithoutSetpoint,
    /// A `DemandResponse` carries `duration_s_present` without `duration_s`.
    DurationPresentWithoutDuration { equipment: String },
    /// A `@`-prefixed target is outside the reserved vocabulary.
    UnknownReservedTarget { target: String },
    /// A reserved target was paired with a signal type other than its own.
    ReservedTargetSignalType {
        target: String,
        expected: &'static str,
        got: &'static str,
    },
    /// A dwelling-only signal type was paired with a concrete equipment name.
    SignalTypeRequiresReservedTarget {
        equipment: String,
        signal_type: &'static str,
    },
    /// A column's declared bounds take an endpoint outside the field's
    /// canonical domain, or contain no valid discrete code.
    BoundsOutsideDomain {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
        domain: &'static str,
    },
    /// A field set names no signal kind that inference can build.
    UnsupportedActionFields { fields: Vec<String> },
    /// A standalone discrete action is not an exact integer.
    DiscreteActionFractional { field: String, value: f64 },
    /// A standalone discrete action is outside its canonical code range.
    DiscreteActionOutOfRange {
        field: String,
        value: f64,
        low: f64,
        high: f64,
    },
    /// A standalone field value or built signal failed numeric validation.
    InvalidSignal { message: String },
    /// The raw action row width does not match the plan.
    RowLength { expected: usize, got: usize },
    /// A raw action value is not finite.
    NonFiniteAction {
        index: usize,
        equipment: String,
        field: String,
        value: f64,
    },
    /// A discrete action value is not an exact integer.
    FractionalDiscrete {
        index: usize,
        equipment: String,
        field: String,
        value: f64,
    },
    /// A discrete action value is outside its declared bounds.
    DiscreteOutOfRange {
        index: usize,
        equipment: String,
        field: String,
        value: f64,
        low: f64,
        high: f64,
    },
    /// A discrete action value is integral but not a valid code.
    DiscreteNotConvertible {
        index: usize,
        equipment: String,
        field: String,
        value: f64,
        allowed: &'static str,
    },
    /// A `@natural_ventilation` value is negative and is not the exact
    /// release sentinel on a release-enabled column.
    NegativeNaturalVentilation {
        index: usize,
        equipment: String,
        field: String,
        value: f64,
        release_enabled: bool,
    },
}

impl fmt::Display for ActionPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BoundsLength { bounds, layout } => write!(
                f,
                "action_bounds length ({bounds}) must match action_layout length ({layout})"
            ),
            Self::BoundsNotFinite {
                equipment,
                field,
                low,
                high,
            } => {
                if equipment.is_empty() {
                    write!(
                        f,
                        "action_bounds for {field} are ({low}, {high}): not finite"
                    )
                } else {
                    write!(
                        f,
                        "action_bounds for {equipment}.{field} are ({low}, {high}): not finite"
                    )
                }
            }
            Self::BoundsLowAboveHigh {
                equipment,
                field,
                low,
                high,
            } => {
                if equipment.is_empty() {
                    write!(
                        f,
                        "action_bounds for {field} are ({low}, {high}): low above high"
                    )
                } else {
                    write!(
                        f,
                        "action_bounds for {equipment}.{field} are ({low}, {high}): low above high"
                    )
                }
            }
            Self::DuplicateFields { unique, total } => write!(
                f,
                "duplicate action layout entries: {unique} unique fields for {total} total dimensions"
            ),
            Self::DuplicateSlotAlias {
                equipment,
                first,
                second,
                canonical,
            } => write!(
                f,
                "duplicate alias for {equipment}.{canonical}: both {first:?} and {second:?} \
                 resolve to the same field"
            ),
            Self::NoSignalType { equipment } => {
                write!(f, "no signal type mapping for equipment {equipment:?}")
            }
            Self::RemovedKey { field, replacement } => {
                write!(f, "action key '{field}' was removed: {replacement}")
            }
            Self::UnsupportedSignalType { signal_type } => {
                write!(f, "unsupported signal type: {signal_type:?}")
            }
            Self::UnknownField {
                equipment,
                field,
                signal_type,
            } => {
                if equipment.is_empty() {
                    write!(f, "unsupported {signal_type} field {field:?}")
                } else {
                    write!(
                        f,
                        "unsupported {signal_type} field {field:?} for equipment {equipment:?}"
                    )
                }
            }
            Self::MissingField {
                equipment,
                signal_type,
                field,
            } => {
                if equipment.is_empty() {
                    write!(f, "{signal_type} requires a {field:?} field")
                } else {
                    write!(
                        f,
                        "{signal_type} for equipment {equipment:?} requires a {field:?} field"
                    )
                }
            }
            Self::DeadbandWithoutSetpoint => write!(
                f,
                "ThermalSetpoint carries deadband_c but names no setpoint: the deadband \
                 applies only with a named setpoint, and the release form (no setpoint \
                 named) carries no deadband"
            ),
            Self::DurationPresentWithoutDuration { equipment } => write!(
                f,
                "DemandResponse for equipment {equipment:?} carries duration_s_present \
                 without a duration_s field"
            ),
            Self::UnknownReservedTarget { target } => write!(
                f,
                "unknown reserved target {target:?}: supported targets are \
                 \"@plug_loads\", \"@appliances\", \"@water_heaters\", \"@occupancy\", \
                 and \"@natural_ventilation\""
            ),
            Self::ReservedTargetSignalType {
                target,
                expected,
                got,
            } => write!(
                f,
                "reserved target {target:?} requires signal type {expected:?}, got {got:?}"
            ),
            Self::SignalTypeRequiresReservedTarget {
                equipment,
                signal_type,
            } => write!(
                f,
                "signal type {signal_type:?} applies only to its reserved @-target, not \
                 to equipment {equipment:?}"
            ),
            Self::BoundsOutsideDomain {
                equipment,
                field,
                low,
                high,
                domain,
            } => {
                if equipment.is_empty() {
                    write!(
                        f,
                        "action_bounds for {field} are ({low}, {high}): \
                         outside the allowed domain {domain}"
                    )
                } else {
                    write!(
                        f,
                        "action_bounds for {equipment}.{field} are ({low}, {high}): \
                         outside the allowed domain {domain}"
                    )
                }
            }
            Self::UnsupportedActionFields { fields } => {
                write!(f, "unsupported action field set: {fields:?}")
            }
            Self::DiscreteActionFractional { field, value } => {
                write!(f, "{field} action must be an exact integer, got {value}")
            }
            Self::DiscreteActionOutOfRange {
                field,
                value,
                low,
                high,
            } => write!(f, "{field} action {value} is outside [{low}, {high}]"),
            Self::InvalidSignal { message } => write!(f, "{message}"),
            Self::RowLength { expected, got } => write!(
                f,
                "action row length ({got}) must match the plan's {expected} columns"
            ),
            Self::NonFiniteAction {
                index,
                equipment,
                field,
                value,
            } => write!(
                f,
                "action value at index {index} for {equipment}.{field} is not finite: {value}"
            ),
            Self::FractionalDiscrete {
                index,
                equipment,
                field,
                value,
            } => write!(
                f,
                "discrete action value at index {index} for {equipment}.{field} must be an \
                 exact integer, got {value}"
            ),
            Self::DiscreteOutOfRange {
                index,
                equipment,
                field,
                value,
                low,
                high,
            } => write!(
                f,
                "discrete action value at index {index} for {equipment}.{field} is outside \
                 its declared bounds ({low}, {high}): {value}"
            ),
            Self::DiscreteNotConvertible {
                index,
                equipment,
                field,
                value,
                allowed,
            } => write!(
                f,
                "discrete action value at index {index} for {equipment}.{field} is not a \
                 valid {allowed} code: {value}"
            ),
            Self::NegativeNaturalVentilation {
                index,
                equipment,
                field,
                value,
                release_enabled,
            } => {
                if *release_enabled {
                    write!(
                        f,
                        "natural ventilation value at index {index} for {equipment}.{field} is \
                         negative ({value}): the only accepted negative value is \
                         {NAT_VENT_RELEASE} (release)"
                    )
                } else {
                    write!(
                        f,
                        "natural ventilation value at index {index} for {equipment}.{field} is \
                         negative ({value}): expected a finite value in [0, 1]"
                    )
                }
            }
        }
    }
}

impl std::error::Error for ActionPlanError {}

/// The faults a per-dwelling action row reports when it is validated against
/// a dwelling ([`ActionPlan::validate_row`]) or applied to one
/// ([`ActionPlan::apply_row`]).
#[derive(Debug)]
#[non_exhaustive]
pub enum ActionRowError {
    /// The row itself was refused: a wrong width, a non-finite value, or a
    /// fractional or out-of-vocabulary discrete code.
    Plan(ActionPlanError),
    /// A `deadband_c` column targets an equipment that takes no thermostat
    /// band in this dwelling.
    DeadbandWithoutThermostat { equipment: String, field: String },
    /// A `deadband_c` column's declared bounds fall outside the band range of
    /// its target's thermostat in this dwelling.
    DeadbandOutsideBand {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
        band: (f64, f64),
    },
    /// The dwelling refused the row: an equipment missing or refusing its
    /// signal at queue time, or the run's health policy ending the run on the
    /// row's clamp count.
    Dwelling { source: HaresError },
}

impl fmt::Display for ActionRowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(err) => write!(f, "{err}"),
            Self::DeadbandWithoutThermostat { equipment, field } => write!(
                f,
                "equipment {equipment:?} has no thermostat band for a {field:?} action"
            ),
            Self::DeadbandOutsideBand {
                equipment,
                field,
                low,
                high,
                band,
            } => write!(
                f,
                "action_bounds for {equipment}.{field} are ({low}, {high}), outside the \
                 ({}, {}) band range of its thermostat in this dwelling; bounds belong to \
                 the plan, so every dwelling's unit must hold them",
                band.0, band.1
            ),
            Self::Dwelling { source } => write!(f, "{source}"),
        }
    }
}

impl std::error::Error for ActionRowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Plan(err) => Some(err),
            Self::Dwelling { source } => Some(source),
            Self::DeadbandWithoutThermostat { .. } | Self::DeadbandOutsideBand { .. } => None,
        }
    }
}

/// One finite `(low, high)` pair with `low <= high` per layout column, so
/// clipping to it is defined.
fn validate_action_bounds(
    action_layout: &[(String, String)],
    action_bounds: &[(f64, f64)],
) -> Result<(), ActionPlanError> {
    if action_bounds.len() != action_layout.len() {
        return Err(ActionPlanError::BoundsLength {
            bounds: action_bounds.len(),
            layout: action_layout.len(),
        });
    }
    for ((equipment, field), &(low, high)) in action_layout.iter().zip(action_bounds) {
        validate_bounds_pair(equipment, field, low, high)?;
    }
    Ok(())
}

/// One `(low, high)` bounds pair: finite endpoints with `low <= high`.
fn validate_bounds_pair(
    equipment: &str,
    field: &str,
    low: f64,
    high: f64,
) -> Result<(), ActionPlanError> {
    if !low.is_finite() || !high.is_finite() {
        return Err(ActionPlanError::BoundsNotFinite {
            equipment: equipment.to_string(),
            field: field.to_string(),
            low,
            high,
        });
    }
    if low > high {
        return Err(ActionPlanError::BoundsLowAboveHigh {
            equipment: equipment.to_string(),
            field: field.to_string(),
            low,
            high,
        });
    }
    Ok(())
}

/// Assert a built signal carries no NaN or infinite value. The prepared row
/// is finite by construction; this is the invariant check on the signal
/// that preparation produced. Variants the plan never builds carry no
/// action-fed float and fall through.
fn assert_no_nan_inf_in_signal(signal: &ControlSignal) {
    let check = |name: &str, v: f64| {
        assert!(
            v.is_finite(),
            "{name} must be finite in {signal:?}, got {v}"
        );
    };
    let check_opt = |name: &str, v: Option<f64>| {
        if let Some(value) = v {
            check(name, value);
        }
    };
    match signal {
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c,
            cooling_setpoint_c,
            deadband_c,
        } => {
            check_opt("heating_setpoint_c", *heating_setpoint_c);
            check_opt("cooling_setpoint_c", *cooling_setpoint_c);
            check_opt("deadband_c", *deadband_c);
        }
        ControlSignal::HumiditySetpoint {
            target_rh,
            min_rh,
            max_rh,
        } => {
            check("target_rh", *target_rh);
            check_opt("min_rh", *min_rh);
            check_opt("max_rh", *max_rh);
        }
        ControlSignal::PowerSetpoint {
            active_power_w,
            reactive_power_var,
            min_soc,
            max_soc,
        } => {
            check("active_power_w", *active_power_w);
            check_opt("reactive_power_var", *reactive_power_var);
            check_opt("min_soc", *min_soc);
            check_opt("max_soc", *max_soc);
        }
        ControlSignal::PowerLimit {
            max_power_w,
            ramp_rate_w_per_s,
        } => {
            check("max_power_w", *max_power_w);
            check_opt("ramp_rate_w_per_s", *ramp_rate_w_per_s);
        }
        ControlSignal::SOCTarget {
            target_soc,
            min_soc,
            max_soc,
        } => {
            check("target_soc", *target_soc);
            check_opt("min_soc", *min_soc);
            check_opt("max_soc", *max_soc);
        }
        ControlSignal::DutyCycle { on_fraction, .. } => {
            check("on_fraction", *on_fraction);
        }
        ControlSignal::LoadFraction { fraction } => {
            check("fraction", *fraction);
        }
        ControlSignal::ReactiveSetpoint { var } => {
            check("var", *var);
        }
        ControlSignal::DemandResponse { duration_s, .. } => {
            check_opt("duration_s", *duration_s);
        }
        ControlSignal::UsageMultiplier { multiplier } => {
            check("multiplier", *multiplier);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(equipment, field)| (equipment.to_string(), field.to_string()))
            .collect()
    }

    fn signal_types(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(equipment, kind)| (equipment.to_string(), kind.to_string()))
            .collect()
    }

    fn compile_one(
        kind: &str,
        fields: &[&str],
        bounds: &[(f64, f64)],
    ) -> Result<ActionPlan, ActionPlanError> {
        let layout = layout(
            &fields
                .iter()
                .map(|field| ("EQ", *field))
                .collect::<Vec<_>>(),
        );
        ActionPlan::compile(&layout, &signal_types(&[("EQ", kind)]), bounds)
    }

    /// Compile one equipment's layout with all-broad bounds, prepare `raw`,
    /// and build its single signal.
    fn build_one(kind: &str, fields: &[&str], raw: &[f64]) -> Result<ControlSignal, String> {
        let bounds: Vec<(f64, f64)> = fields
            .iter()
            .map(|field| {
                if field.eq_ignore_ascii_case("deadband_c") {
                    (0.1, 10.0)
                } else {
                    action_field_bounds(field)
                }
            })
            .collect();
        let plan = compile_one(kind, fields, &bounds).map_err(|err| err.to_string())?;
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(raw, &mut prepared)
            .map_err(|err| err.to_string())?;
        let mut built = None;
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            built = Some(signal);
            Ok(())
        })?;
        Ok(built.expect("one equipment builds one signal"))
    }

    #[test]
    fn every_signal_kind_builds_its_variant() {
        assert_eq!(
            build_one(
                "ThermalSetpoint",
                &["heating_setpoint_c", "cooling_setpoint_c", "deadband_c"],
                &[21.0, 24.0, 1.0]
            )
            .unwrap(),
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: Some(24.0),
                deadband_c: Some(1.0),
            }
        );
        assert_eq!(
            build_one(
                "PowerSetpoint",
                &["active_power_w", "reactive_power_var"],
                &[3500.0, -200.0]
            )
            .unwrap(),
            ControlSignal::PowerSetpoint {
                active_power_w: 3500.0,
                reactive_power_var: Some(-200.0),
                min_soc: None,
                max_soc: None,
            }
        );
        assert_eq!(
            build_one(
                "PowerLimit",
                &["max_power_w", "ramp_rate_w_per_s"],
                &[5000.0, 100.0]
            )
            .unwrap(),
            ControlSignal::PowerLimit {
                max_power_w: 5000.0,
                ramp_rate_w_per_s: Some(100.0),
            }
        );
        assert_eq!(
            build_one(
                "SOCTarget",
                &["target_soc", "min_soc", "max_soc"],
                &[0.7, 0.2, 0.9]
            )
            .unwrap(),
            ControlSignal::SOCTarget {
                target_soc: 0.7,
                min_soc: Some(0.2),
                max_soc: Some(0.9),
            }
        );
        assert_eq!(
            build_one("LoadFraction", &["fraction"], &[0.8]).unwrap(),
            ControlSignal::LoadFraction { fraction: 0.8 }
        );
        assert_eq!(
            build_one("DutyCycle", &["on_fraction", "period_s"], &[0.5, 900.0]).unwrap(),
            ControlSignal::DutyCycle {
                on_fraction: 0.5,
                period_s: Some(900.0),
                component: None,
            }
        );
        assert_eq!(
            build_one(
                "HumiditySetpoint",
                &["target_rh", "min_rh", "max_rh"],
                &[0.45, 0.3, 0.6]
            )
            .unwrap(),
            ControlSignal::HumiditySetpoint {
                target_rh: 0.45,
                min_rh: Some(0.3),
                max_rh: Some(0.6),
            }
        );
        assert_eq!(
            build_one("GridConnect", &["connected"], &[0.5]).unwrap(),
            ControlSignal::GridConnect { connected: true }
        );
        assert_eq!(
            build_one("GridConnect", &["connected"], &[0.3]).unwrap(),
            ControlSignal::GridConnect { connected: false }
        );
        assert_eq!(
            build_one(
                "SelfConsumption",
                &["enabled", "solar_only_charging"],
                &[0.9, 0.1]
            )
            .unwrap(),
            ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: false,
            }
        );
        assert_eq!(
            build_one("ReactiveSetpoint", &["var"], &[-1200.0]).unwrap(),
            ControlSignal::ReactiveSetpoint { var: -1200.0 }
        );
    }

    /// A `PowerSetpoint` window rides its optional SOC columns.
    #[test]
    fn power_setpoint_carries_its_soc_window() {
        assert_eq!(
            build_one(
                "PowerSetpoint",
                &["active_power_w", "min_soc", "max_soc"],
                &[2500.0, 0.2, 0.9]
            )
            .unwrap(),
            ControlSignal::PowerSetpoint {
                active_power_w: 2500.0,
                reactive_power_var: None,
                min_soc: Some(0.2),
                max_soc: Some(0.9),
            }
        );
    }

    /// Every `OperatingMode` code round-trips through the plan, and
    /// `-1` builds the release form.
    #[test]
    fn every_mode_code_round_trips_and_release_is_negative_one() {
        let bounds = vec![(-1.0, 12.0)];
        let plan = compile_one("ModeOverride", &["mode"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        for code in 0u8..=12 {
            plan.prepare_row(&[f64::from(code)], &mut prepared)
                .expect("a valid mode code prepares");
            plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
                assert_eq!(
                    signal,
                    ControlSignal::ModeOverride {
                        mode: OperatingMode::try_from(code).unwrap(),
                    },
                    "mode code {code}"
                );
                Ok(())
            })
            .unwrap();
        }
        plan.prepare_row(&[MODE_RELEASE], &mut prepared)
            .expect("the release code prepares");
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(signal, ControlSignal::ModeOverrideRelease);
            Ok(())
        })
        .unwrap();
    }

    /// Every `DRLevel` code round-trips through the plan.
    #[test]
    fn every_demand_response_level_round_trips() {
        let bounds = vec![(0.0, 4.0)];
        let plan = compile_one("DemandResponse", &["level"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        for code in 0u8..=4 {
            plan.prepare_row(&[f64::from(code)], &mut prepared)
                .expect("a valid level prepares");
            plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
                assert_eq!(
                    signal,
                    ControlSignal::DemandResponse {
                        level: DRLevel::try_from(code).unwrap(),
                        duration_s: None,
                    },
                    "level code {code}"
                );
                Ok(())
            })
            .unwrap();
        }
    }

    /// `duration_s_present` selects the duration: `0` names an absent
    /// duration, `1` the declared column's value.
    #[test]
    fn duration_s_present_gates_the_duration() {
        let bounds = vec![(0.0, 4.0), (0.0, 1.0e6), (0.0, 1.0)];
        let plan = compile_one(
            "DemandResponse",
            &["level", "duration_s", "duration_s_present"],
            &bounds,
        )
        .unwrap();
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[2.0, 3600.0, 1.0], &mut prepared)
            .unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(
                signal,
                ControlSignal::DemandResponse {
                    level: DRLevel::High,
                    duration_s: Some(3600.0),
                }
            );
            Ok(())
        })
        .unwrap();
        plan.prepare_row(&[2.0, 3600.0, 0.0], &mut prepared)
            .unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(
                signal,
                ControlSignal::DemandResponse {
                    level: DRLevel::High,
                    duration_s: None,
                }
            );
            Ok(())
        })
        .unwrap();
    }

    /// A declared duration with no presence column is authoritative.
    #[test]
    fn a_duration_without_a_presence_column_is_always_present() {
        let bounds = vec![(0.0, 4.0), (0.0, 1.0e6)];
        let plan = compile_one("DemandResponse", &["level", "duration_s"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[1.0, 600.0], &mut prepared).unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(
                signal,
                ControlSignal::DemandResponse {
                    level: DRLevel::Moderate,
                    duration_s: Some(600.0),
                }
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn duration_present_without_a_duration_is_refused() {
        let bounds = vec![(0.0, 4.0), (0.0, 1.0)];
        let err =
            compile_one("DemandResponse", &["level", "duration_s_present"], &bounds).unwrap_err();
        assert!(
            err.to_string()
                .contains("duration_s_present without a duration_s"),
            "{err}"
        );
    }

    #[test]
    fn a_reactive_setpoint_accepts_its_var_alias() {
        assert_eq!(
            build_one("ReactiveSetpoint", &["reactive_power_var"], &[-1200.0]).unwrap(),
            ControlSignal::ReactiveSetpoint { var: -1200.0 }
        );
    }

    /// The optional `release` column switches one compiled signal between a
    /// commanded var setpoint and the release form: `0` commands the row's
    /// `var`, `1` drops a latched override and carries no value.
    #[test]
    fn a_release_column_switches_between_the_setpoint_and_the_release() {
        let bounds = vec![(-1.0e6, 1.0e6), (0.0, 1.0)];
        let plan = compile_one("ReactiveSetpoint", &["var", "release"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();

        plan.prepare_row(&[250.0, 0.0], &mut prepared).unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(signal, ControlSignal::ReactiveSetpoint { var: 250.0 });
            Ok(())
        })
        .unwrap();

        plan.prepare_row(&[-250.0, 1.0], &mut prepared).unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(signal, ControlSignal::ReactiveModeRelease);
            Ok(())
        })
        .unwrap();
    }

    /// A release row is still a full row: the `var` column is validated
    /// even when the release flag is set, so a non-finite value cannot ride
    /// a release past the boundary.
    #[test]
    fn a_release_row_still_validates_its_var_column() {
        let bounds = vec![(-1.0e6, 1.0e6), (0.0, 1.0)];
        let plan = compile_one("ReactiveSetpoint", &["var", "release"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        let err = plan
            .prepare_row(&[f64::NAN, 1.0], &mut prepared)
            .unwrap_err();
        assert!(err.to_string().contains("is not finite"), "{err}");
        assert!(err.to_string().contains("EQ.var"), "{err}");
    }

    /// The `release` column is discrete: a fractional or out-of-vocabulary
    /// value is refused rather than clamped, and a non-finite one is refused
    /// like any other non-finite action value.
    #[test]
    fn a_release_column_is_never_clamped() {
        let plan = compile_one(
            "ReactiveSetpoint",
            &["var", "release"],
            &[(-1.0e6, 1.0e6), (0.0, 1.0)],
        )
        .unwrap();
        let mut prepared = PreparedActionRow::new();
        let err = plan.prepare_row(&[250.0, 0.5], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("must be an exact integer"),
            "{err}"
        );
        let err = plan.prepare_row(&[250.0, 2.0], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );
        let err = plan
            .prepare_row(&[250.0, f64::NAN], &mut prepared)
            .unwrap_err();
        assert!(err.to_string().contains("is not finite"), "{err}");
    }

    /// A `ReactiveSetpoint` layout cannot express a row without a `var`
    /// column, so the requirement is refused at compile rather than at the
    /// first row that is not a release.
    #[test]
    fn a_reactive_setpoint_requires_its_var_column() {
        let err = compile_one("ReactiveSetpoint", &["release"], &[(0.0, 1.0)]).unwrap_err();
        assert!(
            err.to_string().contains("requires a \"var\" field"),
            "{err}"
        );
    }

    #[test]
    fn a_reactive_setpoint_rejects_an_unknown_field() {
        let err = compile_one(
            "ReactiveSetpoint",
            &["var", "active_power_w"],
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported ReactiveSetpoint field"),
            "{err}"
        );
    }

    #[test]
    fn a_mode_override_rejects_unknown_fields_and_requires_its_mode() {
        // `mode` is the only accepted field, so another field is an unknown
        // field, and a direct build with no fields names the missing mode.
        let err = compile_one("ModeOverride", &["duration_s"], &[(0.0, 1.0e6)]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "duration_s"),
            "{err:?}"
        );
        let err = build_control_signal("ModeOverride", &[]).unwrap_err();
        assert!(
            err.to_string().contains("requires a \"mode\" field"),
            "{err}"
        );
    }

    #[test]
    fn a_demand_response_requires_its_level_column() {
        let err = compile_one("DemandResponse", &["duration_s"], &[(0.0, 1.0e6)]).unwrap_err();
        assert!(
            err.to_string().contains("requires a \"level\" field"),
            "{err}"
        );
    }

    /// Discrete fields are never clamped: a fractional or out-of-bounds
    /// value is refused, not silently narrowed.
    #[test]
    fn discrete_fields_are_never_clamped() {
        let bounds = vec![(-1.0, 12.0)];
        let plan = compile_one("ModeOverride", &["mode"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        let err = plan.prepare_row(&[3.5], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("must be an exact integer"),
            "{err}"
        );
        let err = plan.prepare_row(&[13.0], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );
        let err = plan.prepare_row(&[-2.0], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );
    }

    /// A discrete value integral but outside the canonical vocabulary is
    /// refused even when the caller declares wider bounds.
    /// Custom discrete bounds cannot extend past the canonical code domain
    /// and must contain at least one valid integer code.
    #[test]
    fn discrete_custom_bounds_are_held_to_the_canonical_code_domain() {
        let compile_mode = |bounds: (f64, f64)| compile_one("ModeOverride", &["mode"], &[bounds]);
        for rejected in [
            (-10.0, 20.0),
            (-1.0, 13.0),
            (-2.0, 5.0),
            (0.2, 0.8),
            (0.5, 0.5),
        ] {
            let err = compile_mode(rejected).expect_err("out-of-domain mode bounds fail closed");
            assert!(
                matches!(err, ActionPlanError::BoundsOutsideDomain { .. }),
                "{rejected:?}: {err:?}"
            );
            assert!(err.to_string().contains("[-1, 12]"), "{rejected:?}: {err}");
        }
        // Bounds inside the outer range that contain a valid integer code
        // are accepted.
        compile_mode((-1.0, 12.0)).expect("canonical mode bounds compile");
        compile_mode((0.5, 1.5)).expect("bounds containing code 1 compile");

        let err = compile_one("DemandResponse", &["level"], &[(-1.0, 5.0)])
            .expect_err("out-of-domain level bounds fail closed");
        assert!(matches!(err, ActionPlanError::BoundsOutsideDomain { .. }));
        assert!(err.to_string().contains("[0, 4]"), "{err}");

        let err = compile_one(
            "ReactiveSetpoint",
            &["var", "release"],
            &[(-1.0e6, 1.0e6), (0.5, 0.5)],
        )
        .expect_err("release bounds with no valid code fail closed");
        assert!(matches!(err, ActionPlanError::BoundsOutsideDomain { .. }));
        assert!(err.to_string().contains("{0, 1}"), "{err}");
    }

    /// Every discrete kind is validated the same way: a fractional value is
    /// refused and an out-of-bounds value is refused, never clamped.
    #[test]
    fn every_discrete_kind_rejects_fractional_and_out_of_bounds_values() {
        let mut prepared = PreparedActionRow::new();
        let level = compile_one("DemandResponse", &["level"], &[(0.0, 4.0)]).unwrap();
        let err = level.prepare_row(&[2.5], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("must be an exact integer"),
            "{err}"
        );
        let err = level.prepare_row(&[5.0], &mut prepared).unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );

        let present = compile_one(
            "DemandResponse",
            &["level", "duration_s", "duration_s_present"],
            &[(0.0, 4.0), (0.0, 1.0e6), (0.0, 1.0)],
        )
        .unwrap();
        let err = present
            .prepare_row(&[2.0, 600.0, 0.5], &mut prepared)
            .unwrap_err();
        assert!(
            err.to_string().contains("must be an exact integer"),
            "{err}"
        );
        let err = present
            .prepare_row(&[2.0, 600.0, 2.0], &mut prepared)
            .unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );

        let release = compile_one(
            "ReactiveSetpoint",
            &["var", "release"],
            &[(-1.0e6, 1.0e6), (0.0, 1.0)],
        )
        .unwrap();
        let err = release
            .prepare_row(&[250.0, 0.5], &mut prepared)
            .unwrap_err();
        assert!(
            err.to_string().contains("must be an exact integer"),
            "{err}"
        );
        let err = release
            .prepare_row(&[250.0, 2.0], &mut prepared)
            .unwrap_err();
        assert!(
            err.to_string().contains("outside its declared bounds"),
            "{err}"
        );

        // Caller-declared bounds cannot widen the `{0, 1}` vocabulary:
        // the compiler refuses them before any row is prepared.
        let err = compile_one(
            "ReactiveSetpoint",
            &["var", "release"],
            &[(-1.0e6, 1.0e6), (-10.0, 20.0)],
        )
        .expect_err("out-of-domain release bounds fail closed");
        assert!(
            matches!(err, ActionPlanError::BoundsOutsideDomain { .. }),
            "{err:?}"
        );
    }

    /// The prepared row clamps continuous columns and copies discrete ones
    /// unchanged, so the discrete value is never narrowed.
    #[test]
    fn prepare_row_clamps_continuous_and_copies_discrete() {
        let continuous = compile_one("ThermalSetpoint", &["heat_c"], &[(-50.0, 80.0)]).unwrap();
        let mut prepared = PreparedActionRow::new();
        assert_eq!(continuous.prepare_row(&[100.0], &mut prepared).unwrap(), 1);
        assert_eq!(prepared.values(), [80.0]);
        assert_eq!(continuous.prepare_row(&[21.0], &mut prepared).unwrap(), 0);

        let discrete = compile_one("ModeOverride", &["mode"], &[(-1.0, 12.0)]).unwrap();
        assert_eq!(discrete.prepare_row(&[12.0], &mut prepared).unwrap(), 0);
        assert_eq!(prepared.values(), [12.0], "a discrete value is not clamped");
        assert_eq!(discrete.prepare_row(&[-1.0], &mut prepared).unwrap(), 0);
        assert_eq!(prepared.values(), [-1.0]);
    }

    /// The reserved `release` column is only valid on `ReactiveSetpoint` and
    /// is rejected fail-closed on every other signal type.
    #[test]
    fn reserved_release_column_is_rejected_outside_reactive_setpoint() {
        for (signal_type, fields, bounds) in [
            (
                "PowerSetpoint",
                &["active_power_w", "release"][..],
                &[(-5000.0, 5000.0), (0.0, 1.0)][..],
            ),
            (
                "PowerSetpoint",
                &["active_power_w", "reactive_power_var", "release"][..],
                &[(-5000.0, 5000.0), (-5000.0, 5000.0), (0.0, 1.0)][..],
            ),
            (
                "ThermalSetpoint",
                &["heat_c", "release"][..],
                &[(15.0, 25.0), (0.0, 1.0)][..],
            ),
            (
                "ModeOverride",
                &["mode", "release"][..],
                &[(-1.0, 12.0), (0.0, 1.0)][..],
            ),
        ] {
            let err = compile_one(signal_type, fields, bounds)
                .expect_err("reserved release column outside ReactiveSetpoint must fail closed");
            assert!(
                matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "release"),
                "{signal_type}: expected UnknownField for release, got {err:?}"
            );
        }
    }

    #[test]
    fn a_row_of_the_wrong_width_is_refused() {
        let plan = compile_one("LoadFraction", &["fraction"], &[(0.0, 1.0)]).unwrap();
        let mut prepared = PreparedActionRow::new();
        let err = plan.prepare_row(&[], &mut prepared).unwrap_err();
        assert!(err.to_string().contains("action row length"), "{err}");
    }

    /// Optional fields absent from a complete layout take their typed
    /// defaults, and aliases resolve to the same canonical slot.
    #[test]
    fn absent_optional_fields_take_their_defaults() {
        assert_eq!(
            build_one("LoadFraction", &["load_fraction"], &[0.25]).unwrap(),
            ControlSignal::LoadFraction { fraction: 0.25 }
        );
        assert_eq!(
            build_one("SOCTarget", &["soc"], &[0.5]).unwrap(),
            ControlSignal::SOCTarget {
                target_soc: 0.5,
                min_soc: None,
                max_soc: None,
            }
        );
        assert_eq!(
            build_one("SelfConsumption", &["enabled"], &[1.0]).unwrap(),
            ControlSignal::SelfConsumption {
                enabled: true,
                solar_only_charging: false,
            }
        );
        assert_eq!(
            build_one("PowerSetpoint", &["active_power_w"], &[10.0]).unwrap(),
            ControlSignal::PowerSetpoint {
                active_power_w: 10.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            }
        );
    }

    /// A missing required field and an unknown field both fail closed
    /// instead of silently defaulting or being ignored.
    #[test]
    fn required_fields_reject_missing_and_unknown_fields() {
        let err =
            compile_one("PowerSetpoint", &["reactive_power_var"], &[(-1.0e6, 1.0e6)]).unwrap_err();
        assert!(
            matches!(
                err,
                ActionPlanError::MissingField { ref field, .. } if field == "active_power_w"
            ),
            "{err:?}"
        );
        let err = compile_one("SelfConsumption", &["ignored"], &[(0.0, 1.0)]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "ignored"),
            "{err:?}"
        );
        // `reactive_power_var` alone never synthesizes a PowerSetpoint; the
        // inference names ReactiveSetpoint, and `active_power_w` plus `var`
        // fails closed on the unknown `var` field.
        assert_eq!(
            infer_signal_type(&["reactive_power_var".to_string()]).unwrap(),
            "ReactiveSetpoint"
        );
        let err =
            infer_signal_type(&["active_power_w".to_string(), "var".to_string()]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "var"),
            "{err:?}"
        );
    }

    /// Two aliases of one canonical slot fail closed at compile; a single
    /// alias resolves case-insensitively.
    #[test]
    fn duplicate_aliases_are_refused_and_single_aliases_resolve() {
        for (fields, first, second) in [
            (&["setpoint_c", "heat_c"][..], "setpoint_c", "heat_c"),
            (
                &["heating_setpoint_c", "setpoint_c"][..],
                "heating_setpoint_c",
                "setpoint_c",
            ),
        ] {
            let plan_layout = layout(
                &fields
                    .iter()
                    .map(|field| ("EQ", *field))
                    .collect::<Vec<_>>(),
            );
            let bounds = vec![(-50.0, 80.0); fields.len()];
            let err = ActionPlan::compile(
                &plan_layout,
                &signal_types(&[("EQ", "ThermalSetpoint")]),
                &bounds,
            )
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ActionPlanError::DuplicateSlotAlias {
                        equipment: ref eq,
                        first: ref f,
                        second: ref sec,
                        canonical,
                    } if eq == "EQ"
                        && f == first
                        && sec == second
                        && canonical == "heating_setpoint_c"
                ),
                "{fields:?}: {err:?}"
            );
        }

        assert_eq!(
            build_one("ThermalSetpoint", &["Setpoint_C"], &[22.0]).unwrap(),
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(22.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            "the setpoint_c alias is case-insensitive"
        );
    }

    /// A case-variant duplicate field is refused, where the legacy HashMap
    /// builder silently kept one at nondeterministic order.
    #[test]
    fn a_case_variant_duplicate_field_is_refused() {
        let layout = layout(&[("EQ", "heat_c"), ("EQ", "HEAT_C")]);
        let err = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("duplicate action layout entries"),
            "{err}"
        );
    }

    #[test]
    fn an_exact_duplicate_field_is_refused() {
        let layout = layout(&[("EQ", "heat_c"), ("EQ", "heat_c")]);
        let err = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("duplicate action layout entries"),
            "{err}"
        );
    }

    /// The same field name on two equipment is not a duplicate.
    #[test]
    fn the_same_field_on_two_equipment_is_allowed() {
        let layout = layout(&[("A", "active_power_w"), ("B", "active_power_w")]);
        let plan = ActionPlan::compile(
            &layout,
            &signal_types(&[("A", "PowerSetpoint"), ("B", "PowerSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .expect("distinct equipment is not a duplicate");
        assert_eq!(plan.n_columns(), 2);
    }

    #[test]
    fn a_removed_action_key_names_its_replacement() {
        let layout = layout(&[("EQ", "active_power_kw")]);
        let err = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "PowerSetpoint")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("PowerSetpoint.active_power_w"),
            "{err}"
        );
    }

    #[test]
    fn an_unknown_signal_type_is_refused() {
        let layout = layout(&[("EQ", "fraction")]);
        let err = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "UnknownSignal")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("unsupported signal type"), "{err}");
    }

    #[test]
    fn a_missing_signal_type_mapping_is_refused() {
        let layout = layout(&[("EQ", "fraction")]);
        let err = ActionPlan::compile(&layout, &HashMap::new(), &[(-1.0e6, 1.0e6)]).unwrap_err();
        assert!(err.to_string().contains("no signal type mapping"), "{err}");
    }

    #[test]
    fn a_deadband_without_a_setpoint_is_refused() {
        let layout = layout(&[("EQ", "deadband_c")]);
        let err = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("names no setpoint"), "{err}");
    }

    #[test]
    fn a_deadband_with_a_setpoint_compiles() {
        let layout = layout(&[("EQ", "deadband_c"), ("EQ", "heat_c")]);
        ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(0.1, 10.0), (-50.0, 80.0)],
        )
        .expect("a named setpoint carries the deadband");
    }

    #[test]
    fn a_bad_bounds_pair_is_an_error_not_a_panic() {
        let layout = layout(&[("EQ", "heat_c"), ("EQ", "cool_c")]);
        for (pair, reason) in [
            ((30.0, 10.0), "low above high"),
            ((f64::NAN, 80.0), "not finite"),
            ((-50.0, f64::INFINITY), "not finite"),
        ] {
            let err = ActionPlan::compile(
                &layout,
                &signal_types(&[("EQ", "ThermalSetpoint")]),
                &[(-50.0, 80.0), pair],
            )
            .unwrap_err();
            assert!(err.to_string().contains("EQ.cool_c"), "{err}");
            assert!(err.to_string().contains(reason), "{pair:?}: {err}");
        }
    }

    #[test]
    fn a_bounds_length_mismatch_is_refused() {
        let layout = layout(&[("EQ", "heat_c")]);
        let err = ActionPlan::compile(&layout, &signal_types(&[("EQ", "ThermalSetpoint")]), &[])
            .unwrap_err();
        assert!(err.to_string().contains("action_bounds length"), "{err}");
    }

    /// The deadband columns the plan exposes are exactly the `deadband_c`
    /// ones, whatever their casing.
    #[test]
    fn deadband_columns_are_the_deadband_fields() {
        let layout = layout(&[("EQ", "Deadband_C"), ("EQ", "heat_c")]);
        let plan = ActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(0.1, 10.0), (-50.0, 80.0)],
        )
        .unwrap();
        let deadbands: Vec<&str> = plan
            .deadband_columns()
            .map(|column| column.field.as_str())
            .collect();
        assert_eq!(deadbands, ["Deadband_C"]);
    }

    /// Signals are built in sorted-equipment order, matching Python's
    /// `sorted(action_values)`.
    #[test]
    fn signals_are_built_in_sorted_equipment_order() {
        let layout = layout(&[("Zeta", "fraction"), ("Alpha", "fraction")]);
        let plan = ActionPlan::compile(
            &layout,
            &signal_types(&[("Zeta", "LoadFraction"), ("Alpha", "LoadFraction")]),
            &[(0.0, 1.0), (0.0, 1.0)],
        )
        .unwrap();
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[1.0, 2.0], &mut prepared).unwrap();
        let mut names = Vec::new();
        plan.try_for_each_signal(&prepared, |equipment, _| -> Result<(), String> {
            names.push(equipment.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, ["Alpha", "Zeta"]);
    }

    /// The scratch row is reused across calls: a second prepare reuses the
    /// same allocation.
    #[test]
    fn a_scratch_row_is_reusable_across_prepares() {
        let plan = compile_one(
            "ThermalSetpoint",
            &["heat_c", "cool_c"],
            &[(-50.0, 80.0), (0.0, 60.0)],
        )
        .unwrap();
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[21.0, 24.0], &mut prepared).unwrap();
        assert_eq!(prepared.values(), [21.0, 24.0]);
        plan.prepare_row(&[19.0, 26.0], &mut prepared).unwrap();
        assert_eq!(prepared.values(), [19.0, 26.0]);
    }

    /// The dwelling whose one `Furnace` carries the thermostat the row
    /// checks resolve against: a minimal synthetic home with no weather or
    /// schedule file and the warm-up disabled, so the fixture is cheap.
    /// `max_clamped_actions` is the run's health-policy limit on clamped
    /// actions.
    fn furnace_dwelling(max_clamped_actions: Option<u64>) -> Dwelling {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("furnace.toml");
        let limit = max_clamped_actions.map_or_else(String::new, |limit| {
            format!("\n[simulation.health_policy]\nmax_clamped_actions = {limit}\n")
        });
        let toml = format!(
            r#"building_id = 2003

[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 3600
duration = 86400
output_chunk_size = 1000
master_seed = 42
warmup = "disabled"
{limit}
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "Furnace"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[weather]
outdoor_temp_c = 10.0
dew_point_c = 5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 1.0
"#
        );
        std::fs::write(&path, toml).expect("write the synthetic TOML");
        Dwelling::from_toml_config_with_reports(&path, Some(Vec::new()))
            .expect("the synthetic dwelling builds")
    }

    /// The synthetic home's single equipment: the HVAC unit the row's
    /// setpoint and deadband columns resolve against.
    const FURNACE: &str = "Electric Furnace";

    /// Adds one real plug load so reserved-group tests exercise the same
    /// expansion and capability path as a dwelling assembled from inputs.
    fn add_plug_load(dwelling: &mut Dwelling, name: &str) {
        use hares_equipment::scheduled_load::ScheduledLoad;
        use hares_equipment::{Equipment, EquipmentConfig};

        let config = EquipmentConfig::raw(
            name.to_string(),
            "ScheduledLoad".to_string(),
            HashMap::from([
                ("power_schedule_source".to_string(), "constant".into()),
                ("power_constant_w".to_string(), 100.0.into()),
                ("sensible_gain_fraction".to_string(), 0.0.into()),
                ("zone_id".to_string(), 1.0.into()),
            ]),
        );
        let mut load = ScheduledLoad::new(config.clone(), hares_types::EndUse::PLUG_LOADS, "MELs");
        load.init(&config, dwelling.latest_env())
            .expect("the plug load initializes");
        dwelling
            .add_equipment(Box::new(load))
            .expect("the plug load joins the dwelling");
    }

    /// One equipment's plan, on the synthetic home's furnace.
    fn furnace_plan(kind: &str, fields: &[&str], bounds: &[(f64, f64)]) -> ActionPlan {
        let plan_layout = layout(
            &fields
                .iter()
                .map(|field| (FURNACE, *field))
                .collect::<Vec<_>>(),
        );
        ActionPlan::compile(&plan_layout, &signal_types(&[(FURNACE, kind)]), bounds)
            .expect("the plan compiles whatever a dwelling carries")
    }

    /// The furnace's thermostat setpoint column, with the declared bounds.
    fn furnace_setpoint_plan(bounds: (f64, f64)) -> ActionPlan {
        furnace_plan("ThermalSetpoint", &["heating_setpoint_c"], &[bounds])
    }

    #[test]
    fn validate_row_accepts_a_valid_row_and_counts_its_clamps() {
        let dwelling = furnace_dwelling(None);
        let plan = furnace_setpoint_plan((15.0, 22.0));
        let mut prepared = PreparedActionRow::new();

        assert_eq!(
            plan.validate_row(&dwelling, &[21.0], &mut prepared)
                .expect("an in-band setpoint validates"),
            0,
            "an in-band value clamps nothing"
        );
        assert_eq!(prepared.values(), [21.0]);

        assert_eq!(
            plan.validate_row(&dwelling, &[30.0], &mut prepared)
                .expect("an out-of-band setpoint clamps into the band"),
            1,
            "a continuous value outside its bounds counts as one clamp"
        );
        assert_eq!(
            prepared.values(),
            [22.0],
            "the prepared row carries the clamped value, which is what the queue-time check sees"
        );
    }

    #[test]
    fn validate_row_refuses_a_deadband_bounds_pair_outside_the_band() {
        let dwelling = furnace_dwelling(None);
        let (band_low, band_high) = dwelling
            .band_range_of(FURNACE)
            .expect("the furnace resolves")
            .expect("a furnace's thermostat holds a switching band");
        let plan = furnace_plan(
            "ThermalSetpoint",
            &["heating_setpoint_c", "deadband_c"],
            &[(-50.0, 80.0), (band_low - 1.0, band_high)],
        );
        let mut prepared = PreparedActionRow::new();

        let err = plan
            .validate_row(&dwelling, &[21.0, band_high], &mut prepared)
            .expect_err("bounds wider than the thermostat's band are refused");
        let ActionRowError::DeadbandOutsideBand {
            equipment, band, ..
        } = &err
        else {
            panic!("expected the band-range fault, got: {err:?}");
        };
        assert_eq!(equipment, FURNACE);
        assert_eq!(*band, (band_low, band_high));
        assert!(
            err.to_string().contains("band range of its thermostat"),
            "{err}"
        );

        let inside = furnace_plan(
            "ThermalSetpoint",
            &["heating_setpoint_c", "deadband_c"],
            &[(-50.0, 80.0), (band_low, band_high)],
        );
        inside
            .validate_row(&dwelling, &[21.0, band_high], &mut prepared)
            .expect("bounds inside the thermostat's band validate");
    }

    #[test]
    fn validate_row_refuses_non_finite_and_invalid_discrete_values() {
        let dwelling = furnace_dwelling(None);
        let mut prepared = PreparedActionRow::new();

        let continuous = furnace_setpoint_plan((15.0, 22.0));
        let err = continuous
            .validate_row(&dwelling, &[f64::NAN], &mut prepared)
            .expect_err("a non-finite value is refused");
        assert!(
            matches!(
                err,
                ActionRowError::Plan(ActionPlanError::NonFiniteAction { .. })
            ),
            "got: {err:?}"
        );

        let discrete = furnace_plan("ModeOverride", &["mode"], &[(-1.0, 12.0)]);
        for (raw, expected) in [
            (3.5, "must be an exact integer"),
            (13.0, "outside its declared bounds"),
        ] {
            let err = discrete
                .validate_row(&dwelling, &[raw], &mut prepared)
                .expect_err("an invalid discrete value is refused");
            assert!(matches!(err, ActionRowError::Plan(_)), "{raw}: got {err:?}");
            assert!(err.to_string().contains(expected), "{raw}: {err}");
        }
    }

    /// A row that names an equipment the dwelling does not carry fails
    /// closed at the queue-time check, rather than applying to nothing.
    #[test]
    fn validate_row_refuses_a_missing_equipment() {
        let dwelling = furnace_dwelling(None);
        let layout = layout(&[("NoSuchFurnace", "heating_setpoint_c")]);
        let plan = ActionPlan::compile(
            &layout,
            &signal_types(&[("NoSuchFurnace", "ThermalSetpoint")]),
            &[(15.0, 22.0)],
        )
        .expect("the plan compiles whatever the dwelling carries");
        let mut prepared = PreparedActionRow::new();

        let err = plan
            .validate_row(&dwelling, &[21.0], &mut prepared)
            .expect_err("the dwelling carries no such equipment");
        assert!(
            matches!(
                &err,
                ActionRowError::Dwelling {
                    source: HaresError::Equipment(_)
                }
            ),
            "got: {err:?}"
        );
        assert!(err.to_string().contains("not found"), "{err}");
    }

    /// Applying a validated row lands its clamp count on the run's health
    /// counters, and a count that crosses the run's limit ends the run with
    /// the policy's own error rather than being swallowed.
    #[test]
    fn apply_row_records_the_clamp_count_and_its_limit_ends_the_run() {
        let plan = furnace_setpoint_plan((15.0, 22.0));
        let mut prepared = PreparedActionRow::new();

        let mut dwelling = furnace_dwelling(None);
        let clamped = plan
            .validate_row(&dwelling, &[30.0], &mut prepared)
            .expect("the clamped row validates");
        assert_eq!(clamped, 1);
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the validated row applies");
        assert_eq!(
            dwelling.health().clamped_actions,
            1,
            "the row's clamp count lands on the run's health counters"
        );

        let mut limited = furnace_dwelling(Some(0));
        let clamped = plan
            .validate_row(&limited, &[30.0], &mut prepared)
            .expect("the clamp count is a row fact, not a policy fact");
        let err = plan
            .apply_row(&mut limited, &prepared, clamped)
            .expect_err("the run ends when the row's clamp count crosses its limit");
        assert!(
            matches!(
                &err,
                ActionRowError::Dwelling {
                    source: HaresError::HealthPolicyViolation { .. }
                }
            ),
            "got: {err:?}"
        );
        assert!(
            err.to_string().contains("exceeds the limit 0"),
            "the policy's own error travels with the row's failure: {err}"
        );
    }

    /// Compiles a layout over the five reserved targets with the canonical
    /// signal types and the caller's bounds.
    fn reserved_five_column_plan(bounds: &[(f64, f64)]) -> Result<ActionPlan, ActionPlanError> {
        ActionPlan::compile(
            &layout(&[
                ("@plug_loads", "multiplier"),
                ("@appliances", "multiplier"),
                ("@water_heaters", "multiplier"),
                ("@occupancy", "occupancy_multiplier"),
                ("@natural_ventilation", "open_fraction"),
            ]),
            &signal_types(&[
                ("@plug_loads", "UsageMultiplier"),
                ("@appliances", "UsageMultiplier"),
                ("@water_heaters", "UsageMultiplier"),
                ("@occupancy", "OccupancyMultiplier"),
                ("@natural_ventilation", "NaturalVentilationOpenFraction"),
            ]),
            bounds,
        )
    }

    #[test]
    fn reserved_targets_compile_and_apply_dwelling_setters() {
        let plan = reserved_five_column_plan(&[
            (0.0, 3.0),
            (0.0, 3.0),
            (0.0, 3.0),
            (0.0, 4.0),
            (-1.0, 1.0),
        ])
        .expect("the five reserved targets compile");
        assert_eq!(plan.n_columns(), 5);

        let mut dwelling = furnace_dwelling(None);
        dwelling
            .set_occupancy_multiplier(0.5)
            .expect("the initial occupancy multiplier sets");
        dwelling
            .set_natural_ventilation_open_fraction_override(Some(0.4))
            .expect("the initial override sets");

        let mut prepared = PreparedActionRow::new();
        let clamped = plan
            .validate_row(
                &dwelling,
                &[2.0, 1.5, 0.25, 3.0, NAT_VENT_RELEASE],
                &mut prepared,
            )
            .expect("the reserved row validates against a dwelling");
        assert_eq!(clamped, 0);
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the reserved row applies");
        assert_eq!(dwelling.occupancy_multiplier(), 3.0);
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            None,
            "the exact release sentinel clears the override"
        );

        let clamped = plan
            .validate_row(&dwelling, &[2.0, 1.5, 0.25, 1.25, 0.8], &mut prepared)
            .expect("a nonnegative override validates");
        assert_eq!(clamped, 0);
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the nonnegative override applies");
        assert_eq!(dwelling.occupancy_multiplier(), 1.25);
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            Some(0.8)
        );
    }

    #[test]
    fn reserved_targets_reject_unknown_and_mismatched_vocabulary() {
        let unknown_layout = layout(&[("@bogus", "multiplier")]);
        let err = ActionPlan::compile(
            &unknown_layout,
            &signal_types(&[("@bogus", "UsageMultiplier")]),
            &[(0.0, 1.0)],
        )
        .expect_err("an unknown @ target fails closed");
        assert!(err.to_string().contains("unknown reserved target"), "{err}");
        assert!(err.to_string().contains("@plug_loads"), "{err}");

        let occupancy_layout = layout(&[("@occupancy", "multiplier")]);
        let err = ActionPlan::compile(
            &occupancy_layout,
            &signal_types(&[("@occupancy", "UsageMultiplier")]),
            &[(0.0, 1.0)],
        )
        .expect_err("a reserved target refuses another signal type");
        assert!(
            err.to_string()
                .contains("reserved target \"@occupancy\" requires signal type"),
            "{err}"
        );
        assert!(err.to_string().contains("OccupancyMultiplier"), "{err}");

        let concrete_layout = layout(&[("EQ", "occupancy_multiplier")]);
        let err = ActionPlan::compile(
            &concrete_layout,
            &signal_types(&[("EQ", "OccupancyMultiplier")]),
            &[(0.0, 1.0)],
        )
        .expect_err("a dwelling-only signal type refuses concrete equipment");
        assert!(
            err.to_string()
                .contains("applies only to its reserved @-target"),
            "{err}"
        );

        let bad_field_layout = layout(&[("@plug_loads", "not_a_field")]);
        let err = ActionPlan::compile(
            &bad_field_layout,
            &signal_types(&[("@plug_loads", "UsageMultiplier")]),
            &[(0.0, 1.0)],
        )
        .expect_err("an unknown field on a reserved target is refused");
        assert!(
            err.to_string()
                .contains("unsupported UsageMultiplier field"),
            "{err}"
        );
    }

    #[test]
    fn natural_ventilation_bounds_enforce_release_range() {
        let compile_nv = |bounds: (f64, f64)| {
            ActionPlan::compile(
                &layout(&[("@natural_ventilation", "open_fraction")]),
                &signal_types(&[("@natural_ventilation", "NaturalVentilationOpenFraction")]),
                &[bounds],
            )
        };
        for accepted in [
            (0.0, 1.0),
            (0.0, 0.5),
            (0.25, 0.75),
            (-1.0, 1.0),
            (-1.0, 0.0),
        ] {
            compile_nv(accepted).expect("the bounds are accepted");
        }
        for rejected in [
            (-0.5, 1.0),
            (-2.0, 1.0),
            (-1.0, 1.1),
            (-1.0, -0.5),
            (0.0, 1.1),
            (0.6, 0.4),
        ] {
            let err = compile_nv(rejected).expect_err("the bounds are refused");
            assert!(
                err.to_string().contains("@natural_ventilation")
                    || err.to_string().contains("low above high"),
                "{rejected:?}: {err}"
            );
        }
        let err = compile_nv((-0.5, 1.0)).expect_err("a negative non-release floor fails");
        assert!(err.to_string().contains("natural_ventilation"), "{err}");
    }

    #[test]
    fn natural_ventilation_release_decodes_before_clamping_and_rejects_other_negatives() {
        let plan = ActionPlan::compile(
            &layout(&[("@natural_ventilation", "open_fraction")]),
            &signal_types(&[("@natural_ventilation", "NaturalVentilationOpenFraction")]),
            &[(-1.0, 1.0)],
        )
        .expect("the release-enabled plan compiles");
        let ordinary = ActionPlan::compile(
            &layout(&[("@natural_ventilation", "open_fraction")]),
            &signal_types(&[("@natural_ventilation", "NaturalVentilationOpenFraction")]),
            &[(0.0, 1.0)],
        )
        .expect("the ordinary plan compiles");
        let mut dwelling = furnace_dwelling(None);
        dwelling
            .set_natural_ventilation_open_fraction_override(Some(0.4))
            .expect("the initial override sets");
        let mut prepared = PreparedActionRow::new();

        let clamped = plan
            .validate_row(&dwelling, &[NAT_VENT_RELEASE], &mut prepared)
            .expect("the release sentinel validates");
        assert_eq!(clamped, 0, "the release sentinel is not a clamp");
        assert_eq!(prepared.values(), [NAT_VENT_RELEASE]);
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the release applies");
        assert_eq!(dwelling.natural_ventilation_open_fraction_override(), None);

        for invalid in [-0.5, -2.0, -1.000_000_1] {
            let err = plan
                .validate_row(&dwelling, &[invalid], &mut prepared)
                .expect_err("a negative not equal to the release sentinel fails closed");
            assert!(
                matches!(
                    &err,
                    ActionRowError::Plan(ActionPlanError::NegativeNaturalVentilation {
                        release_enabled: true,
                        ..
                    })
                ),
                "{invalid}: got {err:?}"
            );
            assert!(err.to_string().contains("-1"), "{invalid}: {err}");
        }
        let err = ordinary
            .validate_row(&dwelling, &[NAT_VENT_RELEASE], &mut prepared)
            .expect_err("an ordinary column refuses release and every negative");
        assert!(
            matches!(
                &err,
                ActionRowError::Plan(ActionPlanError::NegativeNaturalVentilation {
                    release_enabled: false,
                    ..
                })
            ),
            "{err:?}"
        );

        let clamped = plan
            .validate_row(&dwelling, &[1.5], &mut prepared)
            .expect("an above-range fraction clamps");
        assert_eq!(clamped, 1);
        assert_eq!(prepared.values(), [1.0]);
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the clamped override applies");
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            Some(1.0)
        );

        let clamped = plan
            .validate_row(&dwelling, &[-0.0], &mut prepared)
            .expect("negative zero is a nonnegative fraction");
        assert_eq!(clamped, 0);
        assert_eq!(prepared.values()[0].to_bits(), 0.0_f64.to_bits());
        plan.apply_row(&mut dwelling, &prepared, clamped)
            .expect("the canonical zero applies");
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            Some(0.0)
        );
    }

    #[test]
    fn multiplier_bounds_must_be_nonnegative_and_rows_clamp_and_build() {
        for (target, signal_type, field) in [
            ("@plug_loads", "UsageMultiplier", "multiplier"),
            ("@appliances", "UsageMultiplier", "multiplier"),
            ("@water_heaters", "UsageMultiplier", "multiplier"),
            ("@occupancy", "OccupancyMultiplier", "occupancy_multiplier"),
        ] {
            let err = ActionPlan::compile(
                &layout(&[(target, field)]),
                &signal_types(&[(target, signal_type)]),
                &[(-0.1, 2.0)],
            )
            .expect_err("a negative multiplier bound fails at compile time");
            assert!(err.to_string().contains("non-negative"), "{target}: {err}");
        }

        let named = ActionPlan::compile(
            &layout(&[("EQ", "multiplier")]),
            &signal_types(&[("EQ", "UsageMultiplier")]),
            &[(0.0, 3.0)],
        )
        .expect("a named usage-multiplier plan compiles");
        let mut prepared = PreparedActionRow::new();
        assert_eq!(named.prepare_row(&[5.0], &mut prepared).unwrap(), 1);
        assert_eq!(prepared.values(), [3.0]);
        named
            .try_for_each_signal(&prepared, |equipment, signal| -> Result<(), ()> {
                assert_eq!(equipment.as_ref(), "EQ");
                assert_eq!(signal, ControlSignal::UsageMultiplier { multiplier: 3.0 });
                Ok(())
            })
            .unwrap();

        let occupancy = ActionPlan::compile(
            &layout(&[("@occupancy", "occupancy_multiplier")]),
            &signal_types(&[("@occupancy", "OccupancyMultiplier")]),
            &[(0.0, 2.0)],
        )
        .expect("the occupancy plan compiles");
        let mut dwelling = furnace_dwelling(None);
        let clamped = occupancy
            .validate_row(&dwelling, &[7.5], &mut prepared)
            .expect("the occupancy row clamps and validates");
        assert_eq!(clamped, 1);
        occupancy
            .apply_row(&mut dwelling, &prepared, clamped)
            .expect("the clamped occupancy applies");
        assert_eq!(dwelling.occupancy_multiplier(), 2.0);
    }

    #[test]
    fn apply_row_with_dispatches_equipment_and_applies_dwelling_targets() {
        let plan = ActionPlan::compile(
            &layout(&[
                (FURNACE, "heating_setpoint_c"),
                ("@plug_loads", "multiplier"),
                ("@occupancy", "occupancy_multiplier"),
                ("@natural_ventilation", "open_fraction"),
            ]),
            &signal_types(&[
                (FURNACE, "ThermalSetpoint"),
                ("@plug_loads", "UsageMultiplier"),
                ("@occupancy", "OccupancyMultiplier"),
                ("@natural_ventilation", "NaturalVentilationOpenFraction"),
            ]),
            &[(15.0, 22.0), (0.0, 3.0), (0.0, 3.0), (-1.0, 1.0)],
        )
        .expect("the mixed concrete and reserved plan compiles");
        let mut dwelling = furnace_dwelling(None);
        add_plug_load(&mut dwelling, "Zulu Plug");
        add_plug_load(&mut dwelling, "Alpha Plug");
        let mut prepared = PreparedActionRow::new();
        let mut checked: Vec<(String, ControlSignal)> = Vec::new();
        let clamped = plan
            .validate_row_with_check(
                &dwelling,
                &[21.0, 1.25, 1.5, 0.75],
                &mut prepared,
                |equipment, signal| {
                    checked.push((equipment.to_string(), signal.clone()));
                    Ok(())
                },
            )
            .expect("the mixed row validates");
        assert_eq!(clamped, 0);
        assert_eq!(
            checked
                .iter()
                .map(|(equipment, _)| equipment.as_str())
                .collect::<Vec<_>>(),
            ["Alpha Plug", "Zulu Plug", FURNACE],
            "the custom check receives sorted group members before the concrete target"
        );

        let mut dispatched: Vec<(String, ControlSignal)> = Vec::new();
        plan.apply_row_with(
            &mut dwelling,
            &prepared,
            clamped,
            |_dwelling, equipment, signal| {
                dispatched.push((equipment.to_string(), signal));
                Ok(())
            },
        )
        .expect("the mixed row applies through the caller's closure");
        assert_eq!(
            dispatched, checked,
            "validation and apply dispatch the same expanded signals in the same order"
        );
        assert_eq!(
            dispatched[0].1,
            ControlSignal::UsageMultiplier { multiplier: 1.25 }
        );
        assert_eq!(
            dispatched[2].1,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(21.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            }
        );
        assert_eq!(
            dwelling.occupancy_multiplier(),
            1.5,
            "the dwelling setter applies alongside the closure"
        );
        assert_eq!(
            dwelling.natural_ventilation_open_fraction_override(),
            Some(0.75)
        );
    }

    #[test]
    fn action_target_cache_refreshes_across_distinct_dwellings_with_equal_roster_epoch() {
        let plan = ActionPlan::compile(
            &layout(&[("@plug_loads", "multiplier")]),
            &signal_types(&[("@plug_loads", "UsageMultiplier")]),
            &[(0.0, 5.0)],
        )
        .expect("reserved plug-load plan compiles");

        let mut dwelling_a = furnace_dwelling(None);
        add_plug_load(&mut dwelling_a, "HomeA Plug");

        let mut dwelling_b = furnace_dwelling(None);
        add_plug_load(&mut dwelling_b, "HomeB Plug");

        assert_eq!(
            dwelling_a.roster_epoch(),
            dwelling_b.roster_epoch(),
            "both dwellings underwent the same number of roster mutations"
        );
        assert_ne!(
            dwelling_a.dwelling_id(),
            dwelling_b.dwelling_id(),
            "distinct dwelling instances must carry distinct identities"
        );

        let mut cache = ActionTargetCache::default();
        let mut prepared = PreparedActionRow::new();

        // Warm the cache on dwelling A.
        let mut checked_a = Vec::new();
        let clamped_a = plan
            .validate_row_with_check_cached(
                &dwelling_a,
                &[1.5],
                &mut prepared,
                &mut cache,
                |equipment, signal| {
                    checked_a.push((equipment.to_string(), signal.clone()));
                    dwelling_a.check_control(equipment, signal)
                },
            )
            .expect("dwelling A row validates");
        assert_eq!(
            checked_a
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["HomeA Plug"]
        );
        plan.apply_row_cached(&mut dwelling_a, &prepared, clamped_a, &mut cache)
            .expect("dwelling A row applies");

        // Reuse the exact same cache (without calling invalidate()) on
        // dwelling B, which has an equal roster_epoch but a different roster.
        let mut checked_b = Vec::new();
        let clamped_b = plan
            .validate_row_with_check_cached(
                &dwelling_b,
                &[2.25],
                &mut prepared,
                &mut cache,
                |equipment, signal| {
                    checked_b.push((equipment.to_string(), signal.clone()));
                    dwelling_b.check_control(equipment, signal)
                },
            )
            .expect("dwelling B row validates against B's own roster, not stale A names");
        assert_eq!(
            checked_b
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["HomeB Plug"]
        );
        let mut applied_b = Vec::new();
        plan.apply_row_with_cached(
            &mut dwelling_b,
            &prepared,
            clamped_b,
            &mut cache,
            |inner, equipment, signal| {
                applied_b.push((equipment.to_string(), signal.clone()));
                inner.apply_control_validated_arc(Arc::clone(equipment), signal, None)
            },
        )
        .expect("dwelling B row applies to B's own roster");
        assert_eq!(applied_b, checked_b);
        assert_eq!(
            applied_b[0].1,
            ControlSignal::UsageMultiplier { multiplier: 2.25 }
        );
    }

    #[test]
    #[should_panic(expected = "only dispatches concrete equipment")]
    fn concrete_signal_iteration_rejects_reserved_targets() {
        let plan = reserved_five_column_plan(&[
            (0.0, 3.0),
            (0.0, 3.0),
            (0.0, 3.0),
            (0.0, 3.0),
            (-1.0, 1.0),
        ])
        .expect("the reserved plan compiles");
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[1.0, 1.0, 1.0, 1.0, 0.5], &mut prepared)
            .expect("the row prepares");
        let _result = plan.try_for_each_signal(&prepared, |_, _| -> Result<(), ()> { Ok(()) });
    }

    #[test]
    fn action_plan_identity_is_unique_per_instance() {
        let first = furnace_setpoint_plan((15.0, 22.0));
        let second = furnace_setpoint_plan((15.0, 22.0));
        let cloned = first.clone();
        assert_ne!(first.action_plan_id(), second.action_plan_id());
        assert_ne!(first.action_plan_id(), cloned.action_plan_id());
        assert_eq!(first.action_plan_id(), first.action_plan_id());
    }
    /// One row of the 15-`SignalKind` schema table.
    struct SignalKindSchema {
        kind: &'static str,
        target: &'static str,
        required: &'static str,
        optional: &'static [&'static str],
        fields: &'static [&'static str],
        alias: Option<(&'static str, &'static str, &'static str)>,
        missing_field: &'static str,
        minimal_value: f64,
        minimal_signal: Option<ControlSignal>,
    }

    fn signal_kind_schema_cases() -> Vec<SignalKindSchema> {
        vec![
            SignalKindSchema {
                kind: "ThermalSetpoint",
                target: "EQ",
                required: "heating_setpoint_c",
                optional: &["cooling_setpoint_c", "deadband_c"],
                fields: &[
                    "heating_setpoint_c",
                    "heat_c",
                    "setpoint_c",
                    "cooling_setpoint_c",
                    "cool_c",
                    "deadband_c",
                ],
                alias: Some(("heating_setpoint_c", "heat_c", "heating_setpoint_c")),
                missing_field: "heating_setpoint_c or cooling_setpoint_c",
                minimal_value: 21.0,
                minimal_signal: Some(ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(21.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                }),
            },
            SignalKindSchema {
                kind: "PowerSetpoint",
                target: "EQ",
                required: "active_power_w",
                optional: &["reactive_power_var", "min_soc", "max_soc"],
                fields: &["active_power_w", "reactive_power_var", "min_soc", "max_soc"],
                alias: None,
                missing_field: "active_power_w",
                minimal_value: 100.0,
                minimal_signal: Some(ControlSignal::PowerSetpoint {
                    active_power_w: 100.0,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                }),
            },
            SignalKindSchema {
                kind: "ReactiveSetpoint",
                target: "EQ",
                required: "var",
                optional: &["release"],
                fields: &["var", "reactive_power_var", "release"],
                alias: Some(("var", "reactive_power_var", "var")),
                missing_field: "var",
                minimal_value: -250.0,
                minimal_signal: Some(ControlSignal::ReactiveSetpoint { var: -250.0 }),
            },
            SignalKindSchema {
                kind: "PowerLimit",
                target: "EQ",
                required: "max_power_w",
                optional: &["ramp_rate_w_per_s"],
                fields: &["max_power_w", "ramp_rate_w_per_s"],
                alias: None,
                missing_field: "max_power_w",
                minimal_value: 5000.0,
                minimal_signal: Some(ControlSignal::PowerLimit {
                    max_power_w: 5000.0,
                    ramp_rate_w_per_s: None,
                }),
            },
            SignalKindSchema {
                kind: "SOCTarget",
                target: "EQ",
                required: "target_soc",
                optional: &["min_soc", "max_soc"],
                fields: &["target_soc", "soc", "min_soc", "max_soc"],
                alias: Some(("target_soc", "soc", "target_soc")),
                missing_field: "target_soc",
                minimal_value: 0.5,
                minimal_signal: Some(ControlSignal::SOCTarget {
                    target_soc: 0.5,
                    min_soc: None,
                    max_soc: None,
                }),
            },
            SignalKindSchema {
                kind: "LoadFraction",
                target: "EQ",
                required: "fraction",
                optional: &[],
                fields: &["fraction", "load_fraction"],
                alias: Some(("fraction", "load_fraction", "fraction")),
                missing_field: "fraction",
                minimal_value: 0.5,
                minimal_signal: Some(ControlSignal::LoadFraction { fraction: 0.5 }),
            },
            SignalKindSchema {
                kind: "DutyCycle",
                target: "EQ",
                required: "on_fraction",
                optional: &["period_s"],
                fields: &["on_fraction", "duty_cycle", "period_s"],
                alias: Some(("on_fraction", "duty_cycle", "on_fraction")),
                missing_field: "on_fraction",
                minimal_value: 0.5,
                minimal_signal: Some(ControlSignal::DutyCycle {
                    on_fraction: 0.5,
                    period_s: None,
                    component: None,
                }),
            },
            SignalKindSchema {
                kind: "HumiditySetpoint",
                target: "EQ",
                required: "target_rh",
                optional: &["min_rh", "max_rh"],
                fields: &["target_rh", "min_rh", "max_rh"],
                alias: None,
                missing_field: "target_rh",
                minimal_value: 0.5,
                minimal_signal: Some(ControlSignal::HumiditySetpoint {
                    target_rh: 0.5,
                    min_rh: None,
                    max_rh: None,
                }),
            },
            SignalKindSchema {
                kind: "GridConnect",
                target: "EQ",
                required: "connected",
                optional: &[],
                fields: &["connected"],
                alias: None,
                missing_field: "connected",
                minimal_value: 1.0,
                minimal_signal: Some(ControlSignal::GridConnect { connected: true }),
            },
            SignalKindSchema {
                kind: "SelfConsumption",
                target: "EQ",
                required: "enabled",
                optional: &["solar_only_charging"],
                fields: &["enabled", "solar_only_charging"],
                alias: None,
                missing_field: "enabled",
                minimal_value: 1.0,
                minimal_signal: Some(ControlSignal::SelfConsumption {
                    enabled: true,
                    solar_only_charging: false,
                }),
            },
            SignalKindSchema {
                kind: "ModeOverride",
                target: "EQ",
                required: "mode",
                optional: &[],
                fields: &["mode"],
                alias: None,
                missing_field: "mode",
                minimal_value: 2.0,
                minimal_signal: Some(ControlSignal::ModeOverride {
                    mode: OperatingMode::Cooling,
                }),
            },
            SignalKindSchema {
                kind: "DemandResponse",
                target: "EQ",
                required: "level",
                optional: &["duration_s", "duration_s_present"],
                fields: &["level", "duration_s", "duration_s_present"],
                alias: None,
                missing_field: "level",
                minimal_value: 2.0,
                minimal_signal: Some(ControlSignal::DemandResponse {
                    level: DRLevel::High,
                    duration_s: None,
                }),
            },
            SignalKindSchema {
                kind: "UsageMultiplier",
                target: "EQ",
                required: "multiplier",
                optional: &[],
                fields: &["multiplier", "usage_multiplier"],
                alias: Some(("multiplier", "usage_multiplier", "multiplier")),
                missing_field: "multiplier",
                minimal_value: 2.0,
                minimal_signal: Some(ControlSignal::UsageMultiplier { multiplier: 2.0 }),
            },
            SignalKindSchema {
                kind: "OccupancyMultiplier",
                target: "@occupancy",
                required: "occupancy_multiplier",
                optional: &[],
                fields: &["occupancy_multiplier", "multiplier"],
                alias: Some(("occupancy_multiplier", "multiplier", "occupancy_multiplier")),
                missing_field: "occupancy_multiplier",
                minimal_value: 2.0,
                minimal_signal: None,
            },
            SignalKindSchema {
                kind: "NaturalVentilationOpenFraction",
                target: "@natural_ventilation",
                required: "open_fraction",
                optional: &[],
                fields: &["open_fraction", "natural_ventilation_open_fraction"],
                alias: Some((
                    "open_fraction",
                    "natural_ventilation_open_fraction",
                    "open_fraction",
                )),
                missing_field: "open_fraction",
                minimal_value: 0.5,
                minimal_signal: None,
            },
        ]
    }

    fn schema_field_bounds(field: &str) -> (f64, f64) {
        if field.eq_ignore_ascii_case("deadband_c") {
            (0.1, 10.0)
        } else {
            action_field_bounds(field)
        }
    }

    /// Every one of the fifteen signal kinds validates its required field,
    /// optional defaults, unknown fields, duplicate aliases, inference, and
    /// direct-build required-field diagnostics through the same schema rules.
    #[test]
    fn all_fifteen_signal_kinds_share_the_strict_schema() {
        let cases = signal_kind_schema_cases();
        assert_eq!(cases.len(), 15);

        for case in &cases {
            let minimal_layout = layout(&[(case.target, case.required)]);
            let types = signal_types(&[(case.target, case.kind)]);
            let bounds = [schema_field_bounds(case.required)];
            let plan = ActionPlan::compile(&minimal_layout, &types, &bounds)
                .unwrap_or_else(|err| panic!("{} minimal layout: {err}", case.kind));
            let mut prepared = PreparedActionRow::new();
            plan.prepare_row(&[case.minimal_value], &mut prepared)
                .unwrap_or_else(|err| panic!("{} minimal row: {err}", case.kind));
            if let Some(expected) = &case.minimal_signal {
                let mut built = None;
                plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
                    built = Some(signal);
                    Ok(())
                })
                .unwrap();
                assert_eq!(built.as_ref(), Some(expected), "{}", case.kind);
            } else if case.kind == "OccupancyMultiplier" {
                assert_eq!(
                    plan.signals[0].occupancy_multiplier(prepared.values()),
                    2.0,
                    "{}",
                    case.kind
                );
            } else {
                assert_eq!(
                    plan.signals[0].natural_ventilation_override(prepared.values()),
                    Some(0.5),
                    "{}",
                    case.kind
                );
            }

            // Every optional field is recognized and compiles alongside the
            // required field.
            let mut optional_fields = vec![case.required];
            optional_fields.extend(case.optional.iter().copied());
            let optional_layout = layout(
                &optional_fields
                    .iter()
                    .map(|field| (case.target, *field))
                    .collect::<Vec<_>>(),
            );
            let optional_bounds: Vec<(f64, f64)> = optional_fields
                .iter()
                .map(|f| schema_field_bounds(f))
                .collect();
            ActionPlan::compile(&optional_layout, &types, &optional_bounds)
                .unwrap_or_else(|err| panic!("{} optional fields: {err}", case.kind));

            // An unknown field fails closed uniformly across all kinds.
            let unknown_layout =
                layout(&[(case.target, case.required), (case.target, "mystery_field")]);
            let unknown_bounds = [schema_field_bounds(case.required), (0.0, 1.0)];
            let err = ActionPlan::compile(&unknown_layout, &types, &unknown_bounds)
                .expect_err("an unknown field must fail closed");
            assert!(
                matches!(
                    err,
                    ActionPlanError::UnknownField { ref field,.. } if field == "mystery_field"
                ),
                "{}: {err:?}",
                case.kind
            );

            // A case-variant duplicate of the required field is refused.
            let duplicate_layout =
                layout(&[(case.target, case.required), (case.target, case.required)]);
            let duplicate_bounds = [schema_field_bounds(case.required); 2];
            let err = ActionPlan::compile(&duplicate_layout, &types, &duplicate_bounds)
                .expect_err("a duplicate field must fail closed");
            assert!(
                matches!(err, ActionPlanError::DuplicateFields { .. }),
                "{}: {err:?}",
                case.kind
            );

            if let Some((first, second, canonical)) = case.alias {
                let alias_layout = layout(&[(case.target, first), (case.target, second)]);
                let alias_bounds = [schema_field_bounds(first), schema_field_bounds(second)];
                let err = ActionPlan::compile(&alias_layout, &types, &alias_bounds)
                    .expect_err("duplicate aliases must fail closed");
                match &err {
                    ActionPlanError::DuplicateSlotAlias {
                        equipment,
                        first: got_first,
                        second: got_second,
                        canonical: got_canonical,
                    } => {
                        assert_eq!(equipment, case.target);
                        assert_eq!(got_first, first);
                        assert_eq!(got_second, second);
                        assert_eq!(*got_canonical, canonical);
                    }
                    other => panic!("{}: expected DuplicateSlotAlias, got {other:?}", case.kind),
                }
            }

            // A direct build with no fields names the missing required field
            // for every kind, including the dwelling-only targets.
            let err = build_control_signal(case.kind, &[])
                .expect_err("an empty direct build must name the missing field");
            assert!(
                matches!(
                    err,
                    ActionPlanError::MissingField { ref field, .. } if field == case.missing_field
                ),
                "{}: {err:?}",
                case.kind
            );

            // Inference from the required field names the same kind.
            assert_eq!(
                infer_signal_type(&[case.required.to_string()]).unwrap(),
                case.kind,
                "{}",
                case.kind
            );
        }
    }

    /// Every schema field has exactly one explicit bounds entry, the table is
    /// alphabetically sorted, and every default endpoint lies inside the
    /// field's canonical numeric domain.
    #[test]
    fn every_schema_field_has_a_domain_valid_bounds_entry() {
        let entries = action_field_bounds_entries();
        assert!(
            entries.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "the bounds table must be alphabetically sorted and unique"
        );
        let table_fields: BTreeSet<&str> = entries.iter().map(|(field, _)| *field).collect();

        let mut schema_fields = BTreeSet::new();
        for case in signal_kind_schema_cases() {
            for field in case.fields {
                assert!(
                    !field.eq_ignore_ascii_case("deadband_c") || case.kind == "ThermalSetpoint"
                );
                if field.eq_ignore_ascii_case("deadband_c") {
                    continue;
                }
                schema_fields.insert(*field);
                let &(_, (low, high)) = entries
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(field))
                    .unwrap_or_else(|| panic!("{} has no explicit bounds entry", field));
                assert!(low.is_finite() && high.is_finite(), "{field}");
                let slot = slot_for(SignalKind::parse(case.kind).unwrap(), &field.to_lowercase())
                    .unwrap_or_else(|| panic!("{}.{field} has no slot", case.kind));
                if let Some(discrete) = DiscreteKind::for_slot(slot) {
                    let (outer_low, outer_high) = discrete.outer_range();
                    assert!(low >= outer_low && high <= outer_high, "{field}");
                    assert!(
                        validate_discrete_bounds(discrete, "EQ", field, low, high).is_ok(),
                        "{field}"
                    );
                } else {
                    let domain = slot_domain(slot);
                    assert!(
                        domain.contains(low) && domain.contains(high),
                        "{field}: ({low}, {high}) outside {}",
                        domain.description()
                    );
                }
            }
        }
        assert_eq!(schema_fields, table_fields);
    }

    #[test]
    fn custom_continuous_bounds_must_lie_within_the_numeric_domain() {
        for (kind, field, bounds, expected_domain) in [
            (
                "ThermalSetpoint",
                "heating_setpoint_c",
                (-50.0, 101.0),
                "[-50, 100]",
            ),
            ("ThermalSetpoint", "cool_c", (-50.0, 80.0), "[0, 60]"),
            ("PowerLimit", "max_power_w", (-1.0, 100.0), "non-negative"),
            ("SOCTarget", "target_soc", (0.0, 1.1), "[0, 1]"),
            ("UsageMultiplier", "multiplier", (-0.1, 2.0), "non-negative"),
        ] {
            let err = compile_one(kind, &[field], &[bounds])
                .expect_err("a continuous bound outside its domain must fail closed");
            match err {
                ActionPlanError::BoundsOutsideDomain {
                    field: ref got,
                    domain,
                    ..
                } => {
                    assert_eq!(got, field);
                    assert!(domain.contains(expected_domain), "{kind}.{field}: {domain}");
                    assert!(err.to_string().contains(expected_domain), "{err}");
                }
                other => panic!("{kind}.{field}: expected BoundsOutsideDomain, got {other:?}"),
            }
        }
        // The canonical endpoints themselves are accepted.
        compile_one("ThermalSetpoint", &["heat_c"], &[(-50.0, 100.0)]).unwrap();
        compile_one("ThermalSetpoint", &["cool_c"], &[(0.0, 60.0)]).unwrap();
    }

    #[test]
    fn natural_ventilation_bounds_report_the_domain_and_keep_release() {
        let compile_nv = |bounds: (f64, f64)| {
            ActionPlan::compile(
                &layout(&[("@natural_ventilation", "open_fraction")]),
                &signal_types(&[("@natural_ventilation", "NaturalVentilationOpenFraction")]),
                &[bounds],
            )
        };
        for accepted in [(-1.0, 1.0), (-1.0, 0.0), (0.0, 1.0)] {
            compile_nv(accepted).expect("the release-enabled or ordinary bounds compile");
        }
        for rejected in [(-0.5, 1.0), (-1.0, 1.1), (-2.0, 1.0), (0.0, 1.1)] {
            let err = compile_nv(rejected).expect_err("invalid natural-ventilation bounds");
            assert!(
                matches!(err, ActionPlanError::BoundsOutsideDomain { .. }),
                "{rejected:?}: {err:?}"
            );
            assert!(err.to_string().contains("@natural_ventilation"), "{err}");
            assert!(err.to_string().contains("[0, 1]"), "{err}");
        }
    }

    #[test]
    fn direct_signal_builder_shares_the_strict_schema_and_numeric_validation() {
        assert_eq!(
            build_control_signal(
                "ReactiveSetpoint",
                &[("reactive_power_var".to_string(), -250.0)]
            )
            .unwrap(),
            ControlSignal::ReactiveSetpoint { var: -250.0 }
        );
        let err = build_control_signal(
            "ReactiveSetpoint",
            &[("var".to_string(), f64::NAN), ("release".to_string(), 1.0)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("var must be finite"), "{err}");

        let err = build_control_signal(
            "PowerSetpoint",
            &[
                ("active_power_w".to_string(), 100.0),
                ("release".to_string(), 1.0),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "release"),
            "{err:?}"
        );

        let err = build_control_signal(
            "PowerSetpoint",
            &[
                ("active_power_w".to_string(), 100.0),
                ("var".to_string(), 1.0),
            ],
        )
        .unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "var"),
            "{err:?}"
        );

        let err = build_control_signal(
            "ReactiveSetpoint",
            &[("var".to_string(), 1.0), ("VAR".to_string(), 2.0)],
        )
        .unwrap_err();
        assert!(matches!(err, ActionPlanError::DuplicateFields { .. }));

        let err = build_control_signal(
            "ThermalSetpoint",
            &[
                ("heat_c".to_string(), 20.0),
                ("heating_setpoint_c".to_string(), 21.0),
            ],
        )
        .unwrap_err();
        assert!(matches!(err, ActionPlanError::DuplicateSlotAlias { .. }));

        let err = build_control_signal(
            "DemandResponse",
            &[
                ("level".to_string(), 1.0),
                ("duration_s_present".to_string(), 1.0),
            ],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ActionPlanError::DurationPresentWithoutDuration { .. }
        ));
    }

    #[test]
    fn direct_signal_builder_rejects_values_outside_field_domains() {
        for (signal_type, fields) in [
            ("GridConnect", vec![("connected", -0.1)]),
            ("SelfConsumption", vec![("enabled", 1.1)]),
            (
                "SelfConsumption",
                vec![("enabled", 1.0), ("solar_only_charging", -0.1)],
            ),
            (
                "DemandResponse",
                vec![
                    ("level", 1.0),
                    ("duration_s", -1.0),
                    ("duration_s_present", 0.0),
                ],
            ),
        ] {
            let values: Vec<(String, f64)> = fields
                .into_iter()
                .map(|(field, value)| (field.to_string(), value))
                .collect();
            let err = build_control_signal(signal_type, &values).expect_err(
                "every declared field must satisfy its domain, even when the built signal drops it",
            );
            assert!(
                matches!(err, ActionPlanError::InvalidSignal { .. }),
                "{signal_type} {values:?}: {err:?}"
            );
        }
    }

    #[test]
    fn discrete_action_validation_and_inference_hold_the_domain() {
        validate_discrete_action("ModeOverride", "mode", 2.0).unwrap();
        validate_discrete_action("ModeOverride", "heat_c", 2.5).unwrap();
        let err = validate_discrete_action("ModeOverride", "mode", 2.5).unwrap_err();
        assert!(
            err.to_string()
                .contains("mode action must be an exact integer")
        );
        let err = validate_discrete_action("ModeOverride", "mode", 13.0).unwrap_err();
        assert!(
            err.to_string()
                .contains("mode action 13 is outside [-1, 12]")
        );
        validate_discrete_action_with_bounds("ModeOverride", "mode", 1.0, 0.0, 2.0).unwrap();
        let err = validate_discrete_action_with_bounds("ModeOverride", "mode", 1.0, 0.0, 0.0)
            .unwrap_err();
        assert!(matches!(
            err,
            ActionPlanError::DiscreteActionOutOfRange {
                low: 0.0,
                high: 0.0,
                ..
            }
        ));
        for (low, high) in [(f64::NAN, 1.0), (0.0, f64::INFINITY), (1.0, 0.0)] {
            let err = validate_discrete_action_with_bounds("ModeOverride", "mode", 0.0, low, high)
                .unwrap_err();
            assert!(matches!(
                err,
                ActionPlanError::BoundsNotFinite { .. }
                    | ActionPlanError::BoundsLowAboveHigh { .. }
            ));
        }
        let err = validate_discrete_action_with_bounds("ModeOverride", "mode", 1.0, -10.0, 20.0)
            .unwrap_err();
        assert!(matches!(err, ActionPlanError::BoundsOutsideDomain { .. }));
        let err =
            validate_discrete_action("DemandResponse", "duration_s_present", 2.0).unwrap_err();
        assert!(
            err.to_string()
                .contains("duration_s_present action 2 is outside [0, 1]")
        );
        let err = validate_discrete_action("ReactiveSetpoint", "release", 0.5).unwrap_err();
        assert!(
            err.to_string()
                .contains("release action must be an exact integer")
        );

        assert_eq!(
            infer_signal_type(&["reactive_power_var".to_string()]).unwrap(),
            "ReactiveSetpoint"
        );
        assert_eq!(
            infer_signal_type(&["reactive_power_var".to_string(), "release".to_string()]).unwrap(),
            "ReactiveSetpoint"
        );
        let err = infer_signal_type(&["min_soc".to_string(), "max_soc".to_string()]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::MissingField { ref field, .. } if field == "target_soc"),
            "{err:?}"
        );
        let err = infer_signal_type(&["release".to_string()]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::MissingField { ref field, .. } if field == "var"),
            "{err:?}"
        );
        let err = infer_signal_type(&["duration_s".to_string()]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::MissingField { ref field, .. } if field == "level"),
            "{err:?}"
        );
        let err =
            infer_signal_type(&["active_power_w".to_string(), "var".to_string()]).unwrap_err();
        assert!(
            matches!(err, ActionPlanError::UnknownField { ref field, .. } if field == "var"),
            "{err:?}"
        );
        let err = infer_signal_type(&[]).unwrap_err();
        assert!(matches!(
            err,
            ActionPlanError::UnsupportedActionFields { .. }
        ));
    }
}
