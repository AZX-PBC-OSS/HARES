//! The island's grid-interchange publication (the co-simulation
//! contract's island semantics).
//!
//! During an island the service connection carries no power: the breaker
//! is open, so the physically correct published grid interchange is
//! exactly 0.0. The island's internal imbalance (the load the island
//! sources fail to cover, the surplus they cannot absorb) surfaces as
//! the island's internal response (`island_unserved_w` /
//! `island_excess_w` and the premise balance, `total_power_w`), never as
//! a phantom grid load the feeder federate would read as demand exactly
//! during the disturbances the study exists to examine.

use hares_core::Dwelling;
use hares_equipment::battery::Battery;
use hares_equipment::{BatteryConfig, Equipment, EquipmentConfig};
use hares_types::BusId;

mod common;

/// Dwelling with a 1.5 kW constant-power scheduled load (the island's
/// load) and a battery whose discharge limit cannot cover it, so the
/// island runs a real internal imbalance.
fn build_islanded_dwelling(tag: &str) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    common::write_synthetic_dwelling_toml(&toml_path, 9403, 1200, None);
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build dwelling");

    common::add_scheduled_load(&mut dwelling, "BaseLoad", 1500.0, BusId::MAIN, "Lighting");

    let env = dwelling.latest_env().clone();
    let cfg = BatteryConfig {
        max_discharge_w: 500.0,
        standby_power_w: None,
        ..common::default_test_battery_config()
    };
    let battery_config =
        EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), cfg).unwrap();
    let mut bat = Battery::new(battery_config.clone());
    bat.init(&battery_config, &env).expect("init Battery");
    dwelling
        .add_equipment(Box::new(bat))
        .expect("add_equipment must succeed");
    dwelling
}

/// The island interchange witness: from island formation the published
/// grid interchange reads exactly 0.0 while the premise balance continues
/// and the imbalance surfaces as the island's internal unserved load.
#[test]
fn islanded_publication_reads_zero_interchange_with_the_internal_response() {
    let mut dwelling = build_islanded_dwelling("island-interchange");

    // Grid-connected: the interchange is the meter's net flow.
    dwelling.step().expect("nominal step");
    let connected = dwelling.telemetry().expect("telemetry");
    assert!(!connected.islanded);
    assert_eq!(connected.bus_voltage_pu, 1.0);
    assert_eq!(connected.grid_interchange_w, connected.total_power_w);

    // Island formation: the utility out, the battery holding the bus one
    // step after the outage itself (the formation condition is
    // end-of-previous-step state, the documented lag).
    dwelling
        .set_grid_voltage(0.0)
        .expect("the outage override is in contract");
    dwelling.step().expect("the outage's dead-bus step");
    assert!(
        !dwelling.telemetry().expect("telemetry").islanded,
        "the outage's first step is a dead-bus step"
    );
    assert_eq!(
        dwelling.telemetry().expect("telemetry").grid_interchange_w,
        0.0,
        "the breaker is open on the dead-bus step too"
    );
    dwelling.step().expect("islanded step");
    let islanded = dwelling.telemetry().expect("telemetry");
    assert!(islanded.islanded, "the step islands the dwelling");
    assert_eq!(islanded.bus_voltage_pu, 1.0, "the island bus is nominal");
    assert_eq!(
        islanded.grid_interchange_w, 0.0,
        "the published grid interchange during an island is exactly zero: \
         the breaker is open"
    );
    assert!(
        islanded.total_power_w != 0.0,
        "the premise balance continues: the imbalance is the island's own, \
         not a phantom grid load"
    );
    assert_eq!(
        islanded.island_unserved_w, islanded.total_power_w,
        "the uncovered share of the imbalance is the island's unserved load"
    );
    assert!(
        islanded.island_unserved_w > 0.0,
        "the scenario's imbalance is real (the battery's discharge limit \
         cannot cover the load), so the witness is non-vacuous"
    );

    // The interchange stays exactly zero every islanded step.
    dwelling.step().expect("second islanded step");
    let still_islanded = dwelling.telemetry().expect("telemetry");
    assert!(still_islanded.islanded);
    assert_eq!(still_islanded.grid_interchange_w, 0.0);

    // Restoration: the interchange is the meter's net flow again.
    dwelling
        .set_grid_voltage(1.0)
        .expect("the restoration override is in contract");
    dwelling.step().expect("restored step");
    let restored = dwelling.telemetry().expect("telemetry");
    assert!(!restored.islanded);
    assert_eq!(restored.grid_interchange_w, restored.total_power_w);
}
