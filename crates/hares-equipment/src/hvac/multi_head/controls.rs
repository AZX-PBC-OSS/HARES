//! Mode arbitration and the 300 s reversal lock for the composite model.

use hares_types::OperatingMode;
use serde::{Deserialize, Serialize};

use super::config::ModePriority;

/// Outdoor unit operating state persisted across steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutdoorMode {
    /// Outdoor unit is off.
    #[default]
    Off,
    /// Heating cycle active.
    Heating,
    /// Cooling cycle active.
    Cooling,
}

impl OutdoorMode {
    /// Convert to the public [`OperatingMode`].
    #[must_use]
    pub fn as_operating_mode(self) -> OperatingMode {
        match self {
            Self::Off => OperatingMode::Off,
            Self::Heating => OperatingMode::Heating,
            Self::Cooling => OperatingMode::Cooling,
        }
    }

    /// Convert from a global or per-zone override mode.
    #[must_use]
    pub fn from_override(mode: OperatingMode) -> Self {
        match mode {
            OperatingMode::Heating
            | OperatingMode::HeatingHP
            | OperatingMode::HeatingER
            | OperatingMode::HeatingHPAndER
            | OperatingMode::BackupElement => Self::Heating,
            OperatingMode::Cooling => Self::Cooling,
            _ => Self::Off,
        }
    }

    /// The opposite active cycle, if this is an active mode.
    #[must_use]
    pub fn opposite(self) -> Option<Self> {
        match self {
            Self::Off => None,
            Self::Heating => Some(Self::Cooling),
            Self::Cooling => Some(Self::Heating),
        }
    }
}

/// Arbitration inputs for one step.
#[derive(Clone, Copy, Debug)]
pub struct ModeArbitrationInput<'a> {
    pub priority: &'a ModePriority,
    pub master_index: Option<usize>,
    pub heating_demands: &'a [f64],
    pub cooling_demands: &'a [f64],
}

/// Resolve the desired mode from the head demands and configured arbitration.
#[must_use]
pub fn arbitrate_mode(input: &ModeArbitrationInput<'_>) -> OutdoorMode {
    let n = input.heating_demands.len().min(input.cooling_demands.len());
    arbitrate_mode_with(input.priority, input.master_index, n, |index| {
        (input.heating_demands[index], input.cooling_demands[index])
    })
}

/// Shared allocation-free arbitration over a per-head demand source.
pub(crate) fn arbitrate_mode_with<F>(
    priority: &ModePriority,
    master_index: Option<usize>,
    n: usize,
    demand_at: F,
) -> OutdoorMode
where
    F: Fn(usize) -> (f64, f64),
{
    match priority {
        ModePriority::LoadPriority => {
            let mut total_heat = 0.0;
            let mut total_cool = 0.0;
            let mut first_calling = None;
            for index in 0..n {
                let (raw_heat, raw_cool) = demand_at(index);
                let heat = raw_heat.max(0.0);
                let cool = raw_cool.max(0.0);
                total_heat += heat;
                total_cool += cool;
                if first_calling.is_none() && (heat > 0.0 || cool > 0.0) {
                    first_calling = Some((heat, cool));
                }
            }
            if total_heat <= 0.0 && total_cool <= 0.0 {
                return OutdoorMode::Off;
            }
            if total_heat > total_cool {
                OutdoorMode::Heating
            } else if total_cool > total_heat {
                OutdoorMode::Cooling
            } else {
                first_calling.map_or(OutdoorMode::Off, |(heat, cool)| {
                    if heat >= cool {
                        OutdoorMode::Heating
                    } else {
                        OutdoorMode::Cooling
                    }
                })
            }
        }
        ModePriority::ZoneCountPriority => {
            let mut heat_count = 0usize;
            let mut cool_count = 0usize;
            let mut first_calling = None;
            for index in 0..n {
                let (raw_heat, raw_cool) = demand_at(index);
                let heat = raw_heat > 0.0;
                let cool = raw_cool > 0.0;
                if heat {
                    heat_count += 1;
                }
                if cool {
                    cool_count += 1;
                }
                if first_calling.is_none() && (heat || cool) {
                    first_calling = Some((heat, cool));
                }
            }
            if heat_count == 0 && cool_count == 0 {
                return OutdoorMode::Off;
            }
            match heat_count.cmp(&cool_count) {
                std::cmp::Ordering::Greater => OutdoorMode::Heating,
                std::cmp::Ordering::Less => OutdoorMode::Cooling,
                std::cmp::Ordering::Equal => {
                    first_calling.map_or(OutdoorMode::Off, |(heat, cool)| {
                        if heat && !cool {
                            OutdoorMode::Heating
                        } else if cool && !heat {
                            OutdoorMode::Cooling
                        } else if heat {
                            OutdoorMode::Heating
                        } else {
                            OutdoorMode::Off
                        }
                    })
                }
            }
        }
        ModePriority::MasterZone { .. } => {
            let Some(index) = master_index.filter(|index| *index < n) else {
                return OutdoorMode::Off;
            };
            let (raw_heat, raw_cool) = demand_at(index);
            let heat = raw_heat.max(0.0);
            let cool = raw_cool.max(0.0);
            if heat <= 0.0 && cool <= 0.0 {
                OutdoorMode::Off
            } else if heat >= cool {
                OutdoorMode::Heating
            } else {
                OutdoorMode::Cooling
            }
        }
    }
}

