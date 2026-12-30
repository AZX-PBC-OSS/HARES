//! Control signal dispatch and routing.

use std::sync::Arc;

use hares_types::{ControlSignal, EndUse};
use serde::{Deserialize, Serialize};

/// Number of priority tiers. Must match variant count of [`PriorityTier`].
pub const PRIORITY_TIER_COUNT: usize = 4;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[repr(u8)]
pub enum PriorityTier {
    #[default]
    Schedule = 0,
    UserOverride = 1,
    Grid = 2,
    Safety = 3,
}

impl PriorityTier {
    /// Returns the index into a tier-indexed array.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Constructs a `PriorityTier` from its index (0 = Schedule, 3 = Safety).
    ///
    /// # Panics
    ///
    /// Panics if `idx >= PRIORITY_TIER_COUNT`.
    #[inline]
    #[must_use]
    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => PriorityTier::Schedule,
            1 => PriorityTier::UserOverride,
            2 => PriorityTier::Grid,
            3 => PriorityTier::Safety,
            _ => panic!("invalid PriorityTier index"),
        }
    }
}

impl From<&ControlSignal> for PriorityTier {
    /// Centralised signal-to-tier mapping.
    ///
    /// Every `ControlSignal` variant is assigned to a default priority tier
    /// based on its domain semantics. This match is **exhaustive** — adding a
    /// new variant without an arm produces a compile error, enforcing explicit
    /// tier assignment at the point of definition.
    ///
    /// Actors that need a different tier for a specific signal (e.g. DR
    /// compliance raising everything to `Grid`) should override explicitly
    /// with a comment justifying the override.
    ///
    /// | Tier          | Signals                                                                 |
    /// |---------------|-------------------------------------------------------------------------|
    /// | Safety (3)    | (reserved — no signal maps here)                                        |
    /// | Grid (2)      | DemandResponse, CurtailmentPercent, ReactiveSetpoint, ReactiveModeRelease, PowerFactorSetpoint, InverterPriorityMode, PowerLimit |
    /// | UserOverride (1) | ThermalSetpoint, ZoneThermalSetpoint, HumiditySetpoint, ModeOverride, ModeOverrideRelease, ZoneModeOverride, ThermalSetpointDelta, ZoneThermalSetpointDelta |
    /// | Schedule (0)  | PowerSetpoint, ChargePowerLimit, SOCTarget, DutyCycle, LoadFraction, UsageMultiplier, GridConnect, SelfConsumption, ProtocolNative, IdealCapacity, IdealCapacityForZone, IdealCapacityModeOverride, EvPlugIn, EvDrive, EvAwayCharge, EvSetReadyBy, EvClearReadyBy, EventDelay, MaxCapacityFraction, NonHvacZoneInput |
    fn from(signal: &ControlSignal) -> Self {
        match signal {
            ControlSignal::ThermalSetpoint { .. }
            | ControlSignal::ZoneThermalSetpoint { .. }
            | ControlSignal::HumiditySetpoint { .. }
            | ControlSignal::ModeOverride { .. }
            | ControlSignal::ModeOverrideRelease
            | ControlSignal::ZoneModeOverride { .. }
            | ControlSignal::ThermalSetpointDelta { .. }
            | ControlSignal::ZoneThermalSetpointDelta { .. } => PriorityTier::UserOverride,

            ControlSignal::DemandResponse { .. }
            | ControlSignal::CurtailmentPercent { .. }
            | ControlSignal::ReactiveSetpoint { .. }
            | ControlSignal::ReactiveModeRelease
            | ControlSignal::PowerFactorSetpoint { .. }
            | ControlSignal::InverterPriorityMode { .. }
            | ControlSignal::PowerLimit { .. } => PriorityTier::Grid,

            ControlSignal::PowerSetpoint { .. }
            | ControlSignal::ChargePowerLimit { .. }
            | ControlSignal::SOCTarget { .. }
            | ControlSignal::DutyCycle { .. }
            | ControlSignal::LoadFraction { .. }
            | ControlSignal::GridConnect { .. }
            | ControlSignal::SelfConsumption { .. }
            | ControlSignal::ProtocolNative { .. }
            | ControlSignal::IdealCapacity { .. }
            | ControlSignal::IdealCapacityForZone(_)
            | ControlSignal::IdealCapacityModeOverride { .. }
            | ControlSignal::EvPlugIn { .. }
            | ControlSignal::EvDrive { .. }
            | ControlSignal::EvAwayCharge { .. }
            | ControlSignal::EvSetReadyBy { .. }
            | ControlSignal::EvClearReadyBy
            | ControlSignal::EventDelay { .. }
            | ControlSignal::MaxCapacityFraction { .. }
            | ControlSignal::NonHvacZoneInput { .. }
            | ControlSignal::UsageMultiplier { .. } => PriorityTier::Schedule,
        }
    }
}

