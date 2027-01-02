//! Generic equipment lifecycle integration tests.
//!
//! Tests the cross-equipment contract: every Equipment implementor must
//! satisfy the full lifecycle -- init, apply_control, step, telemetry,
//! save_state, load_state, plus the dwelling-mediated identity write --
//! through the Equipment trait boundary, not via type-specific internals.
//!
//! Phase 2 gate: grows as each equipment type lands. Each new equipment
//! type must add an `assert_equipment_lifecycle` call here.
//!
//! NOTE: Type-specific physics assertions (setpoint tracking, efficiency curves,
//! etc.) live in the per-equipment test files. This harness only tests the
//! trait contract and the cross-layer port accumulation pipeline.
//!
//! NOTE: exhaustive per-population coverage (every registered type, not the
//! hand-maintained list below) lives in `tests/equipment_identity_config.rs`
//! and `tests/registry_coverage.rs`, which iterate `CANONICAL_EQUIPMENT_NAMES`.
//! This file's hand-maintained list covers the deeper lifecycle assertions
//! that need per-type valid/invalid control signals.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use hares_equipment::{
    BatteryConfig, CentralAirConditionerConfig, ConfigPayload, DefrostConfig, DehumidifierConfig,
    DuctConfig, ElectricBaseboardConfig, ElectricBoilerConfig, ElectricFurnaceConfig, Equipment,
    EquipmentConfig, EquipmentRegistry, EquipmentTypedConfig, EquipmentZoneBindings, EvConfig,
    GasBoilerConfig, GasFurnaceConfig, GeneratorConfig, HeatPumpCommonConfig, HeatPumpCoolerConfig,
    HeatPumpHeaterConfig, HvacSetpointConfig, IdealHvacConfig, IndirectTankConfig,
    ProtocolBridgeConfig, PvConfig, RejectUnknownKeys, RoomAcConfig, VentilationConfig,
    config::ConfigValue,
    water_heater::wh_config::{
        ElectricResistanceWaterHeaterConfig, GasWaterHeaterConfig, HeatPumpWaterHeaterConfig,
        TanklessWaterHeaterConfig,
    },
};
use hares_types::rng::{RngStream, dwelling_seed};
use hares_types::{
    ALL_FUEL_TYPES, BusId, ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput,
    DRLevel, DomainId, EnvironmentState, EquipmentDescriptor, FluidType, FuelType,
    HeatTransferDirection, IdealZoneCapacity, IslandTransfer, LoopId, OperatingMode,
    PortDeclaration, PortScopeClasses, PortSlotScope, PortSlots, SurfaceIrradiance, ThermostatAxes,
    ThermostatAxis, ThermostatBandClass, ZoneId, telemetry_keys as tk, validate_core_contract,
};

use common::{default_env, env_builder, env_with_zone_temp};

// ---------------------------------------------------------------------------
// Generic lifecycle harness
// ---------------------------------------------------------------------------

/// Builds a `PortSlots` wired exactly for `equipment.ports()`.
///
/// Called after `init()` so that ports() reflects the post-init declaration.
fn ports_for(equipment: &dyn Equipment) -> PortSlots {
    PortSlots::from_declarations(equipment.ports())
}

const SENTINEL_ZONE_A: ZoneId = ZoneId(9001);
const SENTINEL_ZONE_B: ZoneId = ZoneId(9002);
const SENTINEL_BUS_A: BusId = BusId(9001);
const SENTINEL_BUS_B: BusId = BusId(9002);
const SENTINEL_LOOP_A: LoopId = LoopId(9001);
const SENTINEL_LOOP_B: LoopId = LoopId(9002);
const SENTINEL_DOMAIN_A: DomainId = DomainId(9001);
const SENTINEL_DOMAIN_B: DomainId = DomainId(9002);

/// A populated multi-zone/multi-bus/multi-fuel/multi-fluid/multi-humidity/
/// multi-custom layout: the equipment's declarations plus unscoped sentinel
/// slots of every class.
fn sentinel_layout(equipment: &dyn Equipment) -> PortSlots {
    let mut declarations: Vec<PortDeclaration> = equipment.ports().to_vec();
    declarations.extend([
        PortDeclaration::thermal(SENTINEL_ZONE_A),
        PortDeclaration::thermal(SENTINEL_ZONE_B),
        PortDeclaration::humidity(SENTINEL_ZONE_A),
        PortDeclaration::humidity(SENTINEL_ZONE_B),
        PortDeclaration::electrical_on_bus(SENTINEL_BUS_A),
        PortDeclaration::electrical_on_bus(SENTINEL_BUS_B),
        PortDeclaration::fluid(SENTINEL_LOOP_A, FluidType::Water),
        PortDeclaration::fluid(SENTINEL_LOOP_B, FluidType::Water),
        PortDeclaration::custom(SENTINEL_DOMAIN_A),
        PortDeclaration::custom(SENTINEL_DOMAIN_B),
    ]);
    PortSlots::from_declarations(&declarations)
}

fn set_electrical_sentinel(acc: &mut hares_types::ElectricalAccumulator, seed: f64) {
    acc.reactive_power_var = seed + 0.25;
    acc.load_power_w = seed + 10.5;
    acc.generation_power_w = -(seed + 2.75);
    acc.switchover_unserved_w = seed + 0.125;
}

/// Fills every slot outside `scope` with non-zero sentinels, returning how
/// many accumulator slots were populated.
fn fill_unscoped_sentinels(layout: &mut PortSlots, scope: &PortSlotScope) -> usize {
    let mut count = 0;
    for (index, acc) in layout.thermal.iter_mut().enumerate() {
        if scope.thermal_indices().contains(&index) {
            continue;
        }
        acc.sensible_gain_w = 101.25;
        acc.radiant_gain_w = 12.5;
        acc.latent_gain_w = 3.75;
        acc.shortwave_gain_w = 7.5;
        acc.sensible_by_category = std::array::from_fn(|i| 0.5 + i as f64);
        acc.radiant_by_category = std::array::from_fn(|i| 1.5 + i as f64);
        acc.latent_by_category = std::array::from_fn(|i| 2.5 + i as f64);
        count += 1;
    }
    for (index, acc) in layout.humidity.iter_mut().enumerate() {
        if scope.humidity_indices().contains(&index) {
            continue;
        }
        acc.moisture_mass_flow_kg_s = 0.00125;
        acc.paired_latent_gain_w = 42.5;
        count += 1;
    }
    for (index, acc) in layout.fluid.iter_mut().enumerate() {
        if scope.fluid_indices().contains(&index) {
            continue;
        }
        acc.total_flow_kg_s = 0.75;
        acc.mean_supply_temp_c = 55.5;
        acc.mean_return_temp_c = 44.25;
        acc.total_thermal_power_w = 1234.5;
        acc.direction = Some(HeatTransferDirection::Source);
        count += 1;
    }
    for (index, acc) in layout.custom.iter_mut().enumerate() {
        if scope.custom_indices().contains(&index) {
            continue;
        }
        acc.payload = std::array::from_fn(|i| 0.25 + i as f64);
        count += 1;
    }
    for (index, acc) in layout.electrical_sub_buses.iter_mut().enumerate() {
        if scope.electrical_sub_bus_indices().contains(&index) {
            continue;
        }
        set_electrical_sentinel(&mut acc.electrical, 100.0 + index as f64);
        count += 1;
    }
    if !scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN) {
        set_electrical_sentinel(&mut layout.electrical, 200.0);
        count += 1;
    }
    if !scope.classes().contains(PortScopeClasses::FUEL) {
        for (index, fuel_type) in ALL_FUEL_TYPES.iter().enumerate() {
            layout
                .fuel
                .add(*fuel_type, 20.0 + index as f64)
                .expect("a real fuel type accumulates");
        }
        count += 1;
    }
    count
}

fn assert_f64_bits_eq(actual: f64, expected: f64, what: &str) {
    assert_eq!(
        actual.to_bits(),
        expected.to_bits(),
        "{what} changed: expected bits {:#x} ({expected}), got {:#x} ({actual})",
        expected.to_bits(),
        actual.to_bits(),
    );
}

fn assert_electrical_bits_eq(
    actual: &hares_types::ElectricalAccumulator,
    expected: &hares_types::ElectricalAccumulator,
    what: &str,
) {
    assert_f64_bits_eq(
        actual.reactive_power_var,
        expected.reactive_power_var,
        &format!("{what}.reactive_power_var"),
    );
    assert_f64_bits_eq(
        actual.load_power_w,
        expected.load_power_w,
        &format!("{what}.load_power_w"),
    );
    assert_f64_bits_eq(
        actual.generation_power_w,
        expected.generation_power_w,
        &format!("{what}.generation_power_w"),
    );
    assert_f64_bits_eq(
        actual.switchover_unserved_w,
        expected.switchover_unserved_w,
        &format!("{what}.switchover_unserved_w"),
    );
    #[cfg(feature = "observe")]
    assert_eq!(
        actual.electrical_contribution_count, expected.electrical_contribution_count,
        "{what}.electrical_contribution_count changed"
    );
}

/// Asserts every unscoped slot stayed bit-for-bit identical between `before`
/// and `after`; a write outside the declared scope fails here.
fn assert_unscoped_preserved(before: &PortSlots, after: &PortSlots, scope: &PortSlotScope) {
    for (index, (before_acc, after_acc)) in before.thermal.iter().zip(&after.thermal).enumerate() {
        if scope.thermal_indices().contains(&index) {
            continue;
        }
        assert_eq!(after_acc.zone, before_acc.zone);
        assert_f64_bits_eq(
            after_acc.sensible_gain_w,
            before_acc.sensible_gain_w,
            "unscoped thermal sensible_gain_w",
        );
        assert_f64_bits_eq(
            after_acc.radiant_gain_w,
            before_acc.radiant_gain_w,
            "unscoped thermal radiant_gain_w",
        );
        assert_f64_bits_eq(
            after_acc.latent_gain_w,
            before_acc.latent_gain_w,
            "unscoped thermal latent_gain_w",
        );
        assert_f64_bits_eq(
            after_acc.shortwave_gain_w,
            before_acc.shortwave_gain_w,
            "unscoped thermal shortwave_gain_w",
        );
        for (before_value, after_value) in before_acc
            .sensible_by_category
            .iter()
            .zip(&after_acc.sensible_by_category)
        {
            assert_f64_bits_eq(
                *after_value,
                *before_value,
                "unscoped thermal sensible_by_category",
            );
        }
        for (before_value, after_value) in before_acc
            .radiant_by_category
            .iter()
            .zip(&after_acc.radiant_by_category)
        {
            assert_f64_bits_eq(
                *after_value,
                *before_value,
                "unscoped thermal radiant_by_category",
            );
        }
        for (before_value, after_value) in before_acc
            .latent_by_category
            .iter()
            .zip(&after_acc.latent_by_category)
        {
            assert_f64_bits_eq(
                *after_value,
                *before_value,
                "unscoped thermal latent_by_category",
            );
        }
    }
    for (index, (before_acc, after_acc)) in before.humidity.iter().zip(&after.humidity).enumerate()
    {
        if scope.humidity_indices().contains(&index) {
            continue;
        }
        assert_eq!(after_acc.zone, before_acc.zone);
        assert_f64_bits_eq(
            after_acc.moisture_mass_flow_kg_s,
            before_acc.moisture_mass_flow_kg_s,
            "unscoped humidity moisture_mass_flow_kg_s",
        );
        assert_f64_bits_eq(
            after_acc.paired_latent_gain_w,
            before_acc.paired_latent_gain_w,
            "unscoped humidity paired_latent_gain_w",
        );
    }
    for (index, (before_acc, after_acc)) in before.fluid.iter().zip(&after.fluid).enumerate() {
        if scope.fluid_indices().contains(&index) {
            continue;
        }
        assert_eq!(after_acc.loop_id, before_acc.loop_id);
        assert_eq!(after_acc.fluid_type, before_acc.fluid_type);
        assert_eq!(after_acc.node_id, before_acc.node_id);
        assert_eq!(after_acc.direction, before_acc.direction);
        assert_f64_bits_eq(
            after_acc.total_flow_kg_s,
            before_acc.total_flow_kg_s,
            "unscoped fluid total_flow_kg_s",
        );
        assert_f64_bits_eq(
            after_acc.mean_supply_temp_c,
            before_acc.mean_supply_temp_c,
            "unscoped fluid mean_supply_temp_c",
        );
        assert_f64_bits_eq(
            after_acc.mean_return_temp_c,
            before_acc.mean_return_temp_c,
            "unscoped fluid mean_return_temp_c",
        );
        assert_f64_bits_eq(
            after_acc.total_thermal_power_w,
            before_acc.total_thermal_power_w,
            "unscoped fluid total_thermal_power_w",
        );
    }
    for (index, (before_acc, after_acc)) in before.custom.iter().zip(&after.custom).enumerate() {
        if scope.custom_indices().contains(&index) {
            continue;
        }
        assert_eq!(after_acc.domain_id, before_acc.domain_id);
        for (before_value, after_value) in before_acc.payload.iter().zip(&after_acc.payload) {
            assert_f64_bits_eq(*after_value, *before_value, "unscoped custom payload");
        }
    }
    for (index, (before_acc, after_acc)) in before
        .electrical_sub_buses
        .iter()
        .zip(&after.electrical_sub_buses)
        .enumerate()
    {
        if scope.electrical_sub_bus_indices().contains(&index) {
            continue;
        }
        assert_eq!(after_acc.bus_id, before_acc.bus_id);
        assert_electrical_bits_eq(
            &after_acc.electrical,
            &before_acc.electrical,
            "unscoped electrical sub-bus",
        );
    }
    if !scope.classes().contains(PortScopeClasses::ELECTRICAL_MAIN) {
        assert_electrical_bits_eq(
            &after.electrical,
            &before.electrical,
            "unscoped main electrical",
        );
    }
    if !scope.classes().contains(PortScopeClasses::FUEL) {
        for fuel_type in ALL_FUEL_TYPES {
            assert_f64_bits_eq(
                after.fuel.get(fuel_type),
                before.fuel.get(fuel_type),
                &format!("unscoped fuel {fuel_type:?}"),
            );
        }
    }
}