/// Result of applying the reversal lock to a desired mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeDecision {
    /// Mode that will run this step.
    pub mode: OutdoorMode,
    /// True when an actual Heating <-> Cooling reversal commits this step.
    pub reversal_committed: bool,
}

/// Apply the reversal lock policy.
///
/// `elapsed_since_reversal_s` is the committed timer before this step. The
/// caller advances the timer once in `step()` and resets it to zero when
/// `reversal_committed` is true.
#[must_use]
pub fn apply_reversal_lock(
    desired: OutdoorMode,
    active_mode: OutdoorMode,
    last_non_off_mode: Option<OutdoorMode>,
    elapsed_since_reversal_s: f64,
    min_mode_switch_time_s: f64,
    last_mode_has_demand: bool,
) -> ModeDecision {
    if desired == OutdoorMode::Off {
        return ModeDecision {
            mode: OutdoorMode::Off,
            reversal_committed: false,
        };
    }
    if desired == active_mode {
        return ModeDecision {
            mode: desired,
            reversal_committed: false,
        };
    }
    if last_non_off_mode.is_none() || last_non_off_mode == Some(desired) {
        return ModeDecision {
            mode: desired,
            reversal_committed: false,
        };
    }
    // Opposite mode requested after a previous non-off mode.
    let lock_active =
        min_mode_switch_time_s > 0.0 && elapsed_since_reversal_s < min_mode_switch_time_s;
    if !lock_active {
        return ModeDecision {
            mode: desired,
            reversal_committed: true,
        };
    }
    if last_mode_has_demand {
        ModeDecision {
            mode: last_non_off_mode.unwrap_or(OutdoorMode::Off),
            reversal_committed: false,
        }
    } else {
        ModeDecision {
            mode: OutdoorMode::Off,
            reversal_committed: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_priority_and_zone_count_tie_breaks_use_the_lowest_head() {
        let heat = [500.0, 0.0];
        let cool = [500.0, 0.0];
        let input = ModeArbitrationInput {
            priority: &ModePriority::LoadPriority,
            master_index: None,
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Heating);

        let heat = [0.0, 0.0];
        let cool = [0.0, 0.0];
        let input = ModeArbitrationInput {
            priority: &ModePriority::LoadPriority,
            master_index: None,
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Off);

        let heat = [0.0, 100.0];
        let cool = [800.0, 0.0];
        let input = ModeArbitrationInput {
            priority: &ModePriority::ZoneCountPriority,
            master_index: None,
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        // Equal head counts tie to the lowest canonical calling head (cooling).
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Cooling);
        let heat = [100.0, 100.0, 0.0];
        let cool = [800.0, 0.0, 0.0];
        let input = ModeArbitrationInput {
            priority: &ModePriority::ZoneCountPriority,
            master_index: None,
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Heating);
    }

    #[test]
    fn master_zone_zero_demand_selects_off() {
        let heat = [0.0, 5000.0];
        let cool = [0.0, 0.0];
        let priority = ModePriority::MasterZone {
            master_head_id: "master".to_string(),
        };
        let input = ModeArbitrationInput {
            priority: &priority,
            master_index: Some(0),
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Off);
        let input = ModeArbitrationInput {
            priority: &priority,
            master_index: Some(1),
            heating_demands: &heat,
            cooling_demands: &cool,
        };
        assert_eq!(arbitrate_mode(&input), OutdoorMode::Heating);
    }

    #[test]
    fn reversal_lock_persists_across_off_and_holds_off_without_old_demand() {
        // 300 s lock: an immediate opposite request holds off.
        let decision = apply_reversal_lock(
            OutdoorMode::Cooling,
            OutdoorMode::Heating,
            Some(OutdoorMode::Heating),
            100.0,
            300.0,
            false,
        );
        assert_eq!(
            decision,
            ModeDecision {
                mode: OutdoorMode::Off,
                reversal_committed: false
            }
        );
        // An intervening Off step does not reset elapsed; still locked.
        let decision = apply_reversal_lock(
            OutdoorMode::Cooling,
            OutdoorMode::Off,
            Some(OutdoorMode::Heating),
            200.0,
            300.0,
            false,
        );
        assert_eq!(decision.mode, OutdoorMode::Off);
        assert!(!decision.reversal_committed);
        // Demand remaining in the previous mode holds that mode instead.
        let decision = apply_reversal_lock(
            OutdoorMode::Cooling,
            OutdoorMode::Off,
            Some(OutdoorMode::Heating),
            200.0,
            300.0,
            true,
        );
        assert_eq!(decision.mode, OutdoorMode::Heating);
        // At/after the lock the reversal commits and resets the timer.
        let decision = apply_reversal_lock(
            OutdoorMode::Cooling,
            OutdoorMode::Off,
            Some(OutdoorMode::Heating),
            300.0,
            300.0,
            false,
        );
        assert_eq!(decision.mode, OutdoorMode::Cooling);
        assert!(decision.reversal_committed);
        // Zero lock disables it immediately.
        let decision = apply_reversal_lock(
            OutdoorMode::Cooling,
            OutdoorMode::Heating,
            Some(OutdoorMode::Heating),
            0.0,
            0.0,
            true,
        );
        assert!(decision.reversal_committed);
        assert_eq!(decision.mode, OutdoorMode::Cooling);
    }
}
