//! The frozen RL action plan: the compiled, immutable mapping from a flat
//! action row to typed control signals, built once and reused every step.
//!
//! The plan pre-resolves what the legacy per-step path recomputed on every
//! call: the `(equipment, field)` columns in `BTreeMap` order, the normalized
//! field roles, the signal kind per equipment, the clip bounds, and the
//! shared target names. Compilation validates what can be decided without a
//! dwelling (duplicate and case-variant duplicate fields, removed keys,
//! unknown signal types, a deadband without a setpoint, malformed bounds);
//! the per-dwelling checks stay in the batch's Phase 1.
//!
//! Clamping is on the fly into a caller-owned [`PreparedActionRow`], so the
//! plan never copies the action matrix. Continuous fields are clamped to
//! their declared bounds; discrete fields (`mode`, `level`,
//! `duration_s_present`, `release`) are validated as exact integers and
//! never clamped. Only [`ActionPlan::prepare_row`] produces a
//! `PreparedActionRow`, so the signal builder can trust the discrete values
//! it reads.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use hares_types::removed_keys::{KeyScope, removed_key};
use hares_types::{ControlSignal, DRLevel, HaresError, OperatingMode};

use crate::dwelling::Dwelling;

/// The action value that releases a stored mode override, the only negative
/// value a `ModeOverride` column accepts.
pub const MODE_RELEASE: f64 = -1.0;

/// The nine legacy control-signal shapes plus the three added with the
/// expanded vocabulary. A signal type outside the set is a compile error
/// naming it.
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
    discrete: Option<DiscreteKind>,
}

/// One compiled signal: the shared target name, the signal kind, and the
/// winning column index for each field the signal reads.
#[derive(Debug, Clone)]
struct ActionSignal {
    equipment: Arc<str>,
    kind: SignalKind,
    fields: Vec<(FieldSlot, usize)>,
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
        };
        // A prepared row is finite and clamped to finite bounds, so every
        // numeric field is finite; this is the invariant check.
        assert_no_nan_inf_in_signal(&signal);
        signal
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
/// `BTreeMap` (sorted equipment) order, matching Python's
/// `sorted(action_values)` and making target order deterministic.
#[derive(Debug, Clone)]
pub struct ActionPlan {
    columns: Vec<ActionColumn>,
    signals: Vec<ActionSignal>,
    layout: Vec<(String, String)>,
}

impl ActionPlan {
    /// Compile and validate an action layout.
    ///
    /// The static checks run once here rather than on every step: bounds
    /// length and shape, duplicate and case-variant duplicate fields,
    /// removed action keys, unknown signal types, a `ThermalSetpoint`
    /// deadband that names no setpoint, an unknown `ReactiveSetpoint`
    /// field, a `ReactiveSetpoint` without its `var` column, a required
    /// discrete column that is absent, and a `duration_s_present` without a
    /// `duration_s`. Per-dwelling checks (the deadband band range, the
    /// equipment's queue-time acceptance) stay in the batch's Phase 1
    /// because only a dwelling can decide them.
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

        // Columns grouped by equipment, preserving layout order for the
        // finite-check index and the duplicate count.
        let mut by_equipment: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (idx, (equipment, _)) in action_layout.iter().enumerate() {
            by_equipment
                .entry(equipment.as_str())
                .or_default()
                .push(idx);
        }

        // Duplicate detection: per equipment a normalized (lowercased) field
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

        // One shared target name per equipment, so a compiled signal holds
        // the Arc the dispatcher queues without re-allocating it.
        let mut target_names: BTreeMap<&str, Arc<str>> = BTreeMap::new();
        for (equipment, _) in action_layout {
            target_names
                .entry(equipment.as_str())
                .or_insert_with(|| Arc::from(equipment.as_str()));
        }

        let mut kind_by_equipment: HashMap<&str, SignalKind> = HashMap::new();
        let mut signals = Vec::with_capacity(by_equipment.len());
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