/// Verifies the full Equipment lifecycle contract for any implementor.
///
/// Arguments:
/// - `equipment`: initialized and ready (init() has been called)
/// - `env`: environment state to use for step/control calls
/// - `valid_signal`: a signal the equipment must accept via apply_control
/// - `invalid_signal`: a signal the equipment must reject via apply_control
fn assert_equipment_lifecycle(
    equipment: &mut dyn Equipment,
    env: &EnvironmentState,
    valid_signal: ControlSignal,
    invalid_signal: ControlSignal,
) {
    let dt = Duration::from_secs(60);

    // 1. Descriptor must be populated after init.
    let desc = equipment.descriptor();
    assert!(
        !desc.name.is_empty(),
        "descriptor.name must be non-empty after init"
    );
    assert!(
        !desc.telemetry_fields.is_empty(),
        "descriptor.telemetry_fields must be non-empty after init for '{}'",
        desc.name
    );

    // 1b. The dwelling-mediated identity write must land in the descriptor:
    //     `Dwelling::add_equipment` hands the equipment its id through
    //     `set_equipment_id` and then verifies exactly this, so every
    //     implementor's write must take. Pre-registration the guard is down,
    //     so the write must succeed and stick.
    let identity_probe_id = hares_types::EquipmentId(4242);
    let identity_probe_name = desc.name.clone();
    equipment
        .set_equipment_id(identity_probe_id)
        .unwrap_or_else(|e| {
            panic!(
                "set_equipment_id must succeed pre-registration for '{identity_probe_name}': {e}"
            )
        });
    assert_eq!(
        equipment.descriptor().id,
        identity_probe_id,
        "set_equipment_id must land in the descriptor for '{identity_probe_name}'"
    );

    // 2. apply_control with valid signal must succeed.
    equipment
        .apply_control(&valid_signal)
        .expect("apply_control with valid signal must return Ok");

    // 3. apply_control with invalid signal must fail.
    let rejection = equipment.apply_control(&invalid_signal);
    assert!(
        rejection.is_err(),
        "apply_control with invalid signal must return Err for '{}'",
        equipment.descriptor().name
    );

    // 4. step must succeed and write at least one port contribution.
    let mut ports = ports_for(equipment);
    equipment.update_control(env);
    equipment
        .step(env, dt, &mut ports)
        .expect("step must return Ok");
    assert_core_output_contract(equipment.descriptor(), equipment.core_output());

    // Verify at least one port domain has a non-zero accumulation.
    // Equipment may contribute to thermal, electrical, or fuel -- at least one must be non-zero.
    let has_thermal = ports
        .thermal
        .iter()
        .any(|a| a.sensible_gain_w.abs() > 0.0 || a.latent_gain_w.abs() > 0.0);
    let has_electrical = ports.electrical.load_power_w.abs() > 0.0
        || ports.electrical.generation_power_w.abs() > 0.0;
    let gas_w = ports.fuel.get(FuelType::Gas);
    let has_fuel = gas_w.abs() > 0.0 || ports.fuel.get(FuelType::Propane).abs() > 0.0;

    assert!(
        has_thermal || has_electrical || has_fuel,
        "step() for '{}' must write at least one port contribution; \
         thermal={}, electrical_load={}, electrical_gen={}, gas={gas_w}",
        equipment.descriptor().name,
        ports.thermal.iter().map(|a| a.sensible_gain_w).sum::<f64>(),
        ports.electrical.load_power_w,
        ports.electrical.generation_power_w,
    );

    // 5. telemetry() field count must match descriptor.telemetry_fields.len().
    let expected_field_count = equipment.descriptor().telemetry_fields.len();
    let actual_field_count = equipment.telemetry().len();
    assert_eq!(
        actual_field_count,
        expected_field_count,
        "telemetry field count must match descriptor for '{}': got {actual_field_count}, expected {expected_field_count}",
        equipment.descriptor().name
    );

    // 6. save_state must produce non-empty bytes.
    let saved = equipment.save_state().unwrap();
    assert!(
        !saved.is_empty(),
        "save_state must return non-empty bytes for '{}'",
        equipment.descriptor().name
    );

    // 7. Capture the reference outputs from the second step, which should be
    //    reproduced exactly after restoring the first-step snapshot and stepping again.

    let mut ports2 = ports_for(equipment);
    equipment.update_control(env);
    equipment
        .step(env, dt, &mut ports2)
        .expect("second step must return Ok");
    let port_output_step2 = ports2.clone();
    let core_output_step2 = equipment.core_output().clone();

    // 8. Restore from snapshot and step again. Output must match step 1.
    equipment
        .load_state(&saved)
        .expect("load_state must return Ok for valid snapshot bytes");
    // After load_state(), core_output is reconstructed from restored internal
    // state (not reset to default).  Equipment types that carry dynamic state
    // (EV, Battery, ScheduledLoad) populate core_output from checkpointed
    // fields so that snapshot_equipment_state() captures correct values for
    // actor reads on the first post-restore step.

    let mut ports_after_restore = ports_for(equipment);
    equipment.update_control(env);
    equipment
        .step(env, dt, &mut ports_after_restore)
        .expect("step after restore must return Ok");
    assert_core_output_contract(equipment.descriptor(), equipment.core_output());
    assert_eq!(
        equipment.core_output(),
        &core_output_step2,
        "step after restore must deterministically recompute cached core_output for '{}'",
        equipment.descriptor().name
    );

    // Same restored state + same env → same deterministic port output.
    let orig_net = port_output_step2.electrical.net_active_w();
    let rest_net = ports_after_restore.electrical.net_active_w();
    assert!(
        (orig_net - rest_net).abs() < 1.0,
        "electrical net_active_w after restore must match step-2 output within 1 W for '{}': \
         step2={orig_net}, after_restore={rest_net}",
        equipment.descriptor().name,
    );
    for (orig_acc, rest_acc) in port_output_step2
        .thermal
        .iter()
        .zip(ports_after_restore.thermal.iter())
    {
        assert!(
            (orig_acc.sensible_gain_w - rest_acc.sensible_gain_w).abs() < 0.05,
            "sensible_gain_w for zone {:?} after restore must match step-2 for '{}': \
             step2={}, after_restore={}",
            orig_acc.zone,
            equipment.descriptor().name,
            orig_acc.sensible_gain_w,
            rest_acc.sensible_gain_w,
        );
    }
}

fn assert_core_output_contract(desc: &EquipmentDescriptor, co: &CoreOutput) {
    validate_core_contract(desc, co, &mut Vec::new())
        .unwrap_or_else(|e| panic!("core contract failed for '{}': {e}", desc.name));

    let caps = desc.core_capabilities;
    assert_eq!(
        co.flows.electric_w.is_some(),
        caps.contains(CoreCapabilities::ELECTRIC),
        "electric core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.flows.reactive_power_var.is_some(),
        caps.contains(CoreCapabilities::REACTIVE),
        "reactive core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.flows.fuel_w.is_some(),
        caps.contains(CoreCapabilities::FUEL),
        "fuel core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.state.soc.is_some(),
        caps.contains(CoreCapabilities::HAS_SOC),
        "soc core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.state.operating_mode.is_some(),
        caps.contains(CoreCapabilities::HAS_MODE),
        "operating_mode core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.flows.thermal_output_w.is_some(),
        caps.contains(CoreCapabilities::THERMAL),
        "thermal_output_w core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.state.speed_index.is_some(),
        caps.contains(CoreCapabilities::HAS_SPEED),
        "speed_index core output presence must match capabilities for '{}'",
        desc.name
    );
    assert_eq!(
        co.state.setpoint_c.is_some(),
        caps.contains(CoreCapabilities::HAS_SETPOINT),
        "setpoint_c core output presence must match capabilities for '{}'",
        desc.name
    );
    // COP is None whenever the step had no compressor input (the cell
    // null, B-6), so presence no longer mirrors the HAS_COP capability:
    // the capability's rule is one-directional (undeclared never
    // populated, enforced by the core contract) plus the value's
    // plausibility when present.
    if co.performance.cop.is_some() {
        assert!(
            caps.contains(CoreCapabilities::HAS_COP),
            "cop populated without the HAS_COP capability for '{}'",
            desc.name
        );
    }
}

// ---------------------------------------------------------------------------
// Configuration helpers
// ---------------------------------------------------------------------------

fn config_mixed(
    name: &str,
    class: &str,
    floats: &[(&str, f64)],
    strings: &[(&str, &str)],
) -> EquipmentConfig {
    let mut raw: HashMap<String, ConfigValue> = HashMap::new();
    for &(k, v) in floats {
        raw.insert(k.to_string(), ConfigValue::Float(v));
    }
    for &(k, v) in strings {
        raw.insert(k.to_string(), ConfigValue::Text(v.to_string()));
    }
    EquipmentConfig::raw(name.to_string(), class.to_string(), raw)
}

// ---------------------------------------------------------------------------
// Stage 1: ScheduledLoad
// ---------------------------------------------------------------------------

/// ScheduledLoad with a constant 1.5 kW power schedule (plug load).
/// Valid signal: LoadFraction (reduces output by fraction).
/// Invalid signal: ThermalSetpoint (not in capabilities).
#[test]
fn lifecycle_scheduled_load() {
    let registry = EquipmentRegistry::new();
    let cfg = config_mixed(
        "Plug Loads",
        "Plug Loads",
        &[
            ("zone_id", 1.0),
            ("sensible_gain_fraction", 0.5),
            ("latent_gain_fraction", 0.1),
            ("power_constant_w", 1500.0),
        ],
        &[("power_schedule_source", "constant")],
    );

    let mut eq = registry
        .create("Plug Loads", cfg.clone())
        .expect("registry must create Plug Loads");
    let env = env_with_zone_temp(21.0);
    eq.init(&cfg, &env).expect("init must succeed");

    let valid = ControlSignal::LoadFraction { fraction: 0.8 };
    let invalid = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    };

    assert_equipment_lifecycle(eq.as_mut(), &env, valid, invalid);
}

/// PortableHeater with a 1.5 kW rated element.
/// Valid signal: PowerSetpoint (commands the element on for the step).
/// Invalid signal: ThermalSetpoint (not in capabilities).
#[test]
fn lifecycle_portable_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Portable Heater");

    let mut eq = registry
        .create("Portable Heater", cfg.clone())
        .expect("registry must create Portable Heater");
    let env = env_for_class("Portable Heater");
    eq.init(&cfg, &env).expect("init must succeed");

    let valid = ControlSignal::PowerSetpoint {
        active_power_w: 1_500.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    };
    let invalid = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    };

    assert_equipment_lifecycle(eq.as_mut(), &env, valid, invalid);
}

// ---------------------------------------------------------------------------
// Stage 2: Battery
// ---------------------------------------------------------------------------

/// Battery with 13.5 kWh capacity, 50% SOC, power setpoint control.
/// Valid signal: PowerSetpoint (discharge at 2 kW).
/// Invalid signal: ThermalSetpoint (not in capabilities).
#[test]
fn lifecycle_battery() {
    let registry = EquipmentRegistry::new();
    let cfg = typed_alias_config(
        "Battery",
        BatteryConfig {
            backed_buses: None,
            equipment_id: None,
            zone_id: None,
            capacity_j: 13.5 * 3.6e6,
            max_charge_w: 5000.0,
            max_discharge_w: 5000.0,
            n_series: None,
            n_parallel: None,
            ah_cell: None,
            v_cell: None,
            cell_resistance_ohm: None,
            pack_voltage_v: None,
            chemistry: None,
            standby_power_w: None,
            self_discharge_pct_per_day: None,
            min_soc: Some(0.15),
            max_soc: Some(0.95),
            initial_soc: Some(0.5),
            initial_cell_temp_c: None,
            import_limit_w: None,
            export_limit_w: None,
            dc_pv: None,
            inverter_ac_limit_w: None,
            dc_dc_efficiency: None,
            heater_power_w: None,
            heater_threshold_c: None,
            min_discharge_temp_c: None,
            full_power_temp_c: None,
            min_charge_temp_c: None,
            cell_thermal_mass_j_per_k: None,
            cell_ua_w_per_k: None,
            inverter_efficiency: None,
            charge_efficiency: None,
            discharge_efficiency: None,
            bms_mode: None,
            grid_export_rule: None,
            power_factor: None,
            inverter_capacity_va: None,
            grid_forming: None,
            min_dwell_steps: 0,
            der_1547: None,
            bypass_mode: false,
            pass_through_limit_w: None,
            bypass_efficiency: None,
            bypass_charge_limit_w: None,
            island_transfer: IslandTransfer::StepLag,
        },
    );

    let mut eq = registry
        .create("Battery", cfg.clone())
        .expect("registry must create Battery");
    let env = default_env();
    eq.init(&cfg, &env).expect("init must succeed");

    let valid = ControlSignal::PowerSetpoint {
        active_power_w: 2.0000,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    };
    let invalid = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: None,
        deadband_c: None,
    };

    assert_equipment_lifecycle(eq.as_mut(), &env, valid, invalid);
}

