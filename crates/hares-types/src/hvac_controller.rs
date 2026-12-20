//! Persistent HVAC controller capability metadata and live update model.
//!
//! The metadata records what the dwelling knows about a thermostat-owning
//! unit's connectivity, line-voltage wiring, and remote demand-response
//! addressability. Every persisted type here uses plain derived serde with no
//! field-level default or skip attributes, so it round-trips through postcard
//! and any other self-describing or non-self-describing codec without
//! depending on schema evolution hooks.

use serde::{Deserialize, Serialize};

use crate::HaresError;

/// Whether the dwelling knows the unit is reachable by a utility demand-response
/// program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RemoteDrAddressability {
    /// No explicit declaration; legacy units remain eligible for DR events.
    #[default]
    Unspecified,
    /// The unit is explicitly enrolled in remote demand response.
    Addressable,
    /// The unit is explicitly not remote demand-response addressable.
    NotAddressable,
}

/// The line-voltage wiring class of the thermostat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HvacControllerWiring {
    /// No explicit declaration; never inferred from the equipment class.
    #[default]
    Unspecified,
    /// A low-voltage (24 V class) thermostat.
    LowVoltage,
    /// A line-voltage thermostat.
    LineVoltage,
}

/// Connectivity and remote DR addressability state.
///
/// Makes `Conventional + Addressable` unrepresentable by construction: a
/// conventional thermostat carries no remote DR addressability field, so an
/// update asking for one is rejected rather than stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HvacControllerConnectivity {
    /// Connectivity is not declared, with any explicit DR addressability.
    Unspecified {
        /// Remote DR addressability declared alongside an unspecified
        /// connectivity.
        remote_dr_addressable: RemoteDrAddressability,
    },
    /// A conventional thermostat, which is never remote DR addressable.
    Conventional,
    /// A smart thermostat with any explicit DR addressability.
    Smart {
        /// Remote DR addressability declared for the smart thermostat.
        remote_dr_addressable: RemoteDrAddressability,
    },
}

impl Default for HvacControllerConnectivity {
    fn default() -> Self {
        Self::Unspecified {
            remote_dr_addressable: RemoteDrAddressability::Unspecified,
        }
    }
}

/// The persistent HVAC controller capability metadata stored per unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HvacControllerMetadata {
    connectivity: HvacControllerConnectivity,
    wiring: HvacControllerWiring,
}

impl HvacControllerMetadata {
    /// Builds metadata from its connectivity and wiring parts.
    #[must_use]
    pub const fn new(
        connectivity: HvacControllerConnectivity,
        wiring: HvacControllerWiring,
    ) -> Self {
        Self {
            connectivity,
            wiring,
        }
    }

    /// The declared connectivity and nested remote DR addressability.
    #[must_use]
    pub const fn connectivity(&self) -> HvacControllerConnectivity {
        self.connectivity
    }

    /// The declared thermostat wiring class.
    #[must_use]
    pub const fn wiring(&self) -> HvacControllerWiring {
        self.wiring
    }

    /// The effective remote DR addressability: a conventional thermostat is
    /// always [`RemoteDrAddressability::NotAddressable`].
    #[must_use]
    pub const fn remote_dr_addressability(&self) -> RemoteDrAddressability {
        match self.connectivity {
            HvacControllerConnectivity::Unspecified {
                remote_dr_addressable,
            }
            | HvacControllerConnectivity::Smart {
                remote_dr_addressable,
            } => remote_dr_addressable,
            HvacControllerConnectivity::Conventional => RemoteDrAddressability::NotAddressable,
        }
    }

    /// The three-state smart thermostat declaration: `None` when unspecified,
    /// `Some(false)` for a conventional thermostat, `Some(true)` for a smart
    /// thermostat.
    #[must_use]
    pub const fn smart_thermostat(&self) -> Option<bool> {
        match self.connectivity {
            HvacControllerConnectivity::Unspecified { .. } => None,
            HvacControllerConnectivity::Conventional => Some(false),
            HvacControllerConnectivity::Smart { .. } => Some(true),
        }
    }