            // Resolve each column to its field slot, keeping the lowest alias
            // rank (the legacy `.or_else` precedence) for the slot. A
            // `ReactiveSetpoint` accepts only its var/alias and release
            // columns, and the reserved `release` column is refused on every
            // other signal kind so a release request can never be silently
            // discarded.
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
                    None if kind == SignalKind::ReactiveSetpoint || field == "release" => {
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

            // A required column the signal cannot be built without, refused
            // here rather than at the first row: a `ReactiveSetpoint` reads
            // its `var` on every non-release row.
            for (slot, required) in [
                (FieldSlot::Mode, SignalKind::ModeOverride),
                (FieldSlot::Level, SignalKind::DemandResponse),
                (FieldSlot::ReactiveVar, SignalKind::ReactiveSetpoint),
            ] {
                if kind == required && !slots.contains_key(&slot) {
                    return Err(ActionPlanError::MissingField {
                        equipment: (*equipment).to_string(),
                        signal_type: kind.name().to_string(),
                        field: slot_name(slot).to_string(),
                    });
                }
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
            signals.push(ActionSignal {
                equipment: Arc::clone(&target_names[equipment]),
                kind,
                fields: slots
                    .into_iter()
                    .map(|(slot, (_, idx))| (slot, idx))
                    .collect(),
            });
        }

        let mut columns = Vec::with_capacity(action_layout.len());
        for (idx, (equipment, field)) in action_layout.iter().enumerate() {
            let kind = kind_by_equipment[equipment.as_str()];
            let discrete = slot_for(kind, &field.to_lowercase())
                .and_then(|(slot, _)| DiscreteKind::for_slot(slot));
            columns.push(ActionColumn {
                equipment: Arc::clone(&target_names[equipment.as_str()]),
                field: field.clone(),
                bounds: action_bounds[idx],
                is_deadband: field.eq_ignore_ascii_case("deadband_c"),
                discrete,
            });
        }

        Ok(Self {
            columns,
            signals,
            layout: action_layout.to_vec(),
        })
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
            match column.discrete {
                Some(kind) => {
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
                None => {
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
    /// [`Self::prepare_row`], and the queue-time acceptance of every built
    /// signal. No dwelling state changes, so a refused row leaves the caller
    /// free to try another.
    ///
    /// The prepared row and the clamp count belong to the plan and the raw
    /// row rather than to the dwelling: bounds belong to the plan, so two
    /// dwellings handed the same raw row prepare identical values and count
    /// the same clamps. Only the band hold and the queue-time acceptance are
    /// per-dwelling, which is why a batch validates one row per home.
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
        self.validate_row_with_check(dwelling, raw, prepared, |equipment, signal| {
            dwelling.check_control(equipment, signal)
        })
    }

    /// Validate one dwelling's raw action row against this plan, delegating
    /// each built signal's queue-time check to `check_control`.
    ///
    /// This holds the single canonical Phase-1 check (deadband band range,
    /// [`Self::prepare_row`], and queue-time signal validation) so callers
    /// that wrap `dwelling.check_control` (for example, to scope a host
    /// exception slot) share the exact same validation policy.
    ///
    /// # Errors
    ///
    /// [`ActionRowError`] naming the first fault.
    pub fn validate_row_with_check(
        &self,
        dwelling: &Dwelling,
        raw: &[f64],
        prepared: &mut PreparedActionRow,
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
        self.try_for_each_signal(prepared, |equipment, signal| {
            check_control(equipment, &signal).map_err(|source| ActionRowError::Dwelling { source })
        })?;
        Ok(clamped)
    }

    /// Apply a row this plan validated to one dwelling: record the row's
    /// clamp count against the run's health counters, then queue every
    /// compiled signal in sorted equipment order. `prepared` and `clamped`
    /// must be the ones [`Self::validate_row`] produced for this dwelling's
    /// raw row.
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
        dwelling
            .record_clamped_actions(clamped)
            .map_err(|source| ActionRowError::Dwelling { source })?;
        self.try_for_each_signal(prepared, |equipment, signal| {
            dwelling
                .apply_control_validated_arc(Arc::clone(equipment), signal, None)
                .map_err(|source| ActionRowError::Dwelling { source })
        })
    }

    /// Build every compiled signal from a prepared row and hand each to `f`
    /// with its shared target name, in sorted equipment order. No per-call
    /// heap allocation: the signals are constructed on the stack.
    ///
    /// The row must be the one this plan's [`ActionPlan::prepare_row`]
    /// produced; a row of another width is a loud invariant violation rather
    /// than a silently wrong signal.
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
            f(&signal.equipment, signal.build(values))?;
        }
        Ok(())
    }
}

/// The field name a required-slot error names.
fn slot_name(slot: FieldSlot) -> &'static str {
    match slot {
        FieldSlot::Mode => "mode",
        FieldSlot::Level => "level",
        FieldSlot::ReactiveVar => "var",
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
    /// A `ReactiveSetpoint` layout names a field it does not accept.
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
}
