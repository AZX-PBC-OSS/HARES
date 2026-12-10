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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use hares_types::ControlSignal;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

/// The nine control-signal shapes an action column set can build. The gym's
/// action vocabulary is exactly these; a signal type outside the set is a
/// compile error naming it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignalKind {
    ThermalSetpoint,
    PowerSetpoint,
    PowerLimit,
    SoCTarget,
    LoadFraction,
    DutyCycle,
    HumiditySetpoint,
    GridConnect,
    SelfConsumption,
}

impl SignalKind {
    fn parse(name: &str) -> Result<Self, String> {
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
            other => Err(format!("unsupported signal type: {other:?}")),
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
    };
    Some(slot)
}

/// One compiled action column: the shared target name, the original field
/// name (for error messages), the clip bounds and whether the column is a
/// `deadband_c` (whose per-dwelling band range Phase 1 checks).
#[derive(Debug, Clone)]
pub(crate) struct CompiledColumn {
    pub(crate) equipment: Arc<str>,
    pub(crate) field: String,
    pub(crate) bounds: (f64, f64),
    pub(crate) is_deadband: bool,
}

/// One compiled signal: the shared target name, the signal kind, and the
/// winning column index for each field the signal reads.
#[derive(Debug, Clone)]
struct CompiledSignal {
    equipment: Arc<str>,
    kind: SignalKind,
    fields: Vec<(FieldSlot, usize)>,
}

impl CompiledSignal {
    /// The clamped value at `slot`, or `None` when the column is absent.
    fn value(&self, row: &[f64], slot: FieldSlot) -> Option<f64> {
        self.fields
            .iter()
            .find(|(s, _)| *s == slot)
            .map(|(_, idx)| row[*idx])
    }

    /// Build the typed signal from an already-clamped row. Every column the
    /// signal reads is present in the plan, so the field values match what
    /// the legacy map-based builder produced.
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
                min_soc: None,
                max_soc: None,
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
        };
        // A NaN or infinite action value survives clipping: reject it at the
        // boundary, in every build profile. The Phase 1 finite screen already
        // refused non-finite rows; this is the invariant check.
        assert_no_nan_inf_in_signal(&signal);
        signal
    }
}

/// The compiled action plan: the columns in layout order and the signals in
/// `BTreeMap` (sorted equipment) order, matching Python's
/// `sorted(action_values)` and making target order deterministic.
#[derive(Debug, Clone)]
pub(crate) struct CompiledActionPlan {
    columns: Vec<CompiledColumn>,
    signals: Vec<CompiledSignal>,
    layout: Vec<(String, String)>,
}

impl CompiledActionPlan {
    /// Compile and validate an action layout.
    ///
    /// The static checks run once here rather than on every step: bounds
    /// length and shape, duplicate and case-variant duplicate fields,
    /// removed action keys, unknown signal types, and a `ThermalSetpoint`
    /// deadband that names no setpoint. Per-dwelling checks (the deadband
    /// band range, the equipment's queue-time acceptance) stay in the batch's
    /// Phase 1 because only a dwelling can decide them.
    ///
    /// # Errors
    ///
    /// A `String` naming the first fault, the same wording the legacy
    /// per-step path produced.
    pub(crate) fn compile(
        action_layout: &[(String, String)],
        signal_type_by_equipment: &HashMap<String, String>,
        action_bounds: &[(f64, f64)],
    ) -> Result<Self, String> {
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
            return Err(format!(
                "duplicate action layout entries: {consumed} unique fields for {} total dimensions",
                action_layout.len(),
            ));
        }

        // One shared target name per equipment, so a compiled signal holds
        // the Arc the dispatcher queues without re-allocating it.
        let mut target_names: BTreeMap<&str, Arc<str>> = BTreeMap::new();
        for (equipment, _) in action_layout {
            target_names
                .entry(equipment.as_str())
                .or_insert_with(|| Arc::from(equipment.as_str()));
        }