// ---------------------------------------------------------------------------
// Stage 3: Gas Furnace (Thermostat + Furnace)
// ---------------------------------------------------------------------------

/// Gas Furnace with zone below heating setpoint → must produce thermal output.
/// Valid signal: ThermalSetpoint.
/// Invalid signal: PowerSetpoint (furnaces do not accept direct power setpoints).
#[test]
fn lifecycle_gas_furnace() {
    let registry = EquipmentRegistry::new();
    let cfg = EquipmentConfig::from_typed(
        "Gas Furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: None,
            zone_id: Some(1),
            afue: 0.80,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            capacity_w: 10_000.0,
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fan_power_w_per_m3_s: None,
            ducts: DuctConfig::default(),
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
        },
    )
    .unwrap();

    let mut eq = registry
        .create("Gas Furnace", cfg.clone())
        .expect("registry must create Gas Furnace");
    // Zone below setpoint (18°C) ensures the furnace fires during step().
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).expect("init must succeed");

    let valid = ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: Some(27.0),
        deadband_c: Some(1.0),
    };
    let invalid = ControlSignal::PowerSetpoint {
        active_power_w: 5.0000,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    };

    assert_equipment_lifecycle(eq.as_mut(), &env, valid, invalid);
}

// ---------------------------------------------------------------------------
// Equipment → PortSlots pipeline (within hares-equipment boundary)
//
// NOTE: The full equipment → PortSlots → ElectricalSolver/ThermalSolver
// pipeline requires hares-envelope as a dev-dependency of hares-equipment.
// To avoid adding hares-envelope as a dev-dependency here, those tests live
// in crates/hares-core/tests/ where hares-envelope is already a dependency.
// ---------------------------------------------------------------------------

/// ScheduledLoad step() must write correct sensible and latent thermal gains
/// to the PortSlots accumulator. Validates the cross-layer port writing
/// contract without requiring hares-envelope.
#[test]
fn scheduled_load_writes_positive_thermal_gain_to_port() {
    let registry = EquipmentRegistry::new();
    let cfg = config_mixed(
        "Plug Loads",
        "Plug Loads",
        &[
            ("zone_id", 1.0),
            ("sensible_gain_fraction", 0.5),
            ("latent_gain_fraction", 0.1),
            ("power_constant_w", 1500.0),
        ],
        &[("power_schedule_source", "constant")],
    );

    let mut eq = registry
        .create("Plug Loads", cfg.clone())
        .expect("registry must create Plug Loads");
    let env = env_with_zone_temp(21.0);
    eq.init(&cfg, &env).expect("init");

    // PortSlots wired from equipment.ports() includes thermal for zone 1.
    let mut ports = ports_for(eq.as_ref());
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step");

    let thermal_acc = ports
        .thermal
        .iter()
        .find(|a| a.zone == ZoneId(1))
        .expect("thermal accumulator for zone 1 must exist after step");

    // 1.5 kW × 1000 W/kW × 0.5 sensible_gain_fraction = 750 W sensible.
    let expected_sensible_w = 1.5 * 1_000.0 * 0.5;
    assert!(
        (thermal_acc.sensible_gain_w - expected_sensible_w).abs() < 1.0,
        "sensible_gain_w must be ~{expected_sensible_w} W (1.5 kW × 50%); got {}",
        thermal_acc.sensible_gain_w
    );
    assert!(
        thermal_acc.sensible_gain_w > 0.0,
        "sensible_gain_w must be positive (internal gain adds heat); got {}",
        thermal_acc.sensible_gain_w
    );
    assert!(
        thermal_acc.latent_gain_w > 0.0,
        "latent_gain_w must be positive (1.5 kW × 10%); got {}",
        thermal_acc.latent_gain_w
    );

    // Electrical port must also be populated.
    assert!(
        ports.electrical.load_power_w > 0.0,
        "electrical load must be positive; got {}",
        ports.electrical.load_power_w
    );
    assert!(
        (ports.electrical.load_power_w - 1_500.0).abs() < 1.0,
        "electrical load must be ~1_500 W; got {}",
        ports.electrical.load_power_w
    );
}

#[test]
fn scheduled_load_grid_outage_keeps_reactive_core_output_present_when_configured() {
    let registry = EquipmentRegistry::new();
    let mut cfg = config_mixed(
        "Reactive Plug Loads",
        "Plug Loads",
        &[
            ("zone_id", 1.0),
            ("sensible_gain_fraction", 0.0),
            ("power_constant_w", 1500.0),
        ],
        &[("power_schedule_source", "constant")],
    );
    cfg.zip = Some(hares_physics::zip::ZipLoad::reactive_only(
        0.2, 0.3, 0.5, 0.9,
    ));

    let mut eq = registry
        .create("Plug Loads", cfg.clone())
        .expect("registry must create Plug Loads");
    let mut env = env_with_zone_temp(21.0);
    env.grid.voltage_pu = 0.0;
    eq.init(&cfg, &env).expect("init must succeed");

    let mut ports = ports_for(eq.as_ref());
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step must succeed under outage");

    let co = eq.core_output();
    assert_core_output_contract(eq.descriptor(), co);
    assert_eq!(
        co.flows.reactive_power_var,
        Some(0.0),
        "reactive core output must remain present and zeroed when configured"
    );
}

fn typed_alias_config<T: EquipmentTypedConfig>(name: &str, cfg: T) -> EquipmentConfig {
    let mut out =
        EquipmentConfig::from_typed(name.to_string(), T::equipment_type_name().to_string(), cfg)
            .unwrap();
    out.ochre_class = name.to_string();
    out
}

fn env_with_pv_surface() -> EnvironmentState {
    let mut env = default_env();
    env.weather.solar_irradiance = vec![SurfaceIrradiance {
        surface_id: hares_equipment::pv::surface_id_for_orientation(0.0, 0.0, 5.0)
            .expect("the flat test orientation has a valid surface ID"),
        direct_w_m2: 800.0,
        diffuse_w_m2: 100.0,
        reflected_w_m2: 50.0,
        angle_of_incidence_rad: 0.0,
    }];
    env.weather.ghi_w_m2 = 950.0;
    env.weather.dni_w_m2 = 800.0;
    env.weather.dhi_w_m2 = 100.0;
    env
}