    /// The three-state line-voltage controller declaration: `None` when
    /// unspecified, `Some(false)` for low voltage, `Some(true)` for line
    /// voltage.
    #[must_use]
    pub const fn line_voltage_controller(&self) -> Option<bool> {
        match self.wiring {
            HvacControllerWiring::Unspecified => None,
            HvacControllerWiring::LowVoltage => Some(false),
            HvacControllerWiring::LineVoltage => Some(true),
        }
    }

    /// The three-state remote DR addressability declaration: `None` when
    /// unspecified, `Some(true)` when addressable, `Some(false)` when not
    /// addressable.
    #[must_use]
    pub const fn remote_dr_addressable(&self) -> Option<bool> {
        match self.remote_dr_addressability() {
            RemoteDrAddressability::Unspecified => None,
            RemoteDrAddressability::Addressable => Some(true),
            RemoteDrAddressability::NotAddressable => Some(false),
        }
    }

    /// Whether an active demand-response curtailment may be applied to this
    /// unit. Legacy `Unspecified` units accept DR; only an explicit
    /// `NotAddressable` (including every conventional thermostat) blocks it.
    #[must_use]
    pub const fn accepts_remote_dr(&self) -> bool {
        !matches!(
            self.remote_dr_addressability(),
            RemoteDrAddressability::NotAddressable
        )
    }