        let mut columns = Vec::with_capacity(action_layout.len());
        for (idx, (equipment, field)) in action_layout.iter().enumerate() {
            columns.push(CompiledColumn {
                equipment: Arc::clone(&target_names[equipment.as_str()]),
                field: field.clone(),
                bounds: action_bounds[idx],
                is_deadband: field.eq_ignore_ascii_case("deadband_c"),
            });
        }

        let mut signals = Vec::with_capacity(by_equipment.len());
        for (equipment, column_indices) in &by_equipment {
            let signal_type = signal_type_by_equipment
                .get(*equipment)
                .ok_or_else(|| format!("no signal type mapping for equipment {equipment:?}"))?;

            // Removed action keys are refused before the signal type is
            // parsed, naming the replacement, in layout order.
            for &idx in column_indices {
                let field = action_layout[idx].1.to_lowercase();
                if let Some(replacement) = hares_types::removed_keys::removed_key(
                    hares_types::removed_keys::KeyScope::ControlSignal,
                    &field,
                ) {
                    return Err(format!("action key '{field}' was removed: {replacement}"));
                }
            }

            let kind = SignalKind::parse(signal_type)?;

            // Resolve each column to its field slot, keeping the lowest alias
            // rank (the legacy `.or_else` precedence) for the slot.
            let mut slots: BTreeMap<FieldSlot, (u8, usize)> = BTreeMap::new();
            for &idx in column_indices {
                let field = action_layout[idx].1.to_lowercase();
                if let Some((slot, rank)) = slot_for(kind, &field) {
                    slots
                        .entry(slot)
                        .and_modify(|winner| {
                            if rank < winner.0 {
                                *winner = (rank, idx);
                            }
                        })
                        .or_insert((rank, idx));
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
                return Err(
                    "ThermalSetpoint carries deadband_c but names no setpoint: the deadband \
                     applies only with a named setpoint, and the release form (no setpoint \
                     named) carries no deadband"
                        .to_string(),
                );
            }

            signals.push(CompiledSignal {
                equipment: Arc::clone(&target_names[equipment]),
                kind,
                fields: slots
                    .into_iter()
                    .map(|(slot, (_, idx))| (slot, idx))
                    .collect(),
            });
        }

        Ok(Self {
            columns,
            signals,
            layout: action_layout.to_vec(),
        })
    }

    /// The number of action columns.
    pub(crate) fn n_columns(&self) -> usize {
        self.columns.len()
    }

    /// The compiled columns in layout order.
    pub(crate) fn columns(&self) -> &[CompiledColumn] {
        &self.columns
    }

    /// The columns whose field is `deadband_c`, whose bounds Phase 1 checks
    /// against the dwelling's thermostat band.
    pub(crate) fn deadband_columns(&self) -> impl Iterator<Item = &CompiledColumn> {
        self.columns.iter().filter(|column| column.is_deadband)
    }

    /// The original layout.
    pub(crate) fn layout(&self) -> &[(String, String)] {
        &self.layout
    }

    /// Clamp each value of `row` to its column's bounds in place, returning
    /// how many values changed. The bounds are validated finite with
    /// `low <= high`, so the clamp cannot panic.
    pub(crate) fn clamp_row(&self, row: &mut [f64]) -> u64 {
        let mut clamped = 0u64;
        for (value, column) in row.iter_mut().zip(&self.columns) {
            let clipped = value.clamp(column.bounds.0, column.bounds.1);
            if clipped != *value {
                clamped += 1;
            }
            *value = clipped;
        }
        clamped
    }

    /// Build every compiled signal from an already-clamped row and hand each
    /// to `f` with its shared target name, in sorted equipment order. No
    /// per-call heap allocation: the signals are constructed on the stack.
    pub(crate) fn try_for_each_signal<E>(
        &self,
        row: &[f64],
        mut f: impl FnMut(&Arc<str>, ControlSignal) -> Result<(), E>,
    ) -> Result<(), E> {
        for signal in &self.signals {
            f(&signal.equipment, signal.build(row))?;
        }
        Ok(())
    }
}