/// The class's config as the dwelling hands it to `init`: carrying the zone
/// map whose indoor (conditioned) role is zone 1, the zone every unit that
/// conditions the dwelling's air serves.
fn config_for_class(class: &str) -> EquipmentConfig {
    let mut cfg = typed_config_for_class(class);
    let mut zone_map = hares_types::ZoneMap::new();
    zone_map
        .insert(hares_types::ZoneRecord::new(
            hares_types::ZoneId(1),
            "conditioned",
            hares_types::SpaceKind::Indoor,
            hares_types::Conditioning::Conditioned,
        ))
        .expect("unique zone record");
    if class == "Multi Head Mini Split" {
        zone_map
            .insert(hares_types::ZoneRecord::new(
                hares_types::ZoneId(2),
                "bedroom",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique second zone record");
    }
    cfg.zone_map = Some(zone_map);
    cfg
}

/// Gives every HVAC config a known static pair without changing the other
/// equipment families' fixtures. Heat-pump flattening still exposes the
/// shared `setpoint` object at the typed payload's top level.
fn set_hvac_static_setpoints(config: &mut EquipmentConfig, heating_c: f64, cooling_c: f64) -> bool {
    let ConfigPayload::Typed { data, .. } = &mut config.payload else {
        return false;
    };
    if let Some(setpoint) = data
        .get_mut("setpoint")
        .and_then(serde_json::Value::as_object_mut)
    {
        setpoint.insert("heating_setpoint_c".to_string(), heating_c.into());
        setpoint.insert("cooling_setpoint_c".to_string(), cooling_c.into());
        return true;
    }
    let Some(heads) = data
        .get_mut("heads")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let mut configured = false;
    for head in heads {
        let Some(head_obj) = head.as_object_mut() else {
            continue;
        };
        let setpoint = head_obj
            .entry("setpoint".to_string())
            .or_insert_with(|| serde_json::json!({}));
        let Some(setpoint_obj) = setpoint.as_object_mut() else {
            continue;
        };
        setpoint_obj.insert("heating_setpoint_c".to_string(), heating_c.into());
        setpoint_obj.insert("cooling_setpoint_c".to_string(), cooling_c.into());
        configured = true;
    }
    configured
}

fn typed_config_for_class(class: &str) -> EquipmentConfig {
    match class {
        "Gas Furnace" => typed_alias_config(
            class,
            GasFurnaceConfig {
                design_airflow_m3_s: None,
                equipment_id: None,
                zone_id: None,
                afue: 0.8,
                fuel_type: FuelType::Gas,
                fraction_load_served: None,
                capacity_w: 8_000.0,
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                fan_power_w_per_m3_s: None,
                ducts: DuctConfig::default(),
                stage_heating_capacities_w: None,
                stage_heating_eirs: None,
                setpoint: HvacSetpointConfig::default(),
            },
        ),
        "Electric Furnace" => typed_alias_config(
            class,
            ElectricFurnaceConfig {
                design_airflow_m3_s: None,
                equipment_id: None,
                zone_id: None,
                eir: 1.0,
                fraction_load_served: None,
                capacity_w: 6_000.0,
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                fan_power_w_per_m3_s: None,
                ducts: DuctConfig::default(),
                setpoint: HvacSetpointConfig::default(),
                secondary_pf: None,
            },
        ),
        "Electric Baseboard" => typed_alias_config(
            class,
            ElectricBaseboardConfig {
                equipment_id: None,
                zone_id: None,
                capacity_w: 2_000.0,
                eir: 1.0,
                fraction_load_served: None,
                setpoint: HvacSetpointConfig::default(),
            },
        ),
        "Portable Heater" => config_mixed(
            class,
            class,
            &[
                ("zone_id", 1.0),
                ("rated_power_w", 1_500.0),
                ("radiant_fraction", 0.0),
                ("deadband_c", 1.0),
            ],
            &[],
        ),
        "Gas Boiler" => typed_alias_config(
            class,
            GasBoilerConfig {
                equipment_id: None,
                zone_id: None,
                loop_id: Some(1),
                afue: 0.82,
                capacity_w: 7_000.0,
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                flow_rate_kg_s: 0.3,
                return_temp_c: 70.0,
                fluid_type: hares_types::FluidType::Water,
                setpoint: HvacSetpointConfig::default(),
                condensing: false,
                ..Default::default()
            },
        ),
        "Electric Boiler" => typed_alias_config(
            class,
            ElectricBoilerConfig {
                equipment_id: None,
                zone_id: None,
                loop_id: Some(1),
                eir: 1.0,
                fraction_load_served: None,
                capacity_w: 7_000.0,
                number_of_speeds: 1,
                fan_power_w: Some(0.0),
                flow_rate_kg_s: 0.3,
                return_temp_c: 70.0,
                fluid_type: hares_types::FluidType::Water,
                setpoint: HvacSetpointConfig::default(),
                secondary_pf: None,
            },
        ),
        "Air Conditioner" => typed_alias_config(
            class,
            CentralAirConditionerConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                equipment_id: None,
                zone_id: None,
                capacity_w: 8_000.0,
                eir: 3.412_141_633 / 14.0,
                shr: Some(0.75),
                number_of_speeds: 1,
                stage_capacities_w: None,
                stage_eirs: None,
                stage_shrs: None,
                fan_power_w: Some(0.0),
                fan_power_w_per_cfm: None,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                airflow_m3_s_per_w: None,
                fraction_load_served: Some(1.0),
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                duct: DuctConfig::default(),
                system_type: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                capacity_biquadratic_coeffs: None,
                eir_biquadratic_coeffs: None,
                eir_plr_coefficients: None,
                cap_ff_coeffs: None,
                eir_ff_coeffs: None,
                charge_defect_ratio: None,
                min_oat_compressor_cooling_c: None,
                economizer: None,
                curves: None,
                secondary_pf: None,
            },
        ),
        "Room AC" => typed_alias_config(
            class,
            RoomAcConfig {
                design_airflow_m3_s: None,
                fan_power_w_per_m3_s: None,
                plf_cd: None,
                equipment_id: None,
                zone_id: None,
                capacity_w: 4_000.0,
                eir: 3.412_141_633 / 10.0,
                setpoint: HvacSetpointConfig::default(),
                hysteresis_c: None,
                airflow_m3_s_per_w: None,
                shr: None,
                startup_cd: None,
                biquadratic_x1_min: None,
                biquadratic_x1_max: None,
                biquadratic_x2_min: None,
                biquadratic_x2_max: None,
                ff_min: None,
                ff_max: None,
                plf_min: None,
                plf_max: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                crankcase_capacity_curve_coeffs: None,
                min_oat_compressor_cooling_c: None,
                fraction_load_served: None,
                curves: None,
                secondary_pf: None,
            },
        ),
        "Dehumidifier" => typed_alias_config(
            class,
            DehumidifierConfig {
                equipment_id: None,
                zone_id: Some(1),
                capacity_liters_per_day: Some(20.0),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: Some(1.0),
                target_rh: Some(0.5),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        ),
        "Heat Pump Heater" | "ASHP Heater" | "MSHP Heater" | "GSHP Heater" | "WSHP Heater" => {
            typed_alias_config(
                class,
                HeatPumpHeaterConfig {
                    reject_unknown_keys: RejectUnknownKeys,
                    common: HeatPumpCommonConfig {
                        design_airflow_m3_s: None,
                        plf_cd: None,
                        speed_control_mode: None,
                        equipment_id: None,
                        zone_id: None,
                        heating_capacity_w: Some(8_000.0),
                        heating_eir: Some(3.412_141_633 / 9.0),
                        stage_heating_capacities_w: None,
                        stage_heating_eirs: None,
                        backup_fuel: None,
                        backup_capacity_w: Some(5_000.0),
                        backup_eir: None,
                        fraction_heating_load_served: Some(1.0),
                        cooling_capacity_w: Some(8_000.0),
                        cooling_eir: Some(3.412_141_633 / 14.0),
                        stage_cooling_capacities_w: None,
                        stage_cooling_eirs: None,
                        fraction_cooling_load_served: Some(1.0),
                        number_of_speeds: 1,
                        is_mini_split: false,
                        shr: Some(0.75),
                        fan_power_w: Some(0.0),
                        fan_power_w_per_cfm: None,
                        airflow_m3_s_per_w: None,
                        setpoint: HvacSetpointConfig::default(),
                        hysteresis_c: None,
                        duct: DuctConfig::default(),
                        biquadratic_x1_min: None,
                        biquadratic_x1_max: None,
                        biquadratic_x2_min: None,
                        biquadratic_x2_max: None,
                        ff_min: None,
                        ff_max: None,
                        plf_min: None,
                        plf_max: None,
                        min_compressor_fraction: None,
                        eir_part_load_benefit: None,
                        er_stages: 1,
                        charge_defect_ratio: None,
                        ..Default::default()
                    },
                    hp_lockout_temp_c: None,
                    er_lockout_temp_c: None,
                    max_oat_supplemental_c: None,
                    er_setpoint_offset_c: None,
                    er_hard_lockout_time_s: None,
                    er_soft_lockout_time_s: None,
                    heating_shr: None,
                    capacity_ratio_at_17f: None,
                    heating_capacity_retention_fraction: None,
                    heating_capacity_retention_temp_c: None,
                    defrost: DefrostConfig::default(),
                    crankcase_capacity_curve_coeffs: None,
                    crankcase_heater_threshold_c: None,
                    crankcase_heater_w: None,
                },
            )
        }
        "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler" | "WSHP Cooler" => typed_alias_config(
            class,
            HeatPumpCoolerConfig {
                reject_unknown_keys: RejectUnknownKeys,
                common: HeatPumpCommonConfig {
                    design_airflow_m3_s: None,
                    plf_cd: None,
                    speed_control_mode: None,
                    equipment_id: None,
                    zone_id: None,
                    heating_capacity_w: Some(8_000.0),
                    heating_eir: Some(3.412_141_633 / 9.0),
                    stage_heating_capacities_w: None,
                    stage_heating_eirs: None,
                    backup_fuel: None,
                    backup_capacity_w: None,
                    backup_eir: None,
                    fraction_heating_load_served: Some(1.0),
                    cooling_capacity_w: Some(8_000.0),
                    cooling_eir: Some(3.412_141_633 / 14.0),
                    stage_cooling_capacities_w: None,
                    stage_cooling_eirs: None,
                    fraction_cooling_load_served: Some(1.0),
                    number_of_speeds: 1,
                    is_mini_split: class == "MSHP Cooler",
                    shr: Some(0.75),
                    fan_power_w: Some(0.0),
                    fan_power_w_per_cfm: None,
                    airflow_m3_s_per_w: None,
                    setpoint: HvacSetpointConfig::default(),
                    hysteresis_c: None,
                    duct: DuctConfig::default(),
                    biquadratic_x1_min: None,
                    biquadratic_x1_max: None,
                    biquadratic_x2_min: None,
                    biquadratic_x2_max: None,
                    ff_min: None,
                    ff_max: None,
                    plf_min: None,
                    plf_max: None,
                    min_compressor_fraction: None,
                    eir_part_load_benefit: None,
                    er_stages: 1,
                    charge_defect_ratio: None,
                    ..Default::default()
                },
                stage_shrs: None,
                crankcase_heater_w: None,
                crankcase_heater_threshold_c: None,
                min_oat_cooling_c: 10.0,
                crankcase_capacity_curve_coeffs: None,
            },
        ),
        "Ideal HVAC" => typed_alias_config(
            class,
            IdealHvacConfig {
                equipment_id: None,
                zone_id: None,
                heating_capacity_w: Some(8_000.0),
                cooling_capacity_w: Some(8_000.0),
                ..IdealHvacConfig::default()
            },
        ),
        "Gas Water Heater" => typed_alias_config(
            class,
            GasWaterHeaterConfig {
                fan_power_w: None,
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: FuelType::Gas,
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: Some(0.8),
                uniform_energy_factor: None,
                setpoint_c: Some(52.0),
                deadband_c: None,
                max_tank_temp_c: None,
                initial_tank_temp_c: None,
                tank_nodes: None,
                heating_capacity_w: Some(12_000.0),
                ua_w_per_k: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: None,
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                pilot_power_w: Some(0.0),
                flue_loss_fraction: None,
                skin_loss_fraction: None,
                ignition_type: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                conversion_efficiency: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                pilot_fraction_to_tank: None,
            },
        ),
        "Resistance Water Heater" | "Electric Resistance Water Heater" => typed_alias_config(
            class,
            ElectricResistanceWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                energy_factor: None,
                uniform_energy_factor: None,
                setpoint_c: Some(52.0),
                deadband_c: None,
                max_tank_temp_c: None,
                initial_tank_temp_c: None,
                tank_nodes: None,
                heating_capacity_w: Some(4_500.0),
                ua_w_per_k: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: None,
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                element_power_w: None,
                max_setpoint_ramp_rate_c_per_min: None,
                element_priority_mode: None,
                jacket_r_value_m2_k_w: None,
                max_combined_power_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                branch_circuit: None,
            },
        ),
        "Tankless Water Heater" => typed_alias_config(
            class,
            TanklessWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: FuelType::Electric,
                energy_factor: Some(0.95),
                uniform_energy_factor: None,
                heating_capacity_w: Some(12_000.0),
                setpoint_c: Some(50.0),
                parasitic_power_w: Some(5.0),
                performance_adjustment: Some(0.92),
                inlet_temp_c: None,
                draw_flow_rate_kg_s: Some(0.2),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                avg_water_draw_l_per_day: None,
                zone_type: None,
                min_flow_kg_s: None,
                min_flow_gpm: None,
                fixture_delivery_temp_c: None,
            },
        ),
        "Gas Tankless Water Heater" => typed_alias_config(
            class,
            TanklessWaterHeaterConfig {
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                fuel_type: FuelType::Gas,
                energy_factor: Some(0.82),
                uniform_energy_factor: None,
                heating_capacity_w: Some(20_000.0),
                setpoint_c: Some(50.0),
                parasitic_power_w: Some(5.0),
                performance_adjustment: Some(0.92),
                inlet_temp_c: None,
                draw_flow_rate_kg_s: Some(0.2),
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                avg_water_draw_l_per_day: None,
                zone_type: None,
                min_flow_kg_s: None,
                min_flow_gpm: None,
                fixture_delivery_temp_c: None,
            },
        ),
        "Heat Pump Water Heater" | "HPWH" => typed_alias_config(
            class,
            HeatPumpWaterHeaterConfig {
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                equipment_id: None,
                zone_id: Some(1),
                loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                cop: Some(2.5),
                backup_element_power_w: Some(4_500.0),
                ua_w_per_k: None,
                setpoint_c: Some(52.0),
                deadband_c: None,
                max_tank_temp_c: None,
                initial_tank_temp_c: None,
                tank_nodes: None,
                tempering_valve_setpoint_c: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_kg_s: None,
                appliance_draw_flow_rate_source: None,
                compressor_power_w: None,
                backup_enable_offset_c: None,
                min_ambient_temp_c: None,
                max_ambient_temp_c: None,
                min_on_time_s: None,
                min_off_time_s: None,
                hp_only_mode: None,
                element_hp_control_mode: None,
                fan_power_w: None,
                parasitic_power_w: None,
                backup_efficiency: None,
                shr: None,
                lost_heat_fraction: None,
                wall_heat_fraction: None,
                capacity_biquadratic_coeffs: None,
                cop_biquadratic_coeffs: None,
                cop_curve_is_normalized: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                fixture_delivery_temp_c: None,
                low_power_hpwh: None,
                uniform_energy_factor: None,
            },
        ),
        "Indirect Tank" => typed_alias_config(
            class,
            IndirectTankConfig {
                equipment_id: None,
                zone_id: Some(1),
                boiler_loop_id: Some(1),
                tank_volume_m3: None,
                tank_height_m: None,
                ua_w_per_k: None,
                hx_ua_w_per_k: Some(150.0),
                setpoint_c: Some(52.0),
                deadband_c: None,
                max_tank_temp_c: None,
                initial_tank_temp_c: None,
                tank_nodes: None,
                draw_flow_rate_kg_s: None,
                avg_water_draw_l_per_day: None,
                draw_flow_rate_source: None,
                mains_temp_c_source: None,
                appliance_draw_flow_rate_source: None,
                performance_adjustment: None,
                zone_type: None,
                first_hour_rating_m3: None,
                jacket_r_value_m2_k_w: None,
                fixture_delivery_temp_c: None,
                hot_draw_temp_c: None,
                boiler_loop_flow_rate_kg_s: None,
            },
        ),
        "Battery" => typed_alias_config(
            class,
            BatteryConfig {
                backed_buses: None,
                equipment_id: None,
                zone_id: None,
                capacity_j: 13.5 * 3.6e6,
                max_charge_w: 5000.0,
                max_discharge_w: 5000.0,
                n_series: None,
                n_parallel: None,
                ah_cell: None,
                v_cell: None,
                cell_resistance_ohm: None,
                pack_voltage_v: None,
                chemistry: None,
                standby_power_w: None,
                self_discharge_pct_per_day: None,
                min_soc: Some(0.15),
                max_soc: Some(0.95),
                initial_soc: Some(0.5),
                initial_cell_temp_c: None,
                import_limit_w: None,
                export_limit_w: None,
                dc_pv: None,
                inverter_ac_limit_w: None,
                dc_dc_efficiency: None,
                heater_power_w: None,
                heater_threshold_c: None,
                min_discharge_temp_c: None,
                full_power_temp_c: None,
                min_charge_temp_c: None,
                cell_thermal_mass_j_per_k: None,
                cell_ua_w_per_k: None,
                inverter_efficiency: None,
                charge_efficiency: None,
                discharge_efficiency: None,
                bms_mode: None,
                grid_export_rule: None,
                power_factor: None,
                inverter_capacity_va: None,
                grid_forming: None,
                min_dwell_steps: 0,
                der_1547: None,
                bypass_mode: false,
                pass_through_limit_w: None,
                bypass_efficiency: None,
                bypass_charge_limit_w: None,
                island_transfer: IslandTransfer::StepLag,
            },
        ),
        "PV" => typed_alias_config(
            class,
            PvConfig {
                equipment_id: None,
                zone_id: None,
                capacity_w: 5000.0,
                tilt_deg: Some(0.0),
                azimuth_deg: Some(0.0),
                mount_location: hares_equipment::PvMountLocation::Roof,
                attached_boundary_id: None,
                module_type: None,
                noct_c: None,
                array_type: None,
                system_losses_fraction: None,
                inverter_efficiency: Some(0.96),
                inverter_capacity_w: Some(5000.0),
                inverter_capacity_va: None,
                power_factor: Some(1.0),
                surface_resolution_deg: Some(360.0),
                sam_lut_path: None,
                soiling: None,
                shading: None,
                arrays: None,
                der_1547: None,
                export_limit_w: None,
                iam: None,
                inverter_model: None,
                bifacial: None,
            },
        ),
        "EV" | "Electric Vehicle" => typed_alias_config(
            class,
            EvConfig {
                equipment_id: None,
                capacity_j: 60.0 * 3.6e6,
                charging_level: Some("L2".to_string()),
                max_charging_power_w: 7200.0,
                charging_efficiency: Some(0.9),
                l1_current_a: None,
                l1_voltage_v: None,
                soc_max: Some(1.0),
                initial_soc: Some(0.5),
                battery_temp_c: Some(20.0),
                min_charge_temp_c: None,
                full_power_temp_c: None,
                heater_power_w: None,
                heater_threshold_c: None,
                thermal_mass_j_per_k: None,
                ua_w_per_k: None,
                n_series: None,
                n_parallel: None,
                cell_resistance_ohm: None,
                v2l_enabled: None,
                v2l_soc_reserve: None,
                v2l_max_discharge_w: None,
                v2g_enabled: None,
                v2g_soc_reserve: None,
                v2g_max_discharge_w: None,
                chemistry: None,
                fuel_economy_j_per_m: None,
                ready_soc: None,
                charging_strategy: None,
                plug_in_policy: None,
                power_limit_w: None,
                initial_connection_state: None,
                driver_mode: None,
                power_factor: None,
                charger_capacity_va: None,
                cc_cv_transition_soc: None,
                charging_priority: None,
                discharge_respects_deadline: true,
                der_1547: None,
            },
        ),
        "Scheduled EV" => config_mixed(
            class,
            class,
            &[
                ("zone_id", 1.0),
                ("power_constant_w", 3600.0),
                ("sensible_gain_fraction", 0.0),
                ("latent_gain_fraction", 0.0),
            ],
            &[("power_schedule_source", "constant")],
        ),
        "Gas Generator" | "Gas Fuel Cell" => typed_alias_config(
            class,
            GeneratorConfig {
                equipment_id: None,
                zone_id: None,
                fuel_type: Some(FuelType::Gas),
                rated_power_w: 6000.0,
                eta_electric: Some(0.3),
                eta_thermal: Some(0.0),
                eta_jacket_water: None,
                eta_lube_oil: None,
                eta_exhaust: None,
                // The hardcoded fallback curve is gone: a curve config
                // without points is a typed error, so the alias fixture
                // carries the shipped defaults curve's points.
                efficiency_curve_points: Some(vec![
                    hares_equipment::GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 0.0,
                        efficiency_ratio: 0.0,
                    },
                    hares_equipment::GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 0.1,
                        efficiency_ratio: 0.47,
                    },
                    hares_equipment::GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 0.333,
                        efficiency_ratio: 0.78,
                    },
                    hares_equipment::GeneratorEfficiencyCurvePoint {
                        capacity_ratio: 1.0,
                        efficiency_ratio: 1.0,
                    },
                ]),
                efficiency_type: None,
                delta_w_per_s: Some(1000.0),
                capacity_min_w: Some(0.0),
                grid_import_limit_w: Some(0.0),
                export_limit_w: Some(0.0),
                loop_id: Some(1),
                flow_rate_kg_s: None,
                supply_temp_c: None,
                return_temp_c: None,
                inverter_efficiency: None,
                stack_temp_c: None,
                stack_cooler_r0: None,
                stack_cooler_r1: None,
                stack_cooler_r2: None,
                stack_cooler_r3: None,
                stack_nominal_temp_c: None,
                heat_rec_max_temp_c: None,
                no_load_fuel_fraction: None,
                grid_forming: None,
                standby_mode: None,
                parasitic_fraction: None,
            },
        ),
        "HRV" => typed_alias_config(
            class,
            VentilationConfig {
                equipment_id: None,
                zone_id: None,
                flow_rate_m3_s: 0.03,
                fan_power_w: Some(40.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.7),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("hrv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        ),
        "ERV" => typed_alias_config(
            class,
            VentilationConfig {
                equipment_id: None,
                zone_id: None,
                flow_rate_m3_s: 0.03,
                fan_power_w: Some(40.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.7),
                latent_effectiveness: Some(0.5),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("erv".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        ),
        "Ventilation Fan" => typed_alias_config(
            class,
            VentilationConfig {
                equipment_id: None,
                zone_id: None,
                flow_rate_m3_s: 0.03,
                fan_power_w: Some(40.0),
                supply_fan_power_w: None,
                exhaust_fan_power_w: None,
                sensible_effectiveness: Some(0.0),
                latent_effectiveness: Some(0.0),
                bypass_temp_min_c: None,
                bypass_temp_max_c: None,
                bypass_indoor_min_temp_c: None,
                defrost_temp_c: None,
                defrost_initial_time_fraction: None,
                defrost_time_increase_rate_per_k: None,
                ventilation_type: Some("exhaust_fan".to_string()),
                balanced: None,
                hours_in_operation: None,
            },
        ),
        "Protocol Bridge" => typed_alias_config(
            class,
            ProtocolBridgeConfig {
                equipment_id: None,
                registered_protocols: vec![],
                handlers: vec![],
            },
        ),
        "Multi Head Mini Split" => hares_equipment::sample_config::sample_config_for_class(class)
            .expect("the multi-head sample config builds"),
        "EventBasedLoad" | "Clothes Washer" | "Dishwasher" | "Clothes Dryer" | "Cooking Range"
        | "Microwave" => config_mixed(
            class,
            class,
            &[
                ("zone_id", 1.0),
                ("active_power_w", 1000.0),
                ("sensible_gain_fraction", 0.0),
            ],
            &[("event_window_source", "constant")],
        )
        .with_rng_stream(RngStream::event_load(dwelling_seed(0, 0), class)),
        _ => config_mixed(
            class,
            class,
            &[
                ("zone_id", 1.0),
                ("power_constant_w", 1000.0),
                ("sensible_gain_fraction", 0.3),
                ("latent_gain_fraction", 0.1),
            ],
            &[("power_schedule_source", "constant")],
        ),
    }
}

fn env_for_class(class: &str) -> EnvironmentState {
    if class == "Multi Head Mini Split" {
        let mut env = env_with_zone_temp(21.0);
        env.zones.push(hares_types::ZoneState::new(
            ZoneId(2),
            21.0,
            env.zones[0].humidity_ratio,
            env.zones[0].volume_m3,
        ));
        return env;
    }
    if class == "PV" {
        env_with_pv_surface()
    } else if matches!(
        class,
        "Gas Furnace"
            | "Electric Furnace"
            | "Electric Baseboard"
            | "Gas Boiler"
            | "Electric Boiler"
            | "Heat Pump Heater"
            | "ASHP Heater"
            | "MSHP Heater"
            | "GSHP Heater"
            | "WSHP Heater"
            | "Portable Heater"
            | "Ideal HVAC"
    ) {
        env_with_zone_temp(18.0)
    } else if matches!(
        class,
        "Air Conditioner"
            | "Room AC"
            | "ASHP Cooler"
            | "MSHP Cooler"
            | "GSHP Cooler"
            | "WSHP Cooler"
    ) {
        env_with_zone_temp(30.0)
    } else if class == "Dehumidifier" {
        // Keep the zone unambiguously above the dehumidifier's upper deadband
        // rather than near the default environment's humidity edge.
        env_builder().humidity_ratio(0.014).build()
    } else {
        default_env()
    }
}

#[test]
fn lifecycle_resistance_water_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Resistance Water Heater");
    let mut eq = registry
        .create("Resistance Water Heater", cfg.clone())
        .expect("create resistance water heater");
    let env = env_for_class("Resistance Water Heater");
    eq.init(&cfg, &env).expect("init resistance water heater");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(52.0),
            cooling_setpoint_c: None,
            deadband_c: Some(2.0),
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn lifecycle_gas_water_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Gas Water Heater");
    let mut eq = registry
        .create("Gas Water Heater", cfg.clone())
        .expect("create gas water heater");
    let env = env_for_class("Gas Water Heater");
    eq.init(&cfg, &env).expect("init gas water heater");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(52.0),
            cooling_setpoint_c: None,
            deadband_c: Some(2.0),
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn lifecycle_heat_pump_water_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Heat Pump Water Heater");
    let mut eq = registry
        .create("Heat Pump Water Heater", cfg.clone())
        .expect("create hpwh");
    let env = env_for_class("Heat Pump Water Heater");
    eq.init(&cfg, &env).expect("init hpwh");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(52.0),
            cooling_setpoint_c: None,
            deadband_c: Some(2.0),
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn lifecycle_tankless_water_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Tankless Water Heater");
    let mut eq = registry
        .create("Tankless Water Heater", cfg.clone())
        .expect("create tankless");
    let env = env_for_class("Tankless Water Heater");
    eq.init(&cfg, &env).expect("init tankless");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(50.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn lifecycle_gas_tankless_water_heater() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Gas Tankless Water Heater");
    let mut eq = registry
        .create("Gas Tankless Water Heater", cfg.clone())
        .expect("create gas tankless");
    let env = env_for_class("Gas Tankless Water Heater");
    eq.init(&cfg, &env).expect("init gas tankless");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(50.0),
            cooling_setpoint_c: None,
            deadband_c: None,
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn lifecycle_indirect_tank() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("Indirect Tank");
    let mut eq = registry
        .create("Indirect Tank", cfg.clone())
        .expect("create indirect tank");
    let env = env_for_class("Indirect Tank");
    eq.init(&cfg, &env).expect("init indirect tank");
    assert_equipment_lifecycle(
        eq.as_mut(),
        &env,
        ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(52.0),
            cooling_setpoint_c: None,
            deadband_c: Some(2.0),
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1.0000,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        },
    );
}

#[test]
fn all_registered_equipment_core_output_matches_capabilities_and_ports() {
    let registry = EquipmentRegistry::new();
    for class in registry.known_names() {
        let cfg = config_for_class(class);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));

        let mut ports = ports_for(eq.as_ref());
        eq.update_control(&env);
        eq.step(&env, Duration::from_secs(60), &mut ports)
            .unwrap_or_else(|e| panic!("step failed for '{class}': {e}"));

        let desc = eq.descriptor();
        let co = eq.core_output();
        assert_core_output_contract(desc, co);

        if desc.core_capabilities.contains(CoreCapabilities::ELECTRIC) {
            let core_kw = co
                .flows
                .electric_w
                .expect("validated electric capability must have core electric output")
                .net_consumption_w();
            let port_w = ports.electrical.net_active_w();
            assert!(
                (core_kw - port_w).abs() < 1.0,
                "core_output vs electrical ports mismatch for '{class}': core={core_kw}, ports={port_w}"
            );
        }

        // Any cooling-family equipment that writes latent removal to its
        // thermal ports must publish the same latent cooling on its core
        // output; a `None` or mismatched value is invisible to actors
        // reading `EnvironmentState::equipment_core`.
        if desc.end_use.is_cooling_family() {
            let port_latent_w: f64 = ports.thermal.iter().map(|t| t.latent_gain_w).sum();
            if class == "Dehumidifier" {
                assert!(
                    port_latent_w < 0.0,
                    "the dehumidifier fixture must run latent removal so the \
                     latent-flow check is non-vacuous, got {port_latent_w} W"
                );
            }
            if port_latent_w < 0.0 {
                let core_latent_w = co.flows.latent_cooling_w.unwrap_or_else(|| {
                    panic!(
                        "'{class}' writes negative latent thermal port flow \
                         ({port_latent_w} W) but publishes no \
                         CoreOutput.flows.latent_cooling_w"
                    )
                });
                assert!(
                    (core_latent_w - port_latent_w).abs() < 1.0,
                    "core_output vs thermal latent ports mismatch for '{class}': \
                     core={core_latent_w}, ports={port_latent_w}"
                );
            }
        }
    }
}