    /// Rejects metadata that declares remote DR addressability on a unit
    /// whose static capabilities lack demand response.
    pub fn validate_remote_dr_support(&self, supports_remote_dr: bool) -> Result<(), HaresError> {
        if !supports_remote_dr
            && self.remote_dr_addressability() == RemoteDrAddressability::Addressable
        {
            return Err(HaresError::Control(
                "remote DR addressability requires the equipment to declare \
                 ControlCapabilities::DEMAND_RESPONSE"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// A live controller read-back: the persistent metadata plus the configured
/// switching band derived from the unit's thermostat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedHvacController {
    metadata: HvacControllerMetadata,
    deadband_precision_c: f64,
}

impl ResolvedHvacController {
    /// Builds a resolved controller from validated parts.
    #[must_use]
    pub const fn new(metadata: HvacControllerMetadata, deadband_precision_c: f64) -> Self {
        Self {
            metadata,
            deadband_precision_c,
        }
    }

    /// The persistent controller metadata.
    #[must_use]
    pub const fn metadata(&self) -> HvacControllerMetadata {
        self.metadata
    }

    /// The configured switching band [°C] the thermostat restores when no
    /// explicit event band is active.
    #[must_use]
    pub const fn deadband_precision_c(&self) -> f64 {
        self.deadband_precision_c
    }

    /// The declared connectivity and nested remote DR addressability.
    #[must_use]
    pub const fn connectivity(&self) -> HvacControllerConnectivity {
        self.metadata.connectivity()
    }

    /// The declared thermostat wiring class.
    #[must_use]
    pub const fn wiring(&self) -> HvacControllerWiring {
        self.metadata.wiring()
    }

    /// The effective remote DR addressability.
    #[must_use]
    pub const fn remote_dr_addressability(&self) -> RemoteDrAddressability {
        self.metadata.remote_dr_addressability()
    }

    /// The three-state smart thermostat declaration.
    #[must_use]
    pub const fn smart_thermostat(&self) -> Option<bool> {
        self.metadata.smart_thermostat()
    }

    /// The three-state line-voltage controller declaration.
    #[must_use]
    pub const fn line_voltage_controller(&self) -> Option<bool> {
        self.metadata.line_voltage_controller()
    }

    /// The three-state remote DR addressability declaration.
    #[must_use]
    pub const fn remote_dr_addressable(&self) -> Option<bool> {
        self.metadata.remote_dr_addressable()
    }

    /// Whether an active demand-response curtailment may be applied to this
    /// unit.
    #[must_use]
    pub const fn accepts_remote_dr(&self) -> bool {
        self.metadata.accepts_remote_dr()
    }

    /// Applies a controller update without inventing defaults, returning the
    /// resolved controller the update produces.
    ///
    /// Every check runs before the result is built:
    /// - an empty update is rejected;
    /// - `Conventional` with explicit `Addressable` remote DR is rejected;
    /// - upgrading `Conventional` to `Smart` without naming
    ///   `remote_dr_addressable` yields `Smart { NotAddressable }` rather
    ///   than silently enrolling the home in utility DR;
    /// - remote-only updates apply to `Unspecified` and `Smart` and reject
    ///   `Conventional` with `remote_dr_addressable = Some(true)`;
    /// - declaring (or preserving) `Addressable` on a unit without static
    ///   demand-response capability is rejected;
    /// - `deadband_precision_c` must be finite and non-negative. The owning
    ///   thermostat validates its class range and setpoint-gap constraint.
    ///
    /// # Errors
    ///
    /// [`HaresError::Control`] for an empty update, an unrepresentable
    /// connectivity/addressability combination, positive addressability on a
    /// unit without demand-response capability, or a non-finite or negative
    /// deadband precision.
    pub fn try_update(
        &self,
        update: HvacControllerUpdate,
        supports_remote_dr: bool,
    ) -> Result<Self, HaresError> {
        if update.is_empty() {
            return Err(HaresError::Control(
                "an HVAC controller update must set at least one capability".to_string(),
            ));
        }

        let current = self.metadata;
        let target_smart = match update.smart_thermostat {
            Some(smart) => Some(smart),
            None => current.smart_thermostat(),
        };
        let connectivity = match target_smart {
            Some(false) => {
                if update.remote_dr_addressable == Some(true) {
                    return Err(HaresError::Control(
                        "a conventional thermostat cannot be remote DR addressable".to_string(),
                    ));
                }
                HvacControllerConnectivity::Conventional
            }
            None => HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: update.remote_dr_addressable.map_or(
                    current.remote_dr_addressability(),
                    |addressable| {
                        if addressable {
                            RemoteDrAddressability::Addressable
                        } else {
                            RemoteDrAddressability::NotAddressable
                        }
                    },
                ),
            },
            Some(true) => HvacControllerConnectivity::Smart {
                remote_dr_addressable: update.remote_dr_addressable.map_or(
                    current.remote_dr_addressability(),
                    |addressable| {
                        if addressable {
                            RemoteDrAddressability::Addressable
                        } else {
                            RemoteDrAddressability::NotAddressable
                        }
                    },
                ),
            },
        };
        let wiring = match update.line_voltage_controller {
            Some(true) => HvacControllerWiring::LineVoltage,
            Some(false) => HvacControllerWiring::LowVoltage,
            None => current.wiring(),
        };
        let metadata = HvacControllerMetadata::new(connectivity, wiring);
        metadata.validate_remote_dr_support(supports_remote_dr)?;

        let deadband_precision_c = match update.deadband_precision_c {
            Some(value) if !value.is_finite() || value < 0.0 => {
                return Err(HaresError::Control(format!(
                    "deadband_precision_c must be finite and non-negative, got {value}"
                )));
            }
            Some(value) => value,
            None => self.deadband_precision_c,
        };

        Ok(Self {
            metadata,
            deadband_precision_c,
        })
    }
}

/// The persistent controller snapshot stored inside an HVAC equipment
/// checkpoint: the controller metadata and the configured switching band.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HvacControllerSnapshot {
    metadata: HvacControllerMetadata,
    configured_hysteresis_c: f64,
}

impl HvacControllerSnapshot {
    /// Builds a snapshot from its persisted parts.
    #[must_use]
    pub const fn new(metadata: HvacControllerMetadata, configured_hysteresis_c: f64) -> Self {
        Self {
            metadata,
            configured_hysteresis_c,
        }
    }

    /// The persisted controller metadata.
    #[must_use]
    pub const fn metadata(&self) -> HvacControllerMetadata {
        self.metadata
    }

    /// The persisted configured switching band [°C].
    #[must_use]
    pub const fn configured_hysteresis_c(&self) -> f64 {
        self.configured_hysteresis_c
    }
}

/// A live HVAC controller capability update: each field is optional and
/// independent, and an update with every field unset is rejected.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HvacControllerUpdate {
    /// `Some(true)` selects a smart thermostat, `Some(false)` a conventional
    /// thermostat, and `None` leaves connectivity unchanged.
    pub smart_thermostat: Option<bool>,
    /// `Some(true)` selects a line-voltage controller, `Some(false)` a
    /// low-voltage controller, and `None` leaves wiring unchanged.
    pub line_voltage_controller: Option<bool>,
    /// The new configured switching band [°C].
    pub deadband_precision_c: Option<f64>,
    /// `Some(true)` declares remote DR addressability, `Some(false)` declares
    /// the unit not addressable, and `None` leaves it unchanged.
    pub remote_dr_addressable: Option<bool>,
}

impl HvacControllerUpdate {
    /// True when the update asks for no change.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.smart_thermostat.is_none()
            && self.line_voltage_controller.is_none()
            && self.deadband_precision_c.is_none()
            && self.remote_dr_addressable.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(
        connectivity: HvacControllerConnectivity,
        wiring: HvacControllerWiring,
    ) -> ResolvedHvacController {
        ResolvedHvacController::new(HvacControllerMetadata::new(connectivity, wiring), 1.0)
    }

