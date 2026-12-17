//! Air-source and minisplit heat-pump models.

pub mod capacity_retention;
pub mod constants;
mod cooler;
pub mod defrost;
mod heater;
mod heater_config;
mod mini_split;

pub use capacity_retention::{
    CapacityRetention, H3_OUTDOOR_TEMP_C, RATED_INDOOR_TEMP_C, RATED_OUTDOOR_TEMP_C,
};

pub use cooler::{GshpCooler, HpCooler, WshpCooler};
pub use heater::{ASHPHeater, GshpHeater, MinisplitHeater, WshpHeater};
pub use mini_split::mini_split_fallback_capacity_ratios;

use crate::EquipmentRegistry;

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Heat Pump Heater",
        Box::new(|config| Box::new(ASHPHeater::new(config))),
    );
    registry.register(
        "ASHP Heater",
        Box::new(|config| Box::new(ASHPHeater::new(config))),
    );
    registry.register(
        "MSHP Heater",
        Box::new(|config| Box::new(MinisplitHeater::new(config))),
    );
    registry.register(
        "GSHP Heater",
        Box::new(|config| Box::new(GshpHeater::new(config))),
    );
    registry.register(
        "ASHP Cooler",
        Box::new(|config| Box::new(HpCooler::ashp_cooler(config))),
    );
    registry.register(
        "MSHP Cooler",
        Box::new(|config| Box::new(HpCooler::mshp_cooler(config))),
    );
    registry.register(
        "GSHP Cooler",
        Box::new(|config| Box::new(GshpCooler::new(config))),
    );
    registry.register(
        "WSHP Heater",
        Box::new(|config| Box::new(WshpHeater::new(config))),
    );
    registry.register(
        "WSHP Cooler",
        Box::new(|config| Box::new(WshpCooler::new(config))),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use hares_types::ExecutionStage;

    use crate::{EquipmentConfig, EquipmentRegistry};

    fn config(name: &str, class: &str) -> EquipmentConfig {
        let mut raw = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert("heating_setpoint_c".to_string(), 21.0.into());
        raw.insert("cooling_setpoint_c".to_string(), 26.0.into());
        EquipmentConfig::raw(name.to_string(), class.to_string(), raw)
    }

    #[test]
    fn registry_has_all_ochre_heat_pump_names() {
        let registry = EquipmentRegistry::new();

        for class in [
            "Heat Pump Heater",
            "ASHP Heater",
            "MSHP Heater",
            "GSHP Heater",
            "GSHP Cooler",
            "WSHP Heater",
            "WSHP Cooler",
        ] {
            let eq = registry.create(class, config(class, class)).unwrap();
            assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
        }
    }
}