/// One finite `(low, high)` pair with `low <= high` per layout column, so
/// clipping to it is defined.
fn validate_action_bounds(
    action_layout: &[(String, String)],
    action_bounds: &[(f64, f64)],
) -> Result<(), String> {
    if action_bounds.len() != action_layout.len() {
        return Err(format!(
            "action_bounds length ({}) must match action_layout length ({})",
            action_bounds.len(),
            action_layout.len(),
        ));
    }
    for ((equipment, field), &(low, high)) in action_layout.iter().zip(action_bounds) {
        let fault = if !low.is_finite() || !high.is_finite() {
            "not finite"
        } else if low > high {
            "low above high"
        } else {
            continue;
        };
        return Err(format!(
            "action_bounds for {equipment}.{field} are ({low}, {high}): {fault}"
        ));
    }
    Ok(())
}

/// Assert a built signal carries no NaN or infinite value. The Phase 1
/// finite screen refuses a non-finite raw action with a typed error; this is
/// the invariant check on the signal that screen produced.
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
            ..
        } => {
            check("active_power_w", *active_power_w);
            check_opt("reactive_power_var", *reactive_power_var);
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
        _ => {}
    }
}

/// The frozen action plan the RL batch step precompiles once per episode.
#[pyclass(name = "ActionPlan", frozen)]
pub struct PyActionPlan {
    pub(crate) plan: Arc<CompiledActionPlan>,
}

#[pymethods]
impl PyActionPlan {
    /// Compile `action_layout`, `signal_type_by_equipment` and
    /// `action_bounds` once, validating everything decidable without a
    /// dwelling. A duplicate field (including a case-variant duplicate), a
    /// removed action key, an unknown signal type, a `deadband_c` column with
    /// no setpoint, or a malformed bounds pair raises `ValueError`.
    #[new]
    pub fn new(
        action_layout: Vec<(String, String)>,
        signal_type_by_equipment: HashMap<String, String>,
        action_bounds: Vec<(f64, f64)>,
    ) -> PyResult<Self> {
        let plan =
            CompiledActionPlan::compile(&action_layout, &signal_type_by_equipment, &action_bounds)
                .map_err(PyValueError::new_err)?;
        Ok(Self {
            plan: Arc::new(plan),
        })
    }

    /// The number of action dimensions the plan holds.
    #[getter]
    fn n_actions(&self) -> usize {
        self.plan.n_columns()
    }

    /// The `(equipment, field)` columns, in layout order.
    #[getter]
    fn layout(&self) -> Vec<(String, String)> {
        self.plan.layout().to_vec()
    }