    fn default_resolved() -> ResolvedHvacController {
        resolved(
            HvacControllerConnectivity::default(),
            HvacControllerWiring::default(),
        )
    }

    #[test]
    fn empty_update_is_rejected_before_any_state_resolution() {
        let err = default_resolved()
            .try_update(HvacControllerUpdate::default(), true)
            .expect_err("an empty update must be rejected");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
    }

    #[test]
    fn accessors_reflect_every_connectivity_and_wiring_state() {
        let unspecified = default_resolved();
        assert_eq!(
            unspecified.connectivity(),
            HvacControllerConnectivity::default()
        );
        assert_eq!(unspecified.smart_thermostat(), None);
        assert_eq!(unspecified.line_voltage_controller(), None);
        assert_eq!(
            unspecified.remote_dr_addressability(),
            RemoteDrAddressability::Unspecified
        );
        assert_eq!(unspecified.remote_dr_addressable(), None);
        assert!(unspecified.accepts_remote_dr());

        let conventional = resolved(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::LowVoltage,
        );
        assert_eq!(conventional.smart_thermostat(), Some(false));
        assert_eq!(conventional.line_voltage_controller(), Some(false));
        assert_eq!(
            conventional.remote_dr_addressability(),
            RemoteDrAddressability::NotAddressable
        );
        assert_eq!(conventional.remote_dr_addressable(), Some(false));
        assert!(!conventional.accepts_remote_dr());

        let smart_addressable = resolved(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::LineVoltage,
        );
        assert_eq!(smart_addressable.smart_thermostat(), Some(true));
        assert_eq!(smart_addressable.line_voltage_controller(), Some(true));
        assert_eq!(smart_addressable.remote_dr_addressable(), Some(true));
        assert!(smart_addressable.accepts_remote_dr());

        let smart_not_addressable = resolved(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable,
            },
            HvacControllerWiring::Unspecified,
        );
        assert_eq!(smart_not_addressable.remote_dr_addressable(), Some(false));
        assert!(!smart_not_addressable.accepts_remote_dr());

        let unspecified_addressable = resolved(
            HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::Unspecified,
        );
        assert_eq!(unspecified_addressable.smart_thermostat(), None);
        assert_eq!(unspecified_addressable.remote_dr_addressable(), Some(true));
        assert!(unspecified_addressable.accepts_remote_dr());
    }

