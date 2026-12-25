//! Live equipment replacement state continuity on assembled dwellings.
//!
//! Each domain module adds and replaces live equipment through the shared
//! transactional preparation path and pins the state-transfer, fail-closed,
//! and roster/schedule handoff contracts.

mod appliance;
mod battery;
mod cross_domain;
mod ev;
mod helpers;
mod hvac;
mod portable_heater;
mod water_heater;

#[path = "../../crates/hares-core/tests/common/mod.rs"]
mod common;

#[path = "../support/denver_offset.rs"]
mod denver_offset;

#[path = "../support/live_equipment_fixture.rs"]
mod live_equipment_fixture;
