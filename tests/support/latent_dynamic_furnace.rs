//! Shared latent-dynamic electric furnace fixture.
//!
//! The furnace's coupled dynamic duct geometry is complete except for the
//! leakage fractions, so initialization resolves the static split and a live
//! duct-sealing update supplying the leakage activates the dynamic model and
//! its duct-zone ports.

use hares_equipment::{
    DuctConfig, ElectricFurnaceConfig, Equipment, EquipmentConfig, EquipmentRegistry,
    HvacSetpointConfig,
};
use hares_types::{EnvironmentState, ZoneId};

/// Builds and initializes a latent-dynamic electric furnace serving
/// `served_zone` with its unconditioned duct zone at `duct_zone`.
pub fn latent_dynamic_electric_furnace(
    name: &str,
    served_zone: ZoneId,
    duct_zone: ZoneId,
    capacity_w: f64,
    heating_setpoint_c: f64,
    environment: &EnvironmentState,
) -> Box<dyn Equipment> {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "Electric Furnace".to_string(),
        ElectricFurnaceConfig {
            design_airflow_m3_s: None,
            zone_id: Some(served_zone.0),
            capacity_w,
            eir: 1.0,
            fraction_load_served: Some(1.0),
            fan_power_w: Some(300.0),
            number_of_speeds: 1,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(heating_setpoint_c),
                cooling_setpoint_c: Some(35.0),
                ..Default::default()
            },
            ducts: DuctConfig {
                duct_zone_id: Some(duct_zone.0),
                duct_zone_type: Some("attic_vented".to_string()),
                duct_house_volume_m3: Some(500.0),
                duct_supply_ua_w_k: Some(30.0),
                duct_return_ua_w_k: Some(12.0),
                duct_supply_area_m2: Some(20.0),
                duct_return_area_m2: Some(10.0),
                duct_supply_r_m2_k_w: Some(1.0),
                duct_return_r_m2_k_w: Some(1.0),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .expect("the latent dynamic ducted electric furnace config builds");
    let mut equipment = EquipmentRegistry::new()
        .create("Electric Furnace", config.clone())
        .expect("the latent dynamic ducted electric furnace creates");
    equipment
        .init(&config, environment)
        .expect("the latent dynamic ducted electric furnace initializes");
    equipment
}