/// Fixtures that genuinely perform no port writes in this default control
/// state: the protocol bridge only forwards host signals and declares no
/// ports, so its complete step leaves the layout untouched.
fn fixture_writes_no_ports(class: &str) -> bool {
    matches!(class, "Protocol Bridge")
}

/// Asserts at least one slot selected by `scope` changed across the step.
fn assert_scoped_activity(
    before: &PortSlots,
    after: &PortSlots,
    scope: &PortSlotScope,
    label: &str,
) {
    let classes = scope.classes();
    let thermal_changed = classes.contains(PortScopeClasses::THERMAL)
        && scope
            .thermal_indices()
            .iter()
            .any(|&index| after.thermal[index] != before.thermal[index]);
    let electrical_main_changed = classes.contains(PortScopeClasses::ELECTRICAL_MAIN)
        && after.electrical != before.electrical;
    let electrical_sub_bus_changed = classes.contains(PortScopeClasses::ELECTRICAL_SUB_BUS)
        && scope
            .electrical_sub_bus_indices()
            .iter()
            .any(|&index| after.electrical_sub_buses[index] != before.electrical_sub_buses[index]);
    let fuel_changed = classes.contains(PortScopeClasses::FUEL)
        && ALL_FUEL_TYPES
            .iter()
            .any(|&fuel| after.fuel.get(fuel) != before.fuel.get(fuel));
    let fluid_changed = classes.contains(PortScopeClasses::FLUID)
        && scope
            .fluid_indices()
            .iter()
            .any(|&index| after.fluid[index] != before.fluid[index]);
    let custom_changed = classes.contains(PortScopeClasses::CUSTOM)
        && scope
            .custom_indices()
            .iter()
            .any(|&index| after.custom[index] != before.custom[index]);
    let humidity_changed = classes.contains(PortScopeClasses::HUMIDITY)
        && scope
            .humidity_indices()
            .iter()
            .any(|&index| after.humidity[index] != before.humidity[index]);
    assert!(
        thermal_changed
            || electrical_main_changed
            || electrical_sub_bus_changed
            || fuel_changed
            || fluid_changed
            || custom_changed
            || humidity_changed,
        "'{label}': the step wrote no port contribution inside its declared scope"
    );
}

