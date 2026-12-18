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
//! decided without a dwelling (duplicate and case-variant duplicate fields,
//! removed keys, unknown signal types and reserved targets, a deadband
//! without a setpoint, target-specific bounds including the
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
use hares_types::{ControlSignal, DRLevel, HaresError, OperatingMode, UsageGroup};

use crate::dwelling::Dwelling;

/// The action value that releases a stored mode override, the only negative
/// value a `ModeOverride` column accepts.
pub const MODE_RELEASE: f64 = -1.0;

/// The action value that releases a dwelling's operable-window override back
/// to its configured natural-ventilation policy. Accepted only by
/// `@natural_ventilation` columns whose declared lower bound is exactly this
/// value; every other negative value fails closed.
pub const NAT_VENT_RELEASE: f64 = -1.0;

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

/// The slot a normalized field name feeds for `kind`, with its alias rank
/// (lower wins). `None` when the field is not part of the signal, matching
/// the legacy builder, which ignored unrecognized fields.
///
/// The rank encodes the alias precedence of the legacy builder: for a
/// `ThermalSetpoint`, `heating_setpoint_c` beats `heat_c` beats `setpoint_c`
/// regardless of column order, exactly as the `.or_else` chain did.
fn slot_for(kind: SignalKind, field: &str) -> Option<(FieldSlot, u8)> {
    let slot = match kind {
        SignalKind::ThermalSetpoint => match field {
            "heating_setpoint_c" => (FieldSlot::HeatingSetpoint, 0),
            "heat_c" => (FieldSlot::HeatingSetpoint, 1),
            "setpoint_c" => (FieldSlot::HeatingSetpoint, 2),
            "cooling_setpoint_c" => (FieldSlot::CoolingSetpoint, 0),
            "cool_c" => (FieldSlot::CoolingSetpoint, 1),
            "deadband_c" => (FieldSlot::Deadband, 0),
            _ => return None,
        },
        SignalKind::PowerSetpoint => match field {
            "active_power_w" => (FieldSlot::ActivePower, 0),
            "reactive_power_var" => (FieldSlot::ReactivePower, 0),
            "min_soc" => (FieldSlot::MinSoc, 0),
            "max_soc" => (FieldSlot::MaxSoc, 0),
            _ => return None,
        },
        SignalKind::PowerLimit => match field {
            "max_power_w" => (FieldSlot::MaxPower, 0),
            "ramp_rate_w_per_s" => (FieldSlot::RampRate, 0),
            _ => return None,
        },
        SignalKind::SoCTarget => match field {
            "target_soc" => (FieldSlot::TargetSoc, 0),
            "soc" => (FieldSlot::TargetSoc, 1),
            "min_soc" => (FieldSlot::MinSoc, 0),
            "max_soc" => (FieldSlot::MaxSoc, 0),
            _ => return None,
        },
        SignalKind::LoadFraction => match field {
            "fraction" => (FieldSlot::Fraction, 0),
            "load_fraction" => (FieldSlot::Fraction, 1),
            _ => return None,
        },
        SignalKind::DutyCycle => match field {
            "on_fraction" => (FieldSlot::OnFraction, 0),
            "duty_cycle" => (FieldSlot::OnFraction, 1),
            "period_s" => (FieldSlot::PeriodS, 0),
            _ => return None,
        },
        SignalKind::HumiditySetpoint => match field {
            "target_rh" => (FieldSlot::TargetRh, 0),
            "min_rh" => (FieldSlot::MinRh, 0),
            "max_rh" => (FieldSlot::MaxRh, 0),
            _ => return None,
        },
        SignalKind::GridConnect => match field {
            "connected" => (FieldSlot::Connected, 0),
            _ => return None,
        },
        SignalKind::SelfConsumption => match field {
            "enabled" => (FieldSlot::Enabled, 0),
            "solar_only_charging" => (FieldSlot::SolarOnlyCharging, 0),
            _ => return None,
        },
        SignalKind::ReactiveSetpoint => match field {
            "var" => (FieldSlot::ReactiveVar, 0),
            "reactive_power_var" => (FieldSlot::ReactiveVar, 1),
            "release" => (FieldSlot::Release, 0),
            _ => return None,
        },
        SignalKind::ModeOverride => match field {
            "mode" => (FieldSlot::Mode, 0),
            _ => return None,
        },
        SignalKind::DemandResponse => match field {
            "level" => (FieldSlot::Level, 0),
            "duration_s" => (FieldSlot::Duration, 0),
            "duration_s_present" => (FieldSlot::DurationPresent, 0),
            _ => return None,
        },
        SignalKind::UsageMultiplier => match field {
            "multiplier" => (FieldSlot::Multiplier, 0),
            "usage_multiplier" => (FieldSlot::Multiplier, 1),
            _ => return None,
        },
        SignalKind::OccupancyMultiplier => match field {
            "occupancy_multiplier" => (FieldSlot::OccupancyMultiplier, 0),
            "multiplier" => (FieldSlot::OccupancyMultiplier, 1),
            _ => return None,
        },
        SignalKind::NaturalVentilationOpenFraction => match field {
            "open_fraction" => (FieldSlot::OpenFraction, 0),
            "natural_ventilation_open_fraction" => (FieldSlot::OpenFraction, 1),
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
        let signal = match self.kind {
            SignalKind::ThermalSetpoint => ControlSignal::ThermalSetpoint {
                heating_setpoint_c: self.value(row, FieldSlot::HeatingSetpoint),
                cooling_setpoint_c: self.value(row, FieldSlot::CoolingSetpoint),
                deadband_c: self.value(row, FieldSlot::Deadband),
            },
            SignalKind::PowerSetpoint => ControlSignal::PowerSetpoint {
                active_power_w: self.value(row, FieldSlot::ActivePower).unwrap_or(0.0),
                reactive_power_var: self.value(row, FieldSlot::ReactivePower),
                min_soc: self.value(row, FieldSlot::MinSoc),
                max_soc: self.value(row, FieldSlot::MaxSoc),
            },
            SignalKind::PowerLimit => ControlSignal::PowerLimit {
                max_power_w: self.value(row, FieldSlot::MaxPower).unwrap_or(0.0),
                ramp_rate_w_per_s: self.value(row, FieldSlot::RampRate),
            },
            SignalKind::SoCTarget => ControlSignal::SOCTarget {
                target_soc: self.value(row, FieldSlot::TargetSoc).unwrap_or(0.0),
                min_soc: self.value(row, FieldSlot::MinSoc),
                max_soc: self.value(row, FieldSlot::MaxSoc),
            },
            SignalKind::LoadFraction => ControlSignal::LoadFraction {
                fraction: self.value(row, FieldSlot::Fraction).unwrap_or(0.0),
            },
            SignalKind::DutyCycle => ControlSignal::DutyCycle {
                on_fraction: self.value(row, FieldSlot::OnFraction).unwrap_or(0.0),
                period_s: self.value(row, FieldSlot::PeriodS),
                component: None,
            },
            SignalKind::HumiditySetpoint => ControlSignal::HumiditySetpoint {
                target_rh: self.value(row, FieldSlot::TargetRh).unwrap_or(0.0),
                min_rh: self.value(row, FieldSlot::MinRh),
                max_rh: self.value(row, FieldSlot::MaxRh),
            },
            SignalKind::GridConnect => ControlSignal::GridConnect {
                connected: self.value(row, FieldSlot::Connected).unwrap_or(0.0) >= 0.5,
            },
            SignalKind::SelfConsumption => ControlSignal::SelfConsumption {
                enabled: self.value(row, FieldSlot::Enabled).unwrap_or(0.0) >= 0.5,
                solar_only_charging: self.value(row, FieldSlot::SolarOnlyCharging).unwrap_or(0.0)
                    >= 0.5,
            },
            SignalKind::ReactiveSetpoint => {
                // `release == 1` drops a latched external Q override instead
                // of commanding one. The row's `var` column is validated for
                // finiteness on every row, release or not, so a release row
                // cannot smuggle a non-finite value past the boundary.
                if self.value(row, FieldSlot::Release) == Some(1.0) {
                    ControlSignal::ReactiveModeRelease
                } else {
                    ControlSignal::ReactiveSetpoint {
                        var: self
                            .value(row, FieldSlot::ReactiveVar)
                            .expect("compile requires the var column"),
                    }
                }
            }
            SignalKind::ModeOverride => {
                let raw = self
                    .value(row, FieldSlot::Mode)
                    .expect("ModeOverride carries a required mode column");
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
                    self.value(row, FieldSlot::Level)
                        .expect("DemandResponse carries a required level column")
                        as u8,
                )
                .expect("prepare_row validated the level code");
                // `duration_s_present == 0` names an absent duration; a
                // missing presence column means the declared duration
                // column is authoritative.
                let duration_s = match self.value(row, FieldSlot::DurationPresent) {
                    Some(present) if present < 0.5 => None,
                    _ => self.value(row, FieldSlot::Duration),
                };
                ControlSignal::DemandResponse { level, duration_s }
            }
            SignalKind::UsageMultiplier => ControlSignal::UsageMultiplier {
                multiplier: self
                    .value(row, FieldSlot::Multiplier)
                    .expect("UsageMultiplier carries a required multiplier column"),
            },
            SignalKind::OccupancyMultiplier | SignalKind::NaturalVentilationOpenFraction => {
                unreachable!("dwelling-target signals are applied by the row methods")
            }
        };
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
    /// removed action keys, unknown signal types and unknown reserved
    /// targets, a `ThermalSetpoint` deadband that names no setpoint, an
    /// unknown `ReactiveSetpoint` field, a `ReactiveSetpoint` without its
    /// `var` column, a required column that is absent, a `duration_s_present`
    /// without a `duration_s`, and the target-specific bounds rules of the
    /// usage-multiplier and natural-ventilation columns. Per-dwelling checks
    /// (the deadband band range, equipment-group expansion and capability
    /// checks, the equipment's queue-time acceptance) stay in Phase 1 because
    /// only a dwelling can decide them.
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

            // Resolve each column to its field slot, keeping the lowest alias
            // rank (the legacy `.or_else` precedence) for the slot. A
            // `ReactiveSetpoint` accepts only its var/alias and release
            // columns, the reserved `release` column is refused on every
            // other signal kind so a release request can never be silently
            // discarded, and new target kinds reject unrecognized fields.
            let mut slots: BTreeMap<FieldSlot, (u8, usize)> = BTreeMap::new();
            for &idx in column_indices {
                let field = action_layout[idx].1.to_lowercase();
                match slot_for(kind, &field) {
                    Some((slot, rank)) => {
                        slots
                            .entry(slot)
                            .and_modify(|winner| {
                                if rank < winner.0 {
                                    *winner = (rank, idx);
                                }
                            })
                            .or_insert((rank, idx));
                    }
                    None if rejects_unknown_fields(kind) || field == "release" => {
                        return Err(ActionPlanError::UnknownField {
                            equipment: (*equipment).to_string(),
                            field,
                            signal_type: kind.name().to_string(),
                        });
                    }
                    None => {}
                }
            }

            // A deadband on a ThermalSetpoint applies only with a named
            // setpoint: the release form carries none. Decided here because
            // it depends only on the layout, not the dwelling.
            if kind == SignalKind::ThermalSetpoint
                && slots.contains_key(&FieldSlot::Deadband)
                && !slots.contains_key(&FieldSlot::HeatingSetpoint)
                && !slots.contains_key(&FieldSlot::CoolingSetpoint)
            {
                return Err(ActionPlanError::DeadbandWithoutSetpoint);
            }

            if let Some(required) = required_slot(kind)
                && !slots.contains_key(&required)
            {
                return Err(ActionPlanError::MissingField {
                    equipment: (*equipment).to_string(),
                    signal_type: kind.name().to_string(),
                    field: slot_name(required).to_string(),
                });
            }

            if kind == SignalKind::DemandResponse
                && slots.contains_key(&FieldSlot::DurationPresent)
                && !slots.contains_key(&FieldSlot::Duration)
            {
                return Err(ActionPlanError::DurationPresentWithoutDuration {
                    equipment: (*equipment).to_string(),
                });
            }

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
                fields: slots
                    .into_iter()
                    .map(|(slot, (_, idx))| (slot, idx))
                    .collect(),
                group_slot,
            });
        }

        let mut columns = Vec::with_capacity(action_layout.len());
        for (idx, (equipment, field)) in action_layout.iter().enumerate() {
            let kind = kind_by_equipment[equipment.as_str()];
            let (low, high) = action_bounds[idx];
            let encoding = match kind {
                SignalKind::NaturalVentilationOpenFraction => {
                    validate_natural_ventilation_bounds(equipment, field, low, high)?;
                    ColumnEncoding::NaturalVentilation {
                        release_enabled: low == NAT_VENT_RELEASE,
                    }
                }
                SignalKind::UsageMultiplier | SignalKind::OccupancyMultiplier => {
                    if low < 0.0 {
                        return Err(ActionPlanError::BoundsMustBeNonNegative {
                            equipment: equipment.clone(),
                            field: field.clone(),
                            low,
                            high,
                        });
                    }
                    ColumnEncoding::Continuous
                }
                _ => slot_for(kind, &field.to_lowercase())
                    .and_then(|(slot, _)| DiscreteKind::for_slot(slot))
                    .map_or(ColumnEncoding::Continuous, ColumnEncoding::Discrete),
            };
            columns.push(ActionColumn {
                equipment: Arc::clone(&target_names[equipment.as_str()]),
                field: field.clone(),
                bounds: action_bounds[idx],
                is_deadband: field.eq_ignore_ascii_case("deadband_c"),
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

/// Whether a kind refuses unrecognized layout fields instead of ignoring
/// them like the legacy per-equipment map builder.
fn rejects_unknown_fields(kind: SignalKind) -> bool {
    matches!(
        kind,
        SignalKind::ReactiveSetpoint
            | SignalKind::UsageMultiplier
            | SignalKind::OccupancyMultiplier
            | SignalKind::NaturalVentilationOpenFraction
    )
}

/// The one required field slot a signal kind carries, if any.
fn required_slot(kind: SignalKind) -> Option<FieldSlot> {
    match kind {
        SignalKind::ModeOverride => Some(FieldSlot::Mode),
        SignalKind::DemandResponse => Some(FieldSlot::Level),
        SignalKind::ReactiveSetpoint => Some(FieldSlot::ReactiveVar),
        SignalKind::UsageMultiplier => Some(FieldSlot::Multiplier),
        SignalKind::OccupancyMultiplier => Some(FieldSlot::OccupancyMultiplier),
        SignalKind::NaturalVentilationOpenFraction => Some(FieldSlot::OpenFraction),
        _ => None,
    }
}

/// Validates a `@natural_ventilation` column's declared bounds: ordinary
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
        Err(ActionPlanError::NaturalVentilationBounds {
            equipment: equipment.to_string(),
            field: field.to_string(),
            low,
            high,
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

/// The field name a required-slot error names.
fn slot_name(slot: FieldSlot) -> &'static str {
    match slot {
        FieldSlot::Mode => "mode",
        FieldSlot::Level => "level",
        FieldSlot::ReactiveVar => "var",
        FieldSlot::Multiplier => MULTIPLIER_FIELD,
        FieldSlot::OccupancyMultiplier => OCCUPANCY_MULTIPLIER_FIELD,
        FieldSlot::OpenFraction => OPEN_FRACTION_FIELD,
        other => unreachable!("no required-field error names {other:?}"),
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
    /// A `@natural_ventilation` bounds pair is neither an ordinary subset of
    /// `[0, 1]` nor a release-enabled `lo == -1.0` with `0.0 <= hi <= 1.0`.
    NaturalVentilationBounds {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
    },
    /// A usage-multiplier or occupancy-multiplier column declares a negative
    /// lower bound.
    BoundsMustBeNonNegative {
        equipment: String,
        field: String,
        low: f64,
        high: f64,
    },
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
            } => write!(
                f,
                "action_bounds for {equipment}.{field} are ({low}, {high}): not finite"
            ),
            Self::BoundsLowAboveHigh {
                equipment,
                field,
                low,
                high,
            } => write!(
                f,
                "action_bounds for {equipment}.{field} are ({low}, {high}): low above high"
            ),
            Self::DuplicateFields { unique, total } => write!(
                f,
                "duplicate action layout entries: {unique} unique fields for {total} total dimensions"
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
            } => write!(
                f,
                "unsupported {signal_type} field {field:?} for equipment {equipment:?}"
            ),
            Self::MissingField {
                equipment,
                signal_type,
                field,
            } => write!(
                f,
                "{signal_type} for equipment {equipment:?} requires a {field:?} field"
            ),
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
            Self::NaturalVentilationBounds {
                equipment,
                field,
                low,
                high,
            } => write!(
                f,
                "action_bounds for {equipment}.{field} are ({low}, {high}): \
                 @natural_ventilation bounds must lie within [0, 1], or start at -1.0 \
                 (release) with the upper bound within [0, 1]"
            ),
            Self::BoundsMustBeNonNegative {
                equipment,
                field,
                low,
                high,
            } => write!(
                f,
                "action_bounds for {equipment}.{field} are ({low}, {high}): \
                 the lower bound must be non-negative"
            ),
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
        if !low.is_finite() || !high.is_finite() {
            return Err(ActionPlanError::BoundsNotFinite {
                equipment: equipment.clone(),
                field: field.clone(),
                low,
                high,
            });
        }
        if low > high {
            return Err(ActionPlanError::BoundsLowAboveHigh {
                equipment: equipment.clone(),
                field: field.clone(),
                low,
                high,
            });
        }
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
        let bounds = vec![(-1.0e6, 1.0e6); fields.len()];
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
    fn a_mode_override_requires_its_mode_column() {
        let err = compile_one("ModeOverride", &["duration_s"], &[(0.0, 1.0e6)]).unwrap_err();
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
    #[test]
    fn discrete_codes_outside_their_vocabulary_are_refused() {
        let bounds = vec![(-10.0, 20.0)];
        let plan = compile_one("ModeOverride", &["mode"], &bounds).unwrap();
        let mut prepared = PreparedActionRow::new();
        for raw in [-2.0, 13.0] {
            let err = plan.prepare_row(&[raw], &mut prepared).unwrap_err();
            assert!(err.to_string().contains("valid [-1, 12] code"), "{err}");
        }

        let plan = compile_one("DemandResponse", &["level"], &bounds).unwrap();
        for raw in [-1.0, 5.0] {
            let err = plan.prepare_row(&[raw], &mut prepared).unwrap_err();
            assert!(err.to_string().contains("valid [0, 4] code"), "{err}");
        }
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

        // Caller-declared bounds cannot widen the `{0, 1}` vocabulary.
        let wide = compile_one(
            "ReactiveSetpoint",
            &["var", "release"],
            &[(-1.0e6, 1.0e6), (-10.0, 20.0)],
        )
        .unwrap();
        for raw in [-1.0, 2.0] {
            let err = wide.prepare_row(&[250.0, raw], &mut prepared).unwrap_err();
            assert!(err.to_string().contains("valid {0, 1} code"), "{err}");
        }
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

    /// An absent field takes its default, the legacy map builder's own.
    #[test]
    fn absent_fields_take_their_defaults() {
        assert_eq!(
            build_one("PowerSetpoint", &["reactive_power_var"], &[10.0]).unwrap(),
            ControlSignal::PowerSetpoint {
                active_power_w: 0.0,
                reactive_power_var: Some(10.0),
                min_soc: None,
                max_soc: None,
            }
        );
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
            build_one("SelfConsumption", &["ignored"], &[1.0]).unwrap(),
            ControlSignal::SelfConsumption {
                enabled: false,
                solar_only_charging: false,
            }
        );
    }

    /// Alias precedence is by rank, not by column order: `heat_c` beats
    /// `setpoint_c` whichever comes first, and `heating_setpoint_c` beats
    /// both.
    #[test]
    fn alias_precedence_follows_the_legacy_or_else_chain() {
        let plan_layout = layout(&[("EQ", "setpoint_c"), ("EQ", "heat_c")]);
        let plan = ActionPlan::compile(
            &plan_layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .expect("the plan compiles");
        let mut prepared = PreparedActionRow::new();
        plan.prepare_row(&[18.0, 20.0], &mut prepared).unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(
                signal,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(20.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                "heat_c wins over setpoint_c regardless of column order"
            );
            Ok(())
        })
        .unwrap();

        let plan_layout = layout(&[("EQ", "heat_c"), ("EQ", "heating_setpoint_c")]);
        let plan = ActionPlan::compile(
            &plan_layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .expect("the plan compiles");
        plan.prepare_row(&[20.0, 22.0], &mut prepared).unwrap();
        plan.try_for_each_signal(&prepared, |_, signal| -> Result<(), String> {
            assert_eq!(
                signal,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(22.0),
                    cooling_setpoint_c: None,
                    deadband_c: None,
                },
                "heating_setpoint_c wins over heat_c"
            );
            Ok(())
        })
        .unwrap();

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
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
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
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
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
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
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
            &[(-50.0, 80.0); 2],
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
}