/// Control dispatch target. Routing logic is implemented in `hares-core`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DispatchTarget {
    ByName(Arc<str>),
    ByEndUse(EndUse),
}

impl DispatchTarget {
    /// Returns true if two same-variant targets route to the same equipment.
    ///
    /// Used for priority-ledger checks in `drain_tiers`, where `ByEndUse` has
    /// already been expanded to `ByName`. This method compares references,
    /// zero-allocation.
    ///
    /// Does **not** account for `ByEndUse` expansion — cross-variant pairs
    /// always return `false`. Callers that operate on raw pre-expansion queue
    /// entries (same-tier conflict scans in `dispatch_into_observed` and the
    /// debug-mode invariant block in `drain_tiers`) must use a
    /// `targets_conflict()` helper that resolves `ByEndUse` against the
    /// equipment list to avoid missing mixed-variant conflicts.
    pub fn conflicts_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ByName(a), Self::ByName(b)) => a == b,
            _ => false,
        }
    }
}

/// One control dispatch request containing target and signal payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DispatchRequest {
    pub target: DispatchTarget,
    pub signal: ControlSignal,
    pub priority: PriorityTier,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ControlSignalConstructors;
    use hares_types::EndUse;

    #[test]
    fn dispatch_target_variant_construction() {
        // Both variants remain constructible — ByEndUse is an input-only convenience
        // that is expanded to ByName at queue time in dwelling/dispatcher.rs drain_tiers.
        let by_name = DispatchTarget::ByName(Arc::from("Battery #1"));
        let by_end_use = DispatchTarget::ByEndUse(EndUse::HVAC_HEATING);

        assert_eq!(by_name, DispatchTarget::ByName(Arc::from("Battery #1")));
        assert_eq!(by_end_use, DispatchTarget::ByEndUse(EndUse::HVAC_HEATING));
    }

    #[test]
    fn conflicts_with_custom_end_use() {
        // Custom end-use targets must expand through the drain_tiers path;
        // conflicts_with itself only compares ByName. Verify that ByName
        // comparisons detect conflicts for the same equipment name.
        let hpwh_by_name = DispatchTarget::ByName(Arc::from("heat_pump_water_heater"));
        let hpwh2_by_name = DispatchTarget::ByName(Arc::from("heat_pump_water_heater"));
        let ice_by_name = DispatchTarget::ByName(Arc::from("ice_storage"));

        assert!(hpwh_by_name.conflicts_with(&hpwh2_by_name));
        assert!(!hpwh_by_name.conflicts_with(&ice_by_name));
    }

    #[test]
    fn dispatch_request_by_name_round_trips_through_json() {
        let request = DispatchRequest {
            target: DispatchTarget::ByName(Arc::from("PV South")),
            signal: hares_types::ControlSignal::power_limit(2.5, Some(0.1)),
            priority: PriorityTier::Grid,
        };

        let json = serde_json::to_string(&request).expect("serialize dispatch request");
        let decoded: DispatchRequest =
            serde_json::from_str(&json).expect("deserialize dispatch request");
        assert_eq!(decoded, request);
    }

    #[test]
    fn dispatch_request_by_end_use_round_trips_through_json() {
        let request = DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::BATTERY),
            signal: hares_types::ControlSignal::power_setpoint(3.0, None),
            priority: PriorityTier::Schedule,
        };

        let json = serde_json::to_string(&request).expect("serialize dispatch request");
        let decoded: DispatchRequest =
            serde_json::from_str(&json).expect("deserialize dispatch request");
        assert_eq!(decoded, request);
    }

    #[test]
    fn priority_tier_ordering() {
        assert!(PriorityTier::Safety > PriorityTier::Grid);
        assert!(PriorityTier::Grid > PriorityTier::UserOverride);
        assert!(PriorityTier::UserOverride > PriorityTier::Schedule);
    }

    #[test]
    fn priority_tier_count_matches_variants() {
        assert_eq!(
            PRIORITY_TIER_COUNT, 4,
            "PRIORITY_TIER_COUNT must match PriorityTier variant count"
        );
    }

    #[test]
    fn priority_tier_index_returns_correct_value() {
        assert_eq!(PriorityTier::Schedule.index(), 0);
        assert_eq!(PriorityTier::UserOverride.index(), 1);
        assert_eq!(PriorityTier::Grid.index(), 2);
        assert_eq!(PriorityTier::Safety.index(), 3);
    }

    #[test]
    fn conflicts_with_same_name() {
        let a = DispatchTarget::ByName(Arc::from("HVAC"));
        let b = DispatchTarget::ByName(Arc::from("HVAC"));
        assert!(a.conflicts_with(&b));
    }

    #[test]
    fn conflicts_with_different_name() {
        let a = DispatchTarget::ByName(Arc::from("Battery"));
        let b = DispatchTarget::ByName(Arc::from("PV"));
        assert!(!a.conflicts_with(&b));
    }

    #[test]
    fn same_end_use_targets_conflict_when_both_by_name() {
        // Two ByName targets referring to the same equipment name conflict,
        // regardless of whether they originated from a ByEndUse expansion.
        let a = DispatchTarget::ByName(Arc::from("Battery #1"));
        let b = DispatchTarget::ByName(Arc::from("Battery #1"));
        assert!(a.conflicts_with(&b));
    }

    #[test]
    fn different_end_use_names_no_conflict() {
        let a = DispatchTarget::ByName(Arc::from("Battery #1"));
        let b = DispatchTarget::ByName(Arc::from("HVAC_Zone1"));
        assert!(!a.conflicts_with(&b));
    }

    #[test]
    fn custom_end_use_dispatch_request_round_trips_through_json() {
        let request = DispatchRequest {
            target: DispatchTarget::ByEndUse(EndUse::custom("vehicle_to_grid")),
            signal: hares_types::ControlSignal::power_setpoint(3.0, None),
            priority: PriorityTier::Grid,
        };

        let json = serde_json::to_string(&request)
            .expect("serialize dispatch request with custom end use");
        let decoded: DispatchRequest = serde_json::from_str(&json).expect("deserialize");

        match decoded.target {
            DispatchTarget::ByEndUse(end_use) => {
                assert_eq!(end_use.as_str(), "vehicle_to_grid");
                assert!(!end_use.is_standard());
            }
            _ => panic!("expected ByEndUse target"),
        }
        assert_eq!(decoded.priority, PriorityTier::Grid);
    }
}