/// Control commands that activate an otherwise-idle fixture in this
/// registry-wide test; unlisted classes run from their default configuration.
fn fixture_controls(eq: &dyn Equipment, class: &str) -> Vec<ControlSignal> {
    match class {
        "Gas Generator" | "Gas Fuel Cell" => vec![ControlSignal::PowerSetpoint {
            active_power_w: 1_000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        }],
        "Portable Heater" => vec![ControlSignal::PowerSetpoint {
            active_power_w: 1_500.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        }],
        "Multi Head Mini Split" => match eq.zone_bindings() {
            EquipmentZoneBindings::Many(zones) => zones
                .iter()
                .flat_map(|&zone| {
                    [
                        ControlSignal::ZoneThermalSetpoint {
                            zone,
                            heating_setpoint_c: Some(25.0),
                            cooling_setpoint_c: Some(28.0),
                            deadband_c: Some(1.0),
                        },
                        ControlSignal::IdealCapacityForZone(IdealZoneCapacity {
                            zone,
                            capacity_w: 1_000.0,
                            degraded: false,
                        }),
                    ]
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Steps one opted-in built-in against the populated sentinel layout and
/// asserts every unscoped slot stayed bit-for-bit unchanged, plus at least one
/// in-scope slot changed unless the fixture genuinely writes no ports.
fn assert_declared_scope_step(
    eq: &mut Box<dyn Equipment>,
    env: &EnvironmentState,
    class: &str,
    label: &str,
) -> PortSlots {
    assert!(
        eq.writes_only_declared_ports(),
        "'{label}' must opt into the declared-write boundary"
    );
    let single_zone = match eq.zone_bindings() {
        EquipmentZoneBindings::Single(zone) => Some(zone),
        _ => None,
    };
    let bound_zones: &[ZoneId] = match eq.zone_bindings() {
        EquipmentZoneBindings::Many(zones) => zones,
        EquipmentZoneBindings::Single(_) => single_zone.as_slice(),
        EquipmentZoneBindings::None => &[],
    };
    let mut layout = sentinel_layout(eq.as_ref());
    let scope = PortSlotScope::resolve(
        &layout,
        eq.ports(),
        eq.descriptor().core_capabilities,
        &eq.descriptor().end_use,
        bound_zones,
    )
    .unwrap_or_else(|| panic!("'{label}' declared slots did not resolve against the layout"));
    let sentinel_count = fill_unscoped_sentinels(&mut layout, &scope);
    assert!(
        sentinel_count > 0,
        "'{label}': the populated layout must carry unscoped sentinel slots"
    );
    let before = layout.clone();

    for signal in fixture_controls(eq.as_ref(), class) {
        eq.apply_control(&signal)
            .unwrap_or_else(|err| panic!("'{label}': fixture control rejected: {err}"));
    }
    eq.update_control(env);
    eq.step(env, Duration::from_secs(60), &mut layout)
        .unwrap_or_else(|e| panic!("step failed for '{label}' on the populated layout: {e}"));

    assert_unscoped_preserved(&before, &layout, &scope);
    if !fixture_writes_no_ports(class) {
        assert_scoped_activity(&before, &layout, &scope, label);
    }
    layout
}

/// Every registered built-in equipment opts into the declared-write boundary
/// and, when stepped against a populated multi-zone/multi-bus/multi-fuel/
/// multi-fluid/multi-humidity/multi-custom layout, leaves every unscoped
/// sentinel slot bit-for-bit untouched. Electrical classes run on both the
/// main bus and a declared sub-bus, so the scoped sub-bus path leaves the
/// unscoped main accumulator untouched too.
#[test]
fn every_opted_in_built_in_equipment_writes_only_its_declared_port_scope() {
    let registry = EquipmentRegistry::new();
    let mut opted_in_classes = 0;
    for class in registry.known_names() {
        let cfg = config_for_class(class);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));
        assert_declared_scope_step(&mut eq, &env, class, class);
        opted_in_classes += 1;

        if eq
            .ports()
            .iter()
            .any(|decl| decl.port_type == hares_types::PortType::Electrical)
        {
            let mut sub_cfg = config_for_class(class);
            sub_cfg.electrical_bus_id = BusId(7);
            let mut sub_env = env.clone();
            sub_env
                .grid
                .set_sub_bus(hares_types::SubBusGridState::new(BusId(7)));
            let mut sub_eq = registry
                .create(class, sub_cfg.clone())
                .unwrap_or_else(|e| panic!("sub-bus create failed for '{class}': {e}"));
            sub_eq
                .init(&sub_cfg, &sub_env)
                .unwrap_or_else(|e| panic!("sub-bus init failed for '{class}': {e}"));
            assert_declared_scope_step(&mut sub_eq, &sub_env, class, &format!("{class} (sub-bus)"));
        }
    }
    assert!(
        opted_in_classes >= 20,
        "the registry-wide check must exercise the built-in equipment population"
    );
}

/// A battery whose input is a sub-bus and whose outage scope is MAIN writes
/// its islanded contribution to MAIN, so that bus belongs in its declared
/// scope even though the dwelling's topology rejects this placement.
#[test]
fn main_backed_battery_on_a_sub_bus_declares_its_outage_write_scope() {
    let mut typed = config_for_class("Battery")
        .typed::<BatteryConfig>()
        .expect("the battery fixture has a typed config");
    typed.backed_buses = Some(vec![BusId::MAIN]);
    let mut cfg = EquipmentConfig::from_typed("Battery".to_string(), "Battery".to_string(), typed)
        .expect("the MAIN-backed battery config is valid");
    cfg.electrical_bus_id = BusId(7);
    let registry = EquipmentRegistry::new();
    let mut eq = registry
        .create("Battery", cfg.clone())
        .expect("create MAIN-backed battery");
    let mut env = default_env();
    env.grid.voltage_pu = 0.0;
    env.grid.island_bus_voltage_pu = Some(1.0);
    eq.init(&cfg, &env).expect("init MAIN-backed battery");
    eq.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: -2_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("command battery discharge");

    let ports =
        assert_declared_scope_step(&mut eq, &env, "Battery", "MAIN-backed battery on sub-bus");
    assert!(
        ports.electrical.generation_power_w < 0.0,
        "the outage step must actually discharge onto MAIN"
    );
}

/// The common bus sidecar reaches every registered electrical declaration,
/// including wrapper types whose inner core owns the declaration. A
/// portless class (an indirect tank, a protocol bridge) declares no
/// electrical bus and rejects a non-main assignment, so it is discovered on
/// the default bus and skipped.
#[test]
fn all_registered_electrical_equipment_declares_the_configured_bus() {
    let registry = EquipmentRegistry::new();
    let mut electrical_classes = 0;
    for class in registry.known_names() {
        let env = env_for_class(class);
        let default_cfg = config_for_class(class);
        let mut default_equipment = registry
            .create(class, default_cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        default_equipment
            .init(&default_cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));
        if !default_equipment
            .ports()
            .iter()
            .any(|decl| decl.port_type == hares_types::PortType::Electrical)
        {
            continue;
        }

        let mut cfg = config_for_class(class);
        cfg.electrical_bus_id = BusId(1);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));

        let electrical_ports: Vec<_> = eq
            .ports()
            .iter()
            .filter(|decl| decl.port_type == hares_types::PortType::Electrical)
            .collect();
        electrical_classes += 1;
        assert!(
            electrical_ports
                .iter()
                .all(|decl| decl.electrical_bus_id == Some(BusId(1))),
            "'{class}' did not stamp its configured bus onto every electrical declaration"
        );
        assert_eq!(
            eq.electrical_bus_id(),
            BusId(1),
            "'{class}' must read the same bus back through the Equipment boundary"
        );
    }
    assert!(
        electrical_classes >= 20,
        "the registry-wide check must exercise the electrical population"
    );
}

/// Every registered type's thermostat band class and setpoint axes agree:
/// an HVAC thermostat (a cycling or ideal band) declares the setpoints it
/// serves, a single-purpose unit the one its end use names and only the
/// ideal unit both; a tank (moved by an absolute setpoint, not a delta)
/// and a type without a band declare none.
#[test]
fn every_registered_thermostat_declares_the_setpoints_it_serves() {
    let registry = EquipmentRegistry::new();
    let mut with_axes = Vec::new();
    for class in registry.known_names() {
        let cfg = config_for_class(class);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));
        let band = eq.thermostat_band_class();
        let axes = eq.thermostat_axes();
        assert_eq!(
            band.is_some_and(|c| c != ThermostatBandClass::Tank),
            axes.is_some(),
            "'{class}': band {band:?}, axes {axes:?}"
        );
        match axes {
            Some(ThermostatAxes::One(axis)) => assert_eq!(
                ThermostatAxis::of_end_use(&eq.descriptor().end_use),
                Some(axis),
                "'{class}' serves the axis its end use names"
            ),
            Some(ThermostatAxes::Both) if class == "Multi Head Mini Split" => {
                assert_eq!(band, Some(ThermostatBandClass::Cycling))
            }
            Some(ThermostatAxes::Both) => assert_eq!(band, Some(ThermostatBandClass::Ideal)),
            None => continue,
        }
        with_axes.push(class.to_string());
    }
    assert!(
        with_axes.len() >= 10,
        "the registry must build its HVAC thermostats: {with_axes:?}"
    );
}

/// Every HVAC thermostat reports a setpoint state through the `Equipment`
/// boundary, and no non-HVAC equipment does: the inspection surface is
/// reachable exactly where a thermostat exists, with the axes the unit
/// declares served and the others `None`.
#[test]
fn every_hvac_thermostat_reports_a_setpoint_state() {
    let registry = EquipmentRegistry::new();
    let mut with_state = Vec::new();
    for class in registry.known_names() {
        let mut cfg = config_for_class(class);
        let configured = set_hvac_static_setpoints(&mut cfg, 19.25, 26.75);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));

        let axes = eq.thermostat_axes();
        let state = eq.thermostat_setpoint_state();
        assert_eq!(
            state.is_some(),
            axes.is_some(),
            "'{class}': axes {axes:?}, setpoint state {state:?}"
        );
        let Some(axes) = axes else { continue };
        assert!(
            configured,
            "'{class}': the fixture must set its static pair"
        );
        let state = state.expect("an HVAC thermostat reports a setpoint state");
        let expected_heating = axes.serves(ThermostatAxis::Heating).then_some(19.25);
        let expected_cooling = axes.serves(ThermostatAxis::Cooling).then_some(26.75);
        assert_eq!(
            state.scheduled_heating_c, expected_heating,
            "'{class}': scheduled heating must preserve its configured value and axis mask"
        );
        assert_eq!(
            state.scheduled_cooling_c, expected_cooling,
            "'{class}': scheduled cooling must preserve its configured value and axis mask"
        );
        assert_eq!(
            state.runtime_heating_c, None,
            "'{class}': no heating override"
        );
        assert_eq!(
            state.runtime_cooling_c, None,
            "'{class}': no cooling override"
        );
        assert_eq!(state.effective_heating_c(), expected_heating);
        assert_eq!(state.effective_cooling_c(), expected_cooling);

        let zone_scoped = eq
            .descriptor()
            .control_capabilities
            .contains(ControlCapabilities::ZONE_SCOPED_CONTROL);
        let (heating_setpoint_c, cooling_setpoint_c) = match axes {
            ThermostatAxes::One(ThermostatAxis::Heating) | ThermostatAxes::Both => {
                (Some(0.0), None)
            }
            ThermostatAxes::One(ThermostatAxis::Cooling) => (None, Some(0.0)),
        };
        let zero_signal = if zone_scoped {
            ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(1),
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c: None,
            }
        } else {
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c,
                cooling_setpoint_c,
                deadband_c: None,
            }
        };
        eq.apply_control(&zero_signal)
            .unwrap_or_else(|e| panic!("'{class}': zero setpoint rejected: {e}"));
        let zero_state = eq
            .thermostat_setpoint_state()
            .expect("an HVAC thermostat reports a setpoint state");
        assert_eq!(
            zero_state.runtime_heating_c, heating_setpoint_c,
            "'{class}'"
        );
        assert_eq!(
            zero_state.runtime_cooling_c, cooling_setpoint_c,
            "'{class}'"
        );
        if heating_setpoint_c.is_some() {
            assert_eq!(zero_state.effective_heating_c(), Some(0.0), "'{class}'");
        }
        if cooling_setpoint_c.is_some() {
            assert_eq!(zero_state.effective_cooling_c(), Some(0.0), "'{class}'");
        }

        if axes == ThermostatAxes::Both {
            if zone_scoped {
                eq.apply_control(&ControlSignal::ZoneThermalSetpoint {
                    zone: ZoneId(1),
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .expect("release the heating override");
                eq.apply_control(&ControlSignal::ZoneThermalSetpoint {
                    zone: ZoneId(1),
                    heating_setpoint_c: None,
                    cooling_setpoint_c: Some(0.0),
                    deadband_c: None,
                })
                .expect("a zero cooling override is valid");
            } else {
                eq.apply_control(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                    deadband_c: None,
                })
                .expect("release the heating override");
                eq.apply_control(&ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: None,
                    cooling_setpoint_c: Some(0.0),
                    deadband_c: None,
                })
                .expect("a zero cooling override is valid");
            }
            let cooling_state = eq
                .thermostat_setpoint_state()
                .expect("an HVAC thermostat reports a setpoint state");
            assert_eq!(cooling_state.runtime_cooling_c, Some(0.0));
            assert_eq!(cooling_state.effective_cooling_c(), Some(0.0));
        }
        with_state.push(class.to_string());
    }
    assert!(
        with_state.len() >= 15,
        "the registry must build its HVAC thermostats: {with_state:?}"
    );
}

