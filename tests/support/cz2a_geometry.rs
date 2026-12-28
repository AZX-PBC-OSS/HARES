//! Canonical cz2a geometry shared by the Rust multi-zone fixtures.
//!
//! This module is dependency-free so test crates that cannot depend on
//! `hares-core` can include it directly with `#[path]`.
#![allow(dead_code)]

/// Canonical ceiling height of the cz2a fixture geometry, in metres.
pub const CZ2A_CEILING_HEIGHT_M: f64 = 2.4384;

/// Canonical two-zone cz2a living zone floor area, in square metres.
pub const CZ2A_LIVING_AREA_M2: f64 = 74.322432;
/// Canonical two-zone cz2a living zone volume, in cubic metres.
pub const CZ2A_LIVING_VOLUME_M3: f64 = 181.227817;
/// Canonical two-zone cz2a bedroom/sunroom floor area, in square metres.
pub const CZ2A_BEDROOM_AREA_M2: f64 = 37.161216;
/// Canonical two-zone cz2a bedroom/sunroom volume, in cubic metres.
pub const CZ2A_BEDROOM_VOLUME_M3: f64 = 90.613909;
/// Canonical two-zone cz2a partition area, in square metres.
pub const CZ2A_PARTITION_AREA_M2: f64 = 12.0;
/// Canonical two-zone cz2a partition R-value, in m2*K/W.
pub const CZ2A_PARTITION_R_VALUE_M2_K_W: f64 = 0.65;
/// Canonical two-zone cz2a doorway width, in metres.
pub const CZ2A_DOORWAY_WIDTH_M: f64 = 0.9;
/// Canonical two-zone cz2a doorway height, in metres.
pub const CZ2A_DOORWAY_HEIGHT_M: f64 = 2.1;

/// Canonical three-zone cz2a living zone floor area, in square metres.
pub const CZ2A_THREE_ZONE_LIVING_AREA_M2: f64 = 55.0;
/// Canonical three-zone cz2a living zone volume, in cubic metres.
pub const CZ2A_THREE_ZONE_LIVING_VOLUME_M3: f64 = 134.112;
/// Canonical three-zone cz2a bedroom zone floor area, in square metres.
pub const CZ2A_THREE_ZONE_BEDROOM_AREA_M2: f64 = 38.322432;
/// Canonical three-zone cz2a bedroom zone volume, in cubic metres.
pub const CZ2A_THREE_ZONE_BEDROOM_VOLUME_M3: f64 = 93.445418;
/// Canonical three-zone cz2a floating sunroom floor area, in square metres.
pub const CZ2A_THREE_ZONE_SUNROOM_AREA_M2: f64 = 18.161216;
/// Canonical three-zone cz2a floating sunroom volume, in cubic metres.
pub const CZ2A_THREE_ZONE_SUNROOM_VOLUME_M3: f64 = 44.284309;
/// Canonical three-zone cz2a total indoor floor area, in square metres.
pub const CZ2A_THREE_ZONE_TOTAL_AREA_M2: f64 = 111.483648;
/// Canonical three-zone cz2a total indoor volume, in cubic metres.
pub const CZ2A_THREE_ZONE_TOTAL_VOLUME_M3: f64 = 271.841727;
/// Canonical three-zone cz2a conditioned (living + bedroom) volume, in cubic metres.
pub const CZ2A_THREE_ZONE_CONDITIONED_VOLUME_M3: f64 = 227.557418;
