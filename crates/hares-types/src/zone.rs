//! Canonical thermal zone identity and inter-zone exchange payloads.
//!
//! Every modelled thermal zone is identified by a stable [`ZoneKey`] plus its
//! [`SpaceKind`] and [`Conditioning`] classification. Envelope boundaries name
//! their endpoints with [`ZoneRef`], which distinguishes a modelled zone from
//! the outdoor, ground, and adiabatic boundary conditions without overloading
//! a construction lookup key.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ZoneId;

/// Stable, case-sensitive identifier of a modelled thermal zone.
///
/// Legacy HPXML inputs without explicit zone declarations use the stable keys
/// `"conditioned"`, `"attic"`, `"garage"`, and `"foundation"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ZoneKey(pub String);

impl ZoneKey {
    /// The key's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ZoneKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for ZoneKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ZoneKey {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// The physical kind of space a modelled thermal zone represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceKind {
    Indoor,
    Attic,
    Garage,
    Foundation,
}

/// Whether a modelled zone is served by space conditioning equipment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conditioning {
    Conditioned,
    Unconditioned,
}

/// One endpoint of an envelope boundary.
///
/// `Modelled` names a concrete zone through its canonical [`ZoneKey`]; the
/// remaining variants are the non-modelled boundary conditions. `Other` exists
/// only to carry unrecognised input text to the assembly boundary, where it
/// fails closed with zone and boundary context instead of acquiring a silent
/// fallback meaning.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ZoneRef {
    Modelled(ZoneKey),
    Outdoor,
    Ground,
    Adiabatic,
    Other(String),
}

impl ZoneRef {
    /// A reference to the modelled zone named by `key`.
    #[must_use]
    pub fn modelled(key: impl Into<ZoneKey>) -> Self {
        Self::Modelled(key.into())
    }

    /// The modelled zone key, or `None` for a boundary condition or
    /// unrecognised endpoint.
    #[must_use]
    pub fn as_modelled_key(&self) -> Option<&ZoneKey> {
        match self {
            Self::Modelled(key) => Some(key),
            Self::Outdoor | Self::Ground | Self::Adiabatic | Self::Other(_) => None,
        }
    }

    /// Whether this reference names the modelled zone with exactly `key`.
    #[must_use]
    pub fn is_modelled(&self, key: &str) -> bool {
        matches!(self, Self::Modelled(modelled) if modelled.0 == key)
    }
}

impl fmt::Display for ZoneRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Modelled(key) => write!(f, "zone '{key}'"),
            Self::Outdoor => f.write_str("outdoor"),
            Self::Ground => f.write_str("ground"),
            Self::Adiabatic => f.write_str("adiabatic"),
            Self::Other(raw) => write!(f, "unrecognised zone '{raw}'"),
        }
    }
}

/// One explicit runtime occupancy assignment: the zone that receives the
/// share of the dwelling's scheduled occupants and the schedule column the
/// fraction comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OccupancyAssignment {
    pub zone_id: ZoneId,
    pub schedule_column: usize,
    pub share: f64,
}

/// Fail-closed failure modes of [`crate::ZoneMap`] role resolution and
/// insertion.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZoneMapError {
    /// More than one zone claims the role, so no consumer may pick one
    /// implicitly.
    #[error(
        "ambiguous zone role {role} for {consumer}: {} candidate(s) {candidates:?}",
        candidates.len()
    )]
    AmbiguousZoneRole {
        role: crate::ZoneRole,
        candidates: Vec<ZoneId>,
        consumer: &'static str,
    },
    /// No zone claims the required role.
    #[error("missing zone role {role} for {consumer}")]
    MissingZoneRole {
        role: crate::ZoneRole,
        consumer: &'static str,
    },
    /// A zone with the same canonical key was already inserted.
    #[error("duplicate zone key '{key}'")]
    DuplicateZoneKey { key: ZoneKey },
    /// A zone with the same [`ZoneId`] was already inserted.
    #[error("duplicate zone id {id}")]
    DuplicateZoneId { id: ZoneId },
    /// A role association named a zone id the map does not hold.
    #[error("zone role {role} cannot be associated with unknown zone {id}")]
    UnknownZoneId { role: crate::ZoneRole, id: ZoneId },
    /// A zone's kind or conditioning does not permit the requested role.
    #[error("zone role {role} is not valid for zone {id}")]
    ZoneRoleNotAllowed { role: crate::ZoneRole, id: ZoneId },
}