/// Each HVAC class wires its demand-response offset into the inspection
/// surface, composed per the class's own rule: a Moderate event moves the
/// runtime tier on the served axis by the class's offset, and Normal
/// releases it. The offset composes onto the class's own base tier, which
/// an explicit override tells apart: the simple heating units compose onto
/// the scheduled tier, every other class onto the current effective tier.
#[test]
fn every_hvac_class_reports_its_active_demand_response_offset() {
    // The classes whose dispatch composes the DR offset onto the scheduled
    // tier (`helpers::update_heating_control`); every other DR-capable HVAC
    // class composes it onto the current effective tier.
    const SCHEDULED_TIER_DR_CLASSES: &[&str] = &[
        "Gas Furnace",
        "Electric Furnace",
        "Electric Baseboard",
        "Gas Boiler",
        "Electric Boiler",
    ];
    let registry = EquipmentRegistry::new();
    let mut with_dr = Vec::new();
    for class in registry.known_names() {
        let cfg = config_for_class(class);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));
        let Some(axes) = eq.thermostat_axes() else {
            continue;
        };
        if !eq
            .descriptor()
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE)
        {
            continue;
        }
        if axes == ThermostatAxes::Both
            && eq
                .descriptor()
                .control_capabilities
                .contains(ControlCapabilities::ZONE_SCOPED_CONTROL)
        {
            let state = eq
                .thermostat_setpoint_state()
                .expect("dual-axis composite reports a setpoint state");
            let scheduled_heating = state.scheduled_heating_c.expect("heating axis");
            let scheduled_cooling = state.scheduled_cooling_c.expect("cooling axis");
            for (level, heating_offset, cooling_offset) in [
                (DRLevel::Moderate, -1.0, 1.0),
                (DRLevel::High, -2.0, 2.0),
                (DRLevel::Critical, -3.0, 3.0),
            ] {
                eq.apply_control(&ControlSignal::DemandResponse {
                    level,
                    duration_s: None,
                })
                .unwrap_or_else(|e| panic!("'{class}': {level:?} DR rejected: {e}"));
                let state = eq
                    .thermostat_setpoint_state()
                    .expect("dual-axis composite reports a setpoint state");
                assert_eq!(
                    state.runtime_heating_c,
                    Some(scheduled_heating + heating_offset),
                    "'{class}': {level:?} heating DR offset"
                );
                assert_eq!(
                    state.runtime_cooling_c,
                    Some(scheduled_cooling + cooling_offset),
                    "'{class}': {level:?} cooling DR offset"
                );
            }
            eq.apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::GridEmergency,
                duration_s: None,
            })
            .unwrap();
            let state = eq.thermostat_setpoint_state().unwrap();
            assert_eq!(state.runtime_heating_c, None);
            assert_eq!(state.runtime_cooling_c, None);
            eq.apply_control(&ControlSignal::DemandResponse {
                level: DRLevel::Normal,
                duration_s: None,
            })
            .unwrap();
            eq.apply_control(&ControlSignal::ZoneThermalSetpoint {
                zone: ZoneId(1),
                heating_setpoint_c: Some(18.0),
                cooling_setpoint_c: Some(30.0),
                deadband_c: None,
            })
            .unwrap_or_else(|e| panic!("'{class}': zone setpoint rejected: {e}"));
            let state = eq.thermostat_setpoint_state().unwrap();
            assert_eq!(state.runtime_heating_c, Some(18.0));
            assert_eq!(state.runtime_cooling_c, Some(30.0));
            continue;
        }
        let axis = match axes {
            ThermostatAxes::One(axis) => axis,
            ThermostatAxes::Both => panic!("'{class}': a dual-axis unit has no single DR rule"),
        };
        let (scheduled, offset_c, explicit_c) = match axis {
            ThermostatAxis::Heating => (
                eq.thermostat_setpoint_state()
                    .expect("hvac state")
                    .scheduled_heating_c
                    .expect("served heating axis"),
                -1.0,
                18.0,
            ),
            ThermostatAxis::Cooling => (
                eq.thermostat_setpoint_state()
                    .expect("hvac state")
                    .scheduled_cooling_c
                    .expect("served cooling axis"),
                1.0,
                30.0,
            ),
        };
        let runtime_of = |eq: &dyn Equipment, axis: ThermostatAxis| -> Option<f64> {
            let state = eq.thermostat_setpoint_state().expect("hvac state");
            match axis {
                ThermostatAxis::Heating => state.runtime_heating_c,
                ThermostatAxis::Cooling => state.runtime_cooling_c,
            }
        };
        let apply_dr = |eq: &mut dyn Equipment, level: DRLevel| {
            eq.apply_control(&ControlSignal::DemandResponse {
                level,
                duration_s: None,
            })
            .unwrap_or_else(|e| panic!("'{class}': {level:?} DR rejected: {e}"));
            // The simple heating units install their offset in update_control;
            // run the dispatch so every class has applied its rule.
            eq.update_control(&env);
        };

        // Moderate moves the runtime tier off the scheduled one.
        apply_dr(eq.as_mut(), DRLevel::Moderate);
        assert_eq!(
            runtime_of(eq.as_ref(), axis),
            Some(scheduled + offset_c),
            "'{class}': Moderate DR must move the runtime tier by {offset_c} C"
        );

        // GridEmergency sheds the unit without a setpoint offset. Entering
        // it from an offset event must not report the previous event's tier.
        apply_dr(eq.as_mut(), DRLevel::GridEmergency);
        assert_eq!(
            runtime_of(eq.as_ref(), axis),
            None,
            "'{class}': GridEmergency must not retain the previous DR offset"
        );

        // Normal releases it.
        apply_dr(eq.as_mut(), DRLevel::Normal);
        assert_eq!(
            runtime_of(eq.as_ref(), axis),
            None,
            "'{class}': Normal DR must release the runtime tier"
        );

        // An explicit override alone is the runtime tier.
        eq.apply_control(&ControlSignal::ThermalSetpoint {
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(30.0),
            deadband_c: None,
        })
        .unwrap_or_else(|e| panic!("'{class}': ThermalSetpoint rejected: {e}"));
        assert_eq!(
            runtime_of(eq.as_ref(), axis),
            Some(explicit_c),
            "'{class}': an explicit override is the runtime tier"
        );

        // DR composes onto the class's own base tier: the explicit override
        // distinguishes the two rules.
        apply_dr(eq.as_mut(), DRLevel::Moderate);
        let base = if SCHEDULED_TIER_DR_CLASSES.contains(&class) {
            scheduled
        } else {
            explicit_c
        };
        assert_eq!(
            runtime_of(eq.as_ref(), axis),
            Some(base + offset_c),
            "'{class}': Moderate DR must compose onto its own base tier"
        );
        with_dr.push(class.to_string());
    }
    assert!(
        with_dr.len() >= 14,
        "the registry must exercise every DR-capable HVAC class: {with_dr:?}"
    );
}

/// A disabled axis stays disabled through the public equipment boundary,
/// including while DR is active. In particular, the effective-tier DR classes
/// must not turn the disabled sentinel into an ordinary shifted temperature.
#[test]
fn every_hvac_class_preserves_disabled_setpoints_during_demand_response() {
    let registry = EquipmentRegistry::new();
    let mut with_disabled_state = Vec::new();
    let mut with_dr = Vec::new();
    for class in registry.known_names() {
        let mut cfg = config_for_class(class);
        let configured = set_hvac_static_setpoints(&mut cfg, -999.0, 999.0);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));
        let Some(axes) = eq.thermostat_axes() else {
            continue;
        };
        assert!(configured, "'{class}': the fixture must disable its axes");

        let assert_disabled = |eq: &dyn Equipment, runtime_disabled: bool| {
            let state = eq
                .thermostat_setpoint_state()
                .expect("an HVAC thermostat reports a setpoint state");
            if axes.serves(ThermostatAxis::Heating) {
                assert_eq!(state.scheduled_heating_c, Some(-999.0), "'{class}'");
                assert_eq!(state.effective_heating_c(), None, "'{class}'");
                assert_eq!(
                    state.runtime_heating_c,
                    runtime_disabled.then_some(-999.0),
                    "'{class}'"
                );
            } else {
                assert_eq!(state.scheduled_heating_c, None, "'{class}'");
                assert_eq!(state.runtime_heating_c, None, "'{class}'");
            }
            if axes.serves(ThermostatAxis::Cooling) {
                assert_eq!(state.scheduled_cooling_c, Some(999.0), "'{class}'");
                assert_eq!(state.effective_cooling_c(), None, "'{class}'");
                assert_eq!(
                    state.runtime_cooling_c,
                    runtime_disabled.then_some(999.0),
                    "'{class}'"
                );
            } else {
                assert_eq!(state.scheduled_cooling_c, None, "'{class}'");
                assert_eq!(state.runtime_cooling_c, None, "'{class}'");
            }
        };

        assert_disabled(eq.as_ref(), false);
        with_disabled_state.push(class.to_string());
        if !eq
            .descriptor()
            .control_capabilities
            .contains(ControlCapabilities::DEMAND_RESPONSE)
        {
            continue;
        }
        eq.apply_control(&ControlSignal::DemandResponse {
            level: DRLevel::Moderate,
            duration_s: None,
        })
        .unwrap_or_else(|e| panic!("'{class}': Moderate DR rejected: {e}"));
        eq.update_control(&env);
        assert_disabled(eq.as_ref(), true);
        with_dr.push(class.to_string());
    }
    assert!(
        with_disabled_state.len() >= 15,
        "the registry must exercise every HVAC class: {with_disabled_state:?}"
    );
    assert!(
        with_dr.len() >= 14,
        "the registry must exercise every DR-capable HVAC class: {with_dr:?}"
    );
}

#[test]
fn failed_step_does_not_update_cached_core_output() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("PV");
    let mut eq = registry.create("PV", cfg.clone()).expect("create pv");
    let good_env = env_with_pv_surface();
    eq.init(&cfg, &good_env).expect("init pv");

    let mut ports = ports_for(eq.as_ref());
    eq.update_control(&good_env);
    eq.step(&good_env, Duration::from_secs(60), &mut ports)
        .expect("first step must succeed");
    let before_failure = eq.core_output().clone();

    let mut bad_env = good_env.clone();
    bad_env.weather.solar_irradiance.clear();
    let step_result = eq.step(&bad_env, Duration::from_secs(60), &mut ports);
    assert!(step_result.is_err(), "invalid env step must fail");
    assert_eq!(
        *eq.core_output(),
        before_failure,
        "failed step must not update cached core_output"
    );
}

#[test]
fn operating_mode_numeric_codes_are_stable() {
    assert_eq!(OperatingMode::Off as u8, 0);
    assert_eq!(OperatingMode::Heating as u8, 1);
    assert_eq!(OperatingMode::Cooling as u8, 2);
    assert_eq!(OperatingMode::Defrost as u8, 3);
    assert_eq!(OperatingMode::Standby as u8, 4);
    assert_eq!(OperatingMode::Charging as u8, 5);
    assert_eq!(OperatingMode::Discharging as u8, 6);
    assert_eq!(OperatingMode::HeatingHP as u8, 7);
    assert_eq!(OperatingMode::HeatingER as u8, 8);
    assert_eq!(OperatingMode::HeatingHPAndER as u8, 9);
    assert_eq!(OperatingMode::HeatPumpWH as u8, 10);
    assert_eq!(OperatingMode::BackupElement as u8, 11);
    assert_eq!(OperatingMode::On as u8, 12);
}

