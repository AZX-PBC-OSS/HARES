//! Electrical bus identity.
//!
//! A dwelling's electrical system is modeled as a set of buses. Every
//! dwelling has the main utility service bus; a dwelling with an inline UPS
//! or another backed source also has one or more sub-buses behind it.
//! [`BusId`] is the dense small-integer identity that lets per-bus state
//! live in a sorted `Vec` without hashing.

use serde::{Deserialize, Serialize};

/// Identity of an electrical bus within a dwelling's bus topology.
///
/// [`BusId::MAIN`] (`BusId(0)`) is the utility service bus every dwelling
/// has. Non-main ids name sub-buses behind an inline UPS or another backed
/// source. Equipment wiring declares the ids, and the dwelling's topology
/// keeps them stable for the life of a run.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct BusId(pub u16);

impl BusId {
    /// The main utility service bus.
    pub const MAIN: Self = Self(0);

    /// True when this is the main utility service bus.
    #[inline]
    #[must_use]
    pub const fn is_main(self) -> bool {
        self.0 == Self::MAIN.0
    }
}

impl From<u16> for BusId {
    fn from(value: u16) -> Self {
        Self(value)
    }
}

impl From<BusId> for u16 {
    fn from(value: BusId) -> Self {
        value.0
    }
}

impl std::fmt::Display for BusId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_main() {
            f.write_str("MAIN")
        } else {
            write!(f, "bus {}", self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_is_bus_zero() {
        assert_eq!(BusId::MAIN, BusId(0));
        assert!(BusId::MAIN.is_main());
        assert!(!BusId(1).is_main());
    }

    #[test]
    fn integer_round_trips() {
        assert_eq!(BusId::from(3u16), BusId(3));
        assert_eq!(u16::from(BusId(3)), 3);
    }

    #[test]
    fn display_names_main_and_numbers_sub_buses() {
        assert_eq!(BusId::MAIN.to_string(), "MAIN");
        assert_eq!(BusId(2).to_string(), "bus 2");
    }
}