/// One inter-zone air exchange evaluated for a step: a doorway or other opening
/// coupling two modelled zones.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct InterzoneExchange {
    /// Stable opening or connection identifier.
    pub connection_id: String,
    /// Zone supplying air to the exchange.
    pub from_zone: ZoneId,
    /// Zone receiving air from the exchange.
    pub to_zone: ZoneId,
    /// Fractional opening area in `[0.0, 1.0]` at this step.
    pub open_fraction: f64,
    /// Volumetric air flow through the opening [m^3/s].
    pub volume_flow_m3_s: f64,
    /// Dry-air mass flow through the opening [kg/s].
    pub mass_flow_kg_s: f64,
    /// Sensible heat flow from `from_zone` to `to_zone` \[W\].
    pub sensible_w: f64,
    /// Water-vapour mass flow carried by the exchange [kg/s], when the
    /// humidity solver evaluated it.
    pub moisture_mass_flow_kg_s: Option<f64>,
}

impl Clone for InterzoneExchange {
    fn clone(&self) -> Self {
        Self {
            connection_id: self.connection_id.clone(),
            from_zone: self.from_zone,
            to_zone: self.to_zone,
            open_fraction: self.open_fraction,
            volume_flow_m3_s: self.volume_flow_m3_s,
            mass_flow_kg_s: self.mass_flow_kg_s,
            sensible_w: self.sensible_w,
            moisture_mass_flow_kg_s: self.moisture_mass_flow_kg_s,
        }
    }

    /// Reuses the connection-id string allocation when its capacity suffices,
    /// so the per-step `DomainUpdate::clone_from` publish allocates nothing.
    fn clone_from(&mut self, source: &Self) {
        self.connection_id.clone_from(&source.connection_id);
        self.from_zone = source.from_zone;
        self.to_zone = source.to_zone;
        self.open_fraction = source.open_fraction;
        self.volume_flow_m3_s = source.volume_flow_m3_s;
        self.mass_flow_kg_s = source.mass_flow_kg_s;
        self.sensible_w = source.sensible_w;
        self.moisture_mass_flow_kg_s = source.moisture_mass_flow_kg_s;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_ref_helpers_distinguish_modelled_and_boundary_conditions() {
        let modelled = ZoneRef::modelled("living");
        assert_eq!(
            modelled.as_modelled_key().map(ZoneKey::as_str),
            Some("living")
        );
        assert!(modelled.is_modelled("living"));
        assert!(!modelled.is_modelled("Living"));
        assert_eq!(ZoneRef::Outdoor.as_modelled_key(), None);
        assert_eq!(ZoneRef::Ground.as_modelled_key(), None);
        assert_eq!(ZoneRef::Adiabatic.as_modelled_key(), None);
        assert_eq!(ZoneRef::Other("raw".into()).as_modelled_key(), None);
    }

    #[test]
    fn zone_key_is_case_sensitive_and_round_trips_through_serde() {
        let key = ZoneKey::from("Zone_A");
        let json = serde_json::to_string(&key).expect("serialize key");
        let back: ZoneKey = serde_json::from_str(&json).expect("deserialize key");
        assert_eq!(back, key);
        assert_ne!(key, ZoneKey::from("zone_a"));
    }

    #[test]
    fn space_kind_and_conditioning_serialize_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&SpaceKind::Indoor).expect("serialize kind"),
            "\"indoor\""
        );
        assert_eq!(
            serde_json::to_string(&Conditioning::Unconditioned).expect("serialize conditioning"),
            "\"unconditioned\""
        );
    }
}