    #[test]
    fn conventional_cannot_be_combined_with_remote_addressability() {
        let conventional = resolved(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        for update in [
            HvacControllerUpdate {
                smart_thermostat: Some(false),
                remote_dr_addressable: Some(true),
                ..HvacControllerUpdate::default()
            },
            HvacControllerUpdate {
                remote_dr_addressable: Some(true),
                ..HvacControllerUpdate::default()
            },
            HvacControllerUpdate {
                smart_thermostat: Some(false),
                ..HvacControllerUpdate::default()
            },
        ] {
            let result = conventional.try_update(update, true);
            if update.remote_dr_addressable == Some(true) {
                let err = result.expect_err("Conventional + Addressable is unrepresentable");
                assert!(matches!(err, HaresError::Control(_)), "{err:?}");
            } else {
                assert_eq!(
                    result
                        .expect("conventional stays conventional")
                        .connectivity(),
                    HvacControllerConnectivity::Conventional
                );
            }
        }
    }

    #[test]
    fn upgrading_conventional_to_smart_without_addressability_yields_not_addressable() {
        let conventional = resolved(
            HvacControllerConnectivity::Conventional,
            HvacControllerWiring::Unspecified,
        );
        let updated = conventional
            .try_update(
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("conventional upgrades to smart");
        assert_eq!(
            updated.connectivity(),
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable
            }
        );
        assert!(!updated.accepts_remote_dr());
    }

    #[test]
    fn smart_upgrade_and_remote_only_updates_apply_to_the_supported_connectivities() {
        let from_unspecified = default_resolved()
            .try_update(
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("unspecified upgrades to smart");
        assert_eq!(
            from_unspecified.connectivity(),
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Unspecified
            }
        );

        let unspecified_remote = default_resolved()
            .try_update(
                HvacControllerUpdate {
                    remote_dr_addressable: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("remote-only update applies to unspecified");
        assert_eq!(
            unspecified_remote.connectivity(),
            HvacControllerConnectivity::Unspecified {
                remote_dr_addressable: RemoteDrAddressability::Addressable
            }
        );

        let smart_remote = resolved(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::Unspecified,
        )
        .try_update(
            HvacControllerUpdate {
                remote_dr_addressable: Some(false),
                ..HvacControllerUpdate::default()
            },
            true,
        )
        .expect("remote-only update applies to smart");
        assert_eq!(
            smart_remote.connectivity(),
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::NotAddressable
            }
        );

        let smart_keeps_addressable = resolved(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::Unspecified,
        )
        .try_update(
            HvacControllerUpdate {
                smart_thermostat: Some(true),
                ..HvacControllerUpdate::default()
            },
            true,
        )
        .expect("smart update preserves nested remote state");
        assert_eq!(
            smart_keeps_addressable.remote_dr_addressability(),
            RemoteDrAddressability::Addressable
        );

        let downgraded = smart_keeps_addressable
            .try_update(
                HvacControllerUpdate {
                    smart_thermostat: Some(false),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("smart downgrades to conventional");
        assert_eq!(
            downgraded.connectivity(),
            HvacControllerConnectivity::Conventional
        );
    }

    #[test]
    fn explicit_addressability_is_rejected_without_static_dr_capability() {
        for update in [
            HvacControllerUpdate {
                remote_dr_addressable: Some(true),
                ..HvacControllerUpdate::default()
            },
            HvacControllerUpdate {
                smart_thermostat: Some(true),
                remote_dr_addressable: Some(true),
                ..HvacControllerUpdate::default()
            },
        ] {
            let err = default_resolved()
                .try_update(update, false)
                .expect_err("a unit without DEMAND_RESPONSE cannot become addressable");
            assert!(matches!(err, HaresError::Control(_)), "{err:?}");
        }

        let not_addressable = default_resolved()
            .try_update(
                HvacControllerUpdate {
                    remote_dr_addressable: Some(false),
                    ..HvacControllerUpdate::default()
                },
                false,
            )
            .expect("explicit non-addressability needs no DR capability");
        assert_eq!(not_addressable.remote_dr_addressable(), Some(false));

        let preserved = resolved(
            HvacControllerConnectivity::Smart {
                remote_dr_addressable: RemoteDrAddressability::Addressable,
            },
            HvacControllerWiring::Unspecified,
        );
        let err = preserved
            .try_update(
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    ..HvacControllerUpdate::default()
                },
                false,
            )
            .expect_err("preserving addressability still requires DR capability");
        assert!(matches!(err, HaresError::Control(_)), "{err:?}");
    }

    #[test]
    fn wiring_is_orthogonal_to_connectivity_and_updates_independently() {
        let wiring_only = default_resolved()
            .try_update(
                HvacControllerUpdate {
                    line_voltage_controller: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("wiring-only update applies");
        assert_eq!(wiring_only.line_voltage_controller(), Some(true));
        assert_eq!(
            wiring_only.connectivity(),
            HvacControllerConnectivity::default()
        );
        assert_eq!(wiring_only.smart_thermostat(), None);

        let connectivity_only = wiring_only
            .try_update(
                HvacControllerUpdate {
                    smart_thermostat: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("connectivity-only update applies");
        assert_eq!(
            connectivity_only.wiring(),
            HvacControllerWiring::LineVoltage
        );
        assert_eq!(connectivity_only.smart_thermostat(), Some(true));

        let low_voltage = connectivity_only
            .try_update(
                HvacControllerUpdate {
                    line_voltage_controller: Some(false),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("wiring toggles to low voltage");
        assert_eq!(low_voltage.wiring(), HvacControllerWiring::LowVoltage);
        assert_eq!(low_voltage.smart_thermostat(), Some(true));
    }

    #[test]
    fn deadband_precision_updates_and_rejects_invalid_values() {
        let updated = default_resolved()
            .try_update(
                HvacControllerUpdate {
                    deadband_precision_c: Some(2.0),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("a finite non-negative band is accepted");
        assert_eq!(updated.deadband_precision_c(), 2.0);

        let preserved = updated
            .try_update(
                HvacControllerUpdate {
                    line_voltage_controller: Some(true),
                    ..HvacControllerUpdate::default()
                },
                true,
            )
            .expect("an update that omits the band preserves it");
        assert_eq!(preserved.deadband_precision_c(), 2.0);

        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
            let err = default_resolved()
                .try_update(
                    HvacControllerUpdate {
                        deadband_precision_c: Some(invalid),
                        ..HvacControllerUpdate::default()
                    },
                    true,
                )
                .expect_err("a non-finite or negative band must be rejected");
            assert!(matches!(err, HaresError::Control(_)), "{invalid}: {err:?}");
        }
    }

    #[test]
    fn persisted_controller_types_round_trip_through_postcard() {
        let metadata_cases = [
            HvacControllerMetadata::default(),
            HvacControllerMetadata::new(
                HvacControllerConnectivity::Conventional,
                HvacControllerWiring::LowVoltage,
            ),
            HvacControllerMetadata::new(
                HvacControllerConnectivity::Smart {
                    remote_dr_addressable: RemoteDrAddressability::Addressable,
                },
                HvacControllerWiring::LineVoltage,
            ),
            HvacControllerMetadata::new(
                HvacControllerConnectivity::Unspecified {
                    remote_dr_addressable: RemoteDrAddressability::NotAddressable,
                },
                HvacControllerWiring::Unspecified,
            ),
        ];
        for metadata in metadata_cases {
            let encoded = postcard::to_allocvec(&metadata).expect("postcard serialize metadata");
            let decoded: HvacControllerMetadata =
                postcard::from_bytes(&encoded).expect("postcard deserialize metadata");
            assert_eq!(decoded, metadata);
        }

        for snapshot in [
            HvacControllerSnapshot::new(HvacControllerMetadata::default(), 1.0),
            HvacControllerSnapshot::new(
                HvacControllerMetadata::new(
                    HvacControllerConnectivity::Smart {
                        remote_dr_addressable: RemoteDrAddressability::Addressable,
                    },
                    HvacControllerWiring::LineVoltage,
                ),
                0.75,
            ),
        ] {
            let encoded = postcard::to_allocvec(&snapshot).expect("postcard serialize snapshot");
            let decoded: HvacControllerSnapshot =
                postcard::from_bytes(&encoded).expect("postcard deserialize snapshot");
            assert_eq!(decoded, snapshot);
        }

        let encoded = postcard::to_allocvec(&HvacControllerWiring::LineVoltage)
            .expect("postcard serialize wiring");
        let decoded: HvacControllerWiring =
            postcard::from_bytes(&encoded).expect("postcard deserialize wiring");
        assert_eq!(decoded, HvacControllerWiring::LineVoltage);
    }
}