    fn __repr__(&self) -> String {
        format!("ActionPlan(n_actions={})", self.plan.n_columns())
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

    /// Compile one equipment's layout with all-broad bounds and build its
    /// single signal from `row`.
    fn build_one(kind: &str, fields: &[&str], row: &[f64]) -> Result<ControlSignal, String> {
        let layout = layout(
            &fields
                .iter()
                .map(|field| ("EQ", *field))
                .collect::<Vec<_>>(),
        );
        let bounds = vec![(-1.0e6, 1.0e6); fields.len()];
        let plan = CompiledActionPlan::compile(&layout, &signal_types(&[("EQ", kind)]), &bounds)?;
        let mut built = None;
        plan.try_for_each_signal(row, |_, signal| -> Result<(), String> {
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
        let plan = CompiledActionPlan::compile(
            &plan_layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .expect("the plan compiles");
        plan.try_for_each_signal(&[18.0, 20.0], |_, signal| -> Result<(), String> {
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
        let plan = CompiledActionPlan::compile(
            &plan_layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .expect("the plan compiles");
        plan.try_for_each_signal(&[20.0, 22.0], |_, signal| -> Result<(), String> {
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
        let err = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.contains("duplicate action layout entries"), "{err}");
    }

    #[test]
    fn an_exact_duplicate_field_is_refused() {
        let layout = layout(&[("EQ", "heat_c"), ("EQ", "heat_c")]);
        let err = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.contains("duplicate action layout entries"), "{err}");
    }

    /// The same field name on two equipment is not a duplicate.
    #[test]
    fn the_same_field_on_two_equipment_is_allowed() {
        let layout = layout(&[("A", "active_power_w"), ("B", "active_power_w")]);
        let plan = CompiledActionPlan::compile(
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
        let err = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "PowerSetpoint")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.contains("PowerSetpoint.active_power_w"), "{err}");
    }

    #[test]
    fn an_unknown_signal_type_is_refused() {
        let layout = layout(&[("EQ", "fraction")]);
        let err = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "UnknownSignal")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.contains("unsupported signal type"), "{err}");
    }

    #[test]
    fn a_missing_signal_type_mapping_is_refused() {
        let layout = layout(&[("EQ", "fraction")]);
        let err =
            CompiledActionPlan::compile(&layout, &HashMap::new(), &[(-1.0e6, 1.0e6)]).unwrap_err();
        assert!(err.contains("no signal type mapping"), "{err}");
    }

    #[test]
    fn a_deadband_without_a_setpoint_is_refused() {
        let layout = layout(&[("EQ", "deadband_c")]);
        let err = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-1.0e6, 1.0e6)],
        )
        .unwrap_err();
        assert!(err.contains("names no setpoint"), "{err}");
    }

    #[test]
    fn a_deadband_with_a_setpoint_compiles() {
        let layout = layout(&[("EQ", "deadband_c"), ("EQ", "heat_c")]);
        CompiledActionPlan::compile(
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
            let err = CompiledActionPlan::compile(
                &layout,
                &signal_types(&[("EQ", "ThermalSetpoint")]),
                &[(-50.0, 80.0), pair],
            )
            .unwrap_err();
            assert!(err.contains("EQ.cool_c"), "{err}");
            assert!(err.contains(reason), "{pair:?}: {err}");
        }
    }

    #[test]
    fn a_bounds_length_mismatch_is_refused() {
        let layout = layout(&[("EQ", "heat_c")]);
        let err =
            CompiledActionPlan::compile(&layout, &signal_types(&[("EQ", "ThermalSetpoint")]), &[])
                .unwrap_err();
        assert!(err.contains("action_bounds length"), "{err}");
    }

    /// The clamp counts only the values it changed and leaves in-bounds
    /// values untouched.
    #[test]
    fn clamp_row_counts_only_changed_values() {
        let layout = layout(&[("EQ", "heat_c"), ("EQ", "cool_c")]);
        let plan = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("EQ", "ThermalSetpoint")]),
            &[(-50.0, 80.0), (-50.0, 80.0)],
        )
        .unwrap();
        let mut row = [100.0, 24.0];
        assert_eq!(plan.clamp_row(&mut row), 1);
        assert_eq!(row, [80.0, 24.0]);
    }

    /// The deadband columns the plan exposes are exactly the `deadband_c`
    /// ones, whatever their casing.
    #[test]
    fn deadband_columns_are_the_deadband_fields() {
        let layout = layout(&[("EQ", "Deadband_C"), ("EQ", "heat_c")]);
        let plan = CompiledActionPlan::compile(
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
        let plan = CompiledActionPlan::compile(
            &layout,
            &signal_types(&[("Zeta", "LoadFraction"), ("Alpha", "LoadFraction")]),
            &[(-1.0e6, 1.0e6), (-1.0e6, 1.0e6)],
        )
        .unwrap();
        let mut names = Vec::new();
        plan.try_for_each_signal(&[1.0, 2.0], |equipment, _| -> Result<(), String> {
            names.push(equipment.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, ["Alpha", "Zeta"]);
    }
}