#[test]
fn pv_capacitive_reactive_output_is_negative_in_core_output() {
    let registry = EquipmentRegistry::new();
    let cfg = config_for_class("PV");
    let mut eq = registry.create("PV", cfg.clone()).expect("create pv");
    let env = env_with_pv_surface();
    eq.init(&cfg, &env).expect("init pv");

    eq.apply_control(&ControlSignal::ReactiveSetpoint { var: -1.0 })
        .expect("reactive setpoint accepted");
    let mut ports = ports_for(eq.as_ref());
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("pv step");

    let q = eq
        .core_output()
        .flows
        .reactive_power_var
        .expect("pv declares reactive capability");
    assert!(
        q < 0.0,
        "capacitive setpoint must produce negative core reactive_power_var; got {q}"
    );
}

// ---------------------------------------------------------------------------
// Ground-source heat pump pump-power integration tests
// ---------------------------------------------------------------------------

/// GSHP Heater pump power appears in telemetry and electrical port when the
/// compressor is active (heating call with zone temp below setpoint).
#[test]
fn gshp_heater_pump_power_in_telemetry_and_ports() {
    let registry = EquipmentRegistry::new();
    let typed = HeatPumpHeaterConfig {
        reject_unknown_keys: RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            zone_id: Some(1),
            heating_capacity_w: Some(8_000.0),
            heating_eir: Some(3.412_141_633 / 9.0),
            cooling_capacity_w: Some(8_000.0),
            cooling_eir: Some(3.412_141_633 / 14.0),
            shr: Some(0.75),
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fraction_heating_load_served: Some(1.0),
            fraction_cooling_load_served: Some(1.0),
            pump_loop_depth_m: Some(60.0),
            pump_pipe_diameter_m: Some(0.025),
            pump_flow_rate_m3_per_s: Some(0.00019),
            pump_efficiency: Some(0.35),
            pump_motor_efficiency: Some(0.40),
            pump_system_head_loss_m: Some(3.0),
            ..Default::default()
        },
        hp_lockout_temp_c: None,
        er_lockout_temp_c: None,
        max_oat_supplemental_c: None,
        er_setpoint_offset_c: None,
        er_hard_lockout_time_s: None,
        er_soft_lockout_time_s: None,
        heating_shr: None,
        capacity_ratio_at_17f: None,
        heating_capacity_retention_fraction: None,
        heating_capacity_retention_temp_c: None,
        defrost: DefrostConfig::default(),
        crankcase_capacity_curve_coeffs: None,
        crankcase_heater_threshold_c: None,
        crankcase_heater_w: None,
    };
    let mut cfg = EquipmentConfig::from_typed(
        "Test GSHP Heater".to_string(),
        "GSHP Heater".to_string(),
        typed,
    )
    .unwrap();
    cfg.ochre_class = "GSHP Heater".to_string();

    let mut eq = registry
        .create("GSHP Heater", cfg.clone())
        .expect("create GSHP Heater");
    let env = env_with_zone_temp(18.0);
    eq.init(&cfg, &env).expect("init GSHP Heater");

    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: Some(27.0),
        deadband_c: Some(1.0),
    })
    .expect("apply heating setpoint");

    let mut ports = ports_for(eq.as_ref());
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step GSHP Heater");

    let pump_telemetry = eq
        .telemetry()
        .get(tk::PUMP_POWER_KW)
        .expect("PUMP_POWER_KW must be present in telemetry");
    assert!(
        (40.0..=120.0).contains(&pump_telemetry),
        "GSHP heater pump power in telemetry must be 40–120 W for a typical ~60 m borehole; got {pump_telemetry:.4}"
    );
    assert!(
        ports.electrical.load_power_w >= pump_telemetry,
        "electrical port load ({:.1} W) must be at least the pump contribution ({:.1} W)",
        ports.electrical.load_power_w,
        pump_telemetry * 1_000.0
    );
}

/// GSHP Cooler pump power appears in telemetry and electrical port when the
/// compressor is active (cooling call with zone temp above setpoint).
#[test]
fn gshp_cooler_pump_power_in_telemetry_and_ports() {
    let registry = EquipmentRegistry::new();
    let typed = HeatPumpCoolerConfig {
        reject_unknown_keys: RejectUnknownKeys,
        common: HeatPumpCommonConfig {
            design_airflow_m3_s: None,
            plf_cd: None,
            speed_control_mode: None,
            zone_id: Some(1),
            heating_capacity_w: Some(8_000.0),
            heating_eir: Some(3.412_141_633 / 9.0),
            cooling_capacity_w: Some(8_000.0),
            cooling_eir: Some(3.412_141_633 / 14.0),
            shr: Some(0.75),
            number_of_speeds: 1,
            fan_power_w: Some(0.0),
            fraction_heating_load_served: Some(1.0),
            fraction_cooling_load_served: Some(1.0),
            pump_loop_depth_m: Some(60.0),
            pump_pipe_diameter_m: Some(0.025),
            pump_flow_rate_m3_per_s: Some(0.00019),
            pump_efficiency: Some(0.35),
            pump_motor_efficiency: Some(0.40),
            pump_system_head_loss_m: Some(3.0),
            ..Default::default()
        },
        stage_shrs: None,
        crankcase_heater_w: None,
        crankcase_heater_threshold_c: None,
        min_oat_cooling_c: 10.0,
        crankcase_capacity_curve_coeffs: None,
    };
    let mut cfg = EquipmentConfig::from_typed(
        "Test GSHP Cooler".to_string(),
        "GSHP Cooler".to_string(),
        typed,
    )
    .unwrap();
    cfg.ochre_class = "GSHP Cooler".to_string();

    let mut eq = registry
        .create("GSHP Cooler", cfg.clone())
        .expect("create GSHP Cooler");
    let env = env_with_zone_temp(30.0);
    eq.init(&cfg, &env).expect("init GSHP Cooler");

    eq.apply_control(&ControlSignal::ThermalSetpoint {
        heating_setpoint_c: Some(21.0),
        cooling_setpoint_c: Some(24.0),
        deadband_c: Some(1.0),
    })
    .expect("apply cooling setpoint");

    let mut ports = ports_for(eq.as_ref());
    eq.update_control(&env);
    eq.step(&env, Duration::from_secs(60), &mut ports)
        .expect("step GSHP Cooler");

    let pump_telemetry = eq
        .telemetry()
        .get(tk::PUMP_POWER_KW)
        .expect("PUMP_POWER_KW must be present in telemetry");
    assert!(
        (40.0..=120.0).contains(&pump_telemetry),
        "GSHP cooler pump power in telemetry must be 40–120 W for a typical ~60 m borehole; got {pump_telemetry:.4}"
    );
    assert!(
        ports.electrical.load_power_w >= pump_telemetry,
        "electrical port load ({:.1} W) must be at least the pump contribution ({:.1} W)",
        ports.electrical.load_power_w,
        pump_telemetry
    );
}

// ---------------------------------------------------------------------------
// Resolved-parameter read-back (the resolved_parameters trait method)
// ---------------------------------------------------------------------------

/// The read-back names the plan's required-parameter table requires for
/// the class, keyed by class name because the table's rows split the
/// heating end use by kind (fuel, heat pump, electric resistance) and the
/// water-heating row adds the tank parameters only tanks report. The
/// table carries a row for every registered class and the test fails a
/// class the table omits; the protocol bridge's row is empty because it
/// forwards control payloads and its physics is the target equipment's.
fn required_read_back(class: &str) -> Option<&'static [&'static str]> {
    match class {
        // HVAC cooling: capacity, EIR and SHR.
        "Air Conditioner" | "Room AC" | "ASHP Cooler" | "MSHP Cooler" | "GSHP Cooler"
        | "WSHP Cooler" => Some(&["rated_capacity_w", "rated_eir", "rated_shr"]),
        // Heat pump heating: capacity and EIR.
        "Heat Pump Heater" | "ASHP Heater" | "MSHP Heater" | "GSHP Heater" | "WSHP Heater" => {
            Some(&["rated_capacity_w", "rated_eir"])
        }
        // Fuel heating: capacity and AFUE.
        "Gas Furnace" | "Gas Boiler" => Some(&["rated_capacity_w", "afue"]),
        // Electric resistance heating: capacity and efficiency.
        "Electric Furnace" | "Electric Baseboard" | "Electric Boiler" => {
            Some(&["rated_capacity_w", "efficiency"])
        }
        // The ideal unit's back-calculated capacity is capped at the rated one.
        "Ideal HVAC" => Some(&["rated_capacity_w"]),
        "Multi Head Mini Split" => Some(&["rated_capacity_w", "rated_eir"]),
        // The dehumidifier: the rated removal, the energy factor and the
        // load fraction its control serves.
        "Dehumidifier" => Some(&[
            "rated_water_removal_l_day",
            "rated_energy_factor_l_kwh",
            "fraction_load_served",
        ]),
        // Element-heated tanks: the water-heating row plus the tank adds.
        "Gas Water Heater" | "Electric Resistance Water Heater" | "Resistance Water Heater" => {
            Some(&[
                "heating_capacity_w",
                "setpoint_c",
                "tank_volume_m3",
                "ua_w_k",
            ])
        }
        // Heat pump water heaters add the compressor's rated COP.
        "Heat Pump Water Heater" | "HPWH" => Some(&[
            "heating_capacity_w",
            "setpoint_c",
            "tank_volume_m3",
            "ua_w_k",
            "rated_cop",
        ]),
        // Tankless units have no tank.
        "Tankless Water Heater" | "Gas Tankless Water Heater" => {
            Some(&["heating_capacity_w", "setpoint_c"])
        }
        // The indirect tank has no heating element of its own: the boiler
        // loop heats it through a heat exchanger, whose UA is the capacity
        // parameter its physics uses, reported beside the tank's.
        "Indirect Tank" => Some(&["setpoint_c", "tank_volume_m3", "ua_w_k"]),
        "PV" => Some(&["nameplate_w"]),
        "Battery" => Some(&[
            "energy_capacity_j",
            "power_capacity_w",
            "round_trip_efficiency",
        ]),
        "EV" | "Electric Vehicle" => Some(&["battery_capacity_j", "max_charging_power_w"]),
        // The generators: the rated output the dispatch commits.
        "Gas Generator" | "Gas Fuel Cell" => Some(&["rated_power_w"]),
        "Portable Heater" => Some(&["rated_power_w", "radiant_fraction"]),
        // The scheduled loads: the usage multiplier scales their schedule.
        // "Scheduled EV" is one of them (its physics is the charging
        // schedule, not a pack model), so it requires the multiplier, not
        // the EV row's pack parameters.
        "Lighting" | "Gas Lighting" | "Indoor Lighting" | "Exterior Lighting"
        | "Basement Lighting" | "Garage Lighting" | "Plug Loads" | "MELs" | "TV" | "Other"
        | "Refrigerator" | "Freezer" | "Well Pump" | "Pool Pump" | "Pool Heater" | "Spa Pump"
        | "Spa Heater" | "Gas Grill" | "Gas Fireplace" | "Ceiling Fan" | "Scheduled EV" => {
            Some(&["usage_multiplier"])
        }
        // The event loads: the event window's power and duration.
        "EventBasedLoad" | "Cooking Range" | "Microwave" => {
            Some(&["active_power_w", "active_duration_s"])
        }
        // The wet appliances report their unit count (the draw is per unit).
        "Clothes Washer" | "Dishwasher" | "Clothes Dryer" => Some(&["n_units"]),
        // The ventilation units: the two fans and the flow rate the
        // balanced exchange moves.
        "Ventilation Fan" | "HRV" | "ERV" => Some(&[
            "supply_fan_power_w",
            "exhaust_fan_power_w",
            "flow_rate_m3_s",
        ]),
        // The bridge forwards control payloads; its physics is the
        // target equipment's, so it requires nothing here.
        "Protocol Bridge" => Some(&[]),
        _ => None,
    }
}

/// Every registered class's built equipment reports every read-back name
/// the plan's required-parameter table requires for it: the resolved
/// parameters are readable for the whole registry, not hand-picked classes.
#[test]
fn every_equipment_class_reports_its_required_parameters() {
    let registry = EquipmentRegistry::new();
    for class in registry.known_names() {
        let cfg = config_for_class(class);
        let env = env_for_class(class);
        let mut eq = registry
            .create(class, cfg.clone())
            .unwrap_or_else(|e| panic!("create failed for '{class}': {e}"));
        eq.init(&cfg, &env)
            .unwrap_or_else(|e| panic!("init failed for '{class}': {e}"));

        let reported: Vec<&str> = eq.resolved_parameters().iter().map(|p| p.name).collect();
        let required_names = required_read_back(class)
            .unwrap_or_else(|| panic!("'{class}' is missing from the required-parameter table"));
        for required in required_names {
            assert!(
                reported.contains(required),
                "'{class}' must report '{required}' in its resolved parameters; got {reported:?}"
            );
        }
        for name in reported {
            assert!(
                !name.is_empty(),
                "'{class}' reported a parameter with an empty name"
            );
        }
    }
}