#[cfg(test)]
mod tier_mapping_tests {
    use super::*;
    use crate::ControlSignalConstructors;
    use hares_types::{
        ControlSignal, DRLevel, EvConnectionState, IdealCapacityMode, IdealZoneCapacity,
        InverterPriority, OperatingMode, ProtocolId, ZoneId,
    };

    #[test]
    fn user_override_signals_map_to_user_override_tier() {
        let signals: [ControlSignal; 7] = [
            ControlSignal::thermal_setpoint(Some(20.0), Some(24.0), Some(1.0)),
            ControlSignal::humidity_setpoint(0.45, Some(0.30), Some(0.60)),
            ControlSignal::mode_override(OperatingMode::Off),
            ControlSignal::ThermalSetpointDelta {
                heating_delta_c: Some(2.0),
                cooling_delta_c: Some(-2.0),
            },
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(2),
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(2),
                heating_delta_c: Some(1.0),
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(2),
                mode: Some(OperatingMode::Cooling),
            },
        ];
        for s in &signals {
            assert_eq!(
                PriorityTier::from(s),
                PriorityTier::UserOverride,
                "signal {s:?} must map to UserOverride"
            );
        }
    }

    #[test]
    fn grid_signals_map_to_grid_tier() {
        let signals: [ControlSignal; 7] = [
            ControlSignal::demand_response(DRLevel::High, Some(3600.0)),
            ControlSignal::CurtailmentPercent { percent: 25.0 },
            ControlSignal::ReactiveSetpoint { var: 10.0 },
            ControlSignal::ReactiveModeRelease,
            ControlSignal::PowerFactorSetpoint { power_factor: 0.95 },
            ControlSignal::InverterPriorityMode {
                priority: InverterPriority::Watt,
            },
            ControlSignal::power_limit(5.0, Some(0.1)),
        ];
        for s in &signals {
            assert_eq!(
                PriorityTier::from(s),
                PriorityTier::Grid,
                "signal {s:?} must map to Grid"
            );
        }
    }

    #[test]
    fn schedule_signals_map_to_schedule_tier() {
        let signals: [ControlSignal; 20] = [
            ControlSignal::power_setpoint(3.0, None),
            ControlSignal::ChargePowerLimit {
                max_charge_w: Some(2500.0),
            },
            ControlSignal::soc_target(0.7, Some(0.2), Some(0.9)),
            ControlSignal::duty_cycle(0.5, Some(900.0), None),
            ControlSignal::load_fraction(0.8),
            ControlSignal::grid_connect(true),
            ControlSignal::self_consumption(true, false),
            ControlSignal::protocol_native(ProtocolId(1), vec![]),
            ControlSignal::IdealCapacity {
                capacity_w: 3500.0,
                degraded: false,
            },
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(2),
                capacity_w: 3500.0,
                degraded: false,
            }),
            ControlSignal::IdealCapacityModeOverride {
                mode: IdealCapacityMode::On,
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
            ControlSignal::usage_multiplier(2.0),
        ];
        for s in &signals {
            assert_eq!(
                PriorityTier::from(s),
                PriorityTier::Schedule,
                "signal {s:?} must map to Schedule"
            );
        }
    }

    #[test]
    fn every_variant_is_covered_by_the_tier_mapping() {
        // If this test compiles, the exhaustive match covers all variants.
        // We construct every variant to prove the match arms compile.
        let all: [ControlSignal; 35] = [
            ControlSignal::thermal_setpoint(Some(20.0), Some(24.0), Some(1.0)),
            ControlSignal::humidity_setpoint(0.45, Some(0.30), Some(0.60)),
            ControlSignal::power_setpoint(3.0, None),
            ControlSignal::power_limit(5.0, Some(0.1)),
            ControlSignal::ChargePowerLimit {
                max_charge_w: Some(2500.0),
            },
            ControlSignal::soc_target(0.7, Some(0.2), Some(0.9)),
            ControlSignal::mode_override(OperatingMode::Off),
            ControlSignal::ModeOverrideRelease,
            ControlSignal::duty_cycle(0.5, Some(900.0), None),
            ControlSignal::load_fraction(0.8),
            ControlSignal::grid_connect(true),
            ControlSignal::self_consumption(true, false),
            ControlSignal::demand_response(DRLevel::High, Some(3600.0)),
            ControlSignal::protocol_native(ProtocolId(1), vec![]),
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
                mode: IdealCapacityMode::On,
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
            ControlSignal::usage_multiplier(2.0),
            ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                zone: ZoneId(2),
                capacity_w: 3500.0,
                degraded: false,
            }),
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(2),
                heating_setpoint_c: Some(20.0),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            ControlSignal::ZoneThermalSetpointDelta {
                zone: ZoneId(2),
                heating_delta_c: Some(1.0),
                cooling_delta_c: None,
            },
            ControlSignal::ZoneModeOverride {
                zone: ZoneId(2),
                mode: Some(OperatingMode::Heating),
            },
        ];

        let mut tiers_seen = std::collections::HashSet::new();
        for s in &all {
            let tier = PriorityTier::from(s);
            tiers_seen.insert(tier);
        }
        assert!(
            tiers_seen.contains(&PriorityTier::Schedule),
            "at least one signal must map to Schedule"
        );
        assert!(
            tiers_seen.contains(&PriorityTier::UserOverride),
            "at least one signal must map to UserOverride"
        );
        assert!(
            tiers_seen.contains(&PriorityTier::Grid),
            "at least one signal must map to Grid"
        );

        // No signal maps to Safety — this tier is reserved for future use.
        assert!(
            !tiers_seen.contains(&PriorityTier::Safety),
            "no current signal should map to Safety"
        );

        assert_eq!(
            all.len(),
            35,
            "verify the array has exactly 35 elements, one per ControlSignal variant"
        );
    }

    #[test]
    fn safety_tier_is_highest_priority() {
        assert!(PriorityTier::Safety > PriorityTier::Grid);
        assert!(PriorityTier::Safety > PriorityTier::UserOverride);
        assert!(PriorityTier::Safety > PriorityTier::Schedule);
    }
}
