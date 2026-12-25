//! Spec builders and lookups shared by more than one continuity domain.

use hares_core::Dwelling;
use hares_equipment::Equipment;
use hares_input::EquipmentSpec;
use hares_types::FuelType;
use serde_json::{Value, json};

use crate::common;

pub fn equipment_by_name<'a>(dwelling: &'a Dwelling, name: &str) -> &'a dyn Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("equipment '{name}' is live"))
        .as_ref()
}

pub fn battery_spec(name: &str, overrides: &[(&str, Value)]) -> EquipmentSpec {
    let mut spec = common::live_matrix_spec("Battery", name);
    for (key, value) in overrides {
        spec.typed_overrides.insert((*key).into(), value.clone());
    }
    spec
}

pub fn electric_vehicle_spec(name: &str, overrides: &[(&str, Value)]) -> EquipmentSpec {
    let mut spec = common::live_matrix_spec("EV", name);
    spec.typed_overrides
        .insert("driver_mode".into(), json!("Manual"));
    for (key, value) in overrides {
        spec.typed_overrides.insert((*key).into(), value.clone());
    }
    spec
}

pub fn gas_furnace_name(dwelling: &Dwelling) -> String {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Gas Furnace")
        .expect("the fixture carries a gas furnace")
        .descriptor()
        .name
        .clone()
}

pub fn appliance_spec(
    class: &str,
    instance: &str,
    fuel: FuelType,
    active_power_w: f64,
    active_duration_s: f64,
    cooldown_duration_s: Option<f64>,
) -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec(class, instance, json!({}));
    spec.fuel_type = fuel;
    spec.parameters.clear();
    spec.parameters.insert("zone_id".into(), json!(1));
    spec.parameters.insert("fuel_type".into(), json!(fuel));
    spec.parameters
        .insert("event_window_source".into(), json!("constant"));
    spec.parameters
        .insert("event_probability_source".into(), json!("constant"));
    spec.parameters
        .insert("event_probability_constant".into(), json!(0.99));
    spec.parameters
        .insert("active_power_w".into(), json!(active_power_w));
    spec.parameters
        .insert("active_duration_s".into(), json!(active_duration_s));
    if let Some(cooldown_duration_s) = cooldown_duration_s {
        spec.parameters
            .insert("cooldown_duration_s".into(), json!(cooldown_duration_s));
    }
    spec.parameters
        .insert("sensible_gain_fraction".into(), json!(0.0));
    spec.parameters
        .insert("latent_gain_fraction".into(), json!(0.0));
    spec
}

pub fn cooking_range_spec(instance: &str, fuel: FuelType, active_power_w: f64) -> EquipmentSpec {
    appliance_spec(
        "Cooking Range",
        instance,
        fuel,
        active_power_w,
        3_600.0,
        Some(900.0),
    )
}

pub fn clothes_dryer_spec(instance: &str, fuel: FuelType, active_power_w: f64) -> EquipmentSpec {
    appliance_spec(
        "Clothes Dryer",
        instance,
        fuel,
        active_power_w,
        3_600.0,
        None,
    )
}

pub fn step_until_appliance_active(dwelling: &mut Dwelling, name: &str, telemetry_key: &str) {
    for _ in 0..120 {
        dwelling.step().expect("the appliance steps cleanly");
        let value = equipment_by_name(dwelling, name)
            .telemetry()
            .get(telemetry_key)
            .unwrap_or(0.0);
        if value > 0.0 {
            return;
        }
    }
    panic!("equipment '{name}' never entered an active cycle");
}

pub fn portable_heater_spec(
    instance: &str,
    rated_power_w: f64,
    radiant_fraction: f64,
    initial_on: bool,
) -> EquipmentSpec {
    let mut spec = common::sample_equipment_spec("Portable Heater", instance, json!({}));
    spec.parameters
        .insert("rated_power_w".into(), json!(rated_power_w));
    spec.parameters
        .insert("radiant_fraction".into(), json!(radiant_fraction));
    spec.parameters
        .insert("initial_on".into(), json!(initial_on));
    spec
}
