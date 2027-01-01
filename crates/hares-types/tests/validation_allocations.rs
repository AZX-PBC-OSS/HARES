//! Healthy validation calls allocate nothing.
//!
//! A separate test binary because `#[global_allocator]` applies to the whole
//! binary: the counts must come from the counting allocator, not from an
//! uninstrumented process.

use std::borrow::Cow;
use std::hint::black_box;

use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    ControlCapabilities, CoreCapabilities, CoreFlows, CoreOutput, CorePerformance, CoreState,
    ElectricPower, ElectricalAccumulator, EndUse, EquipmentDescriptor, EquipmentId, ExecutionStage,
    FuelType, OperatingMode, PortSlots, ThermalAccumulator, ThermalCategory, ZoneId,
    validate_core_contract, validate_port_core_electrical_consistency,
    validate_port_core_thermal_consistency, validate_port_core_thermal_consistency_for_indices,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn descriptor(
    name: &str,
    end_use: EndUse,
    core_capabilities: CoreCapabilities,
) -> EquipmentDescriptor {
    EquipmentDescriptor {
        id: EquipmentId(91),
        name: name.to_string(),
        end_use,
        equipment_type: Cow::Borrowed("Test"),
        zone: None,
        fuel: FuelType::Electric,
        stage: ExecutionStage::Thermal,
        control_capabilities: ControlCapabilities::empty(),
        core_capabilities,
        telemetry_fields: vec![],
        zone_type: None,
    }
}

fn assert_no_allocations<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let before = thread_allocations().expect("the test installs the counting allocator");
    let result = black_box(f());
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(after - before, 0, "{label} allocated on its healthy path");
    result
}

#[test]
fn healthy_validation_calls_allocate_nothing() {
    // Prime this thread's allocator counters before the measured windows.
    black_box(Box::new(0u8));

    let core_caps = CoreCapabilities::ELECTRIC
        | CoreCapabilities::REACTIVE
        | CoreCapabilities::THERMAL
        | CoreCapabilities::HAS_MODE
        | CoreCapabilities::HAS_SETPOINT
        | CoreCapabilities::HAS_COP;
    let core_desc = descriptor("Alloc Core", EndUse::OTHER, core_caps);
    let core_co = CoreOutput {
        flows: CoreFlows {
            electric_w: Some(ElectricPower::Consumption(1.0)),
            reactive_power_var: Some(0.1),
            thermal_output_w: Some(100.0),
            ..Default::default()
        },
        state: CoreState {
            operating_mode: Some(OperatingMode::Heating),
            setpoint_c: Some(20.0),
            ..Default::default()
        },
        performance: CorePerformance {
            cop: Some(3.0),
            main_power_w: Some(1.0),
        },
    };
    let mut warnings = Vec::new();
    let result = assert_no_allocations("validate_core_contract", || {
        validate_core_contract(&core_desc, &core_co, &mut warnings)
    });
    result.expect("healthy core output validates");
    assert!(warnings.is_empty());

    let electrical_desc = descriptor(
        "Alloc Electrical",
        EndUse::OTHER,
        CoreCapabilities::ELECTRIC,
    );
    let electrical_co = CoreOutput {
        flows: CoreFlows {
            electric_w: Some(ElectricPower::Consumption(2.5)),
            reactive_power_var: Some(0.5),
            ..Default::default()
        },
        ..Default::default()
    };
    let pre = ElectricalAccumulator {
        load_power_w: 100.0,
        generation_power_w: -50.0,
        reactive_power_var: 0.25,
        ..Default::default()
    };
    let post = ElectricalAccumulator {
        load_power_w: 102.5,
        generation_power_w: -50.0,
        reactive_power_var: 0.75,
        ..Default::default()
    };
    let result = assert_no_allocations("electrical consistency", || {
        validate_port_core_electrical_consistency(&electrical_desc, &electrical_co, pre, &post)
    });
    result.expect("agreeing electrical totals validate");

    let thermal_desc = descriptor(
        "Alloc Thermal",
        EndUse::HVAC_HEATING,
        CoreCapabilities::ELECTRIC | CoreCapabilities::THERMAL,
    );
    let thermal_co = CoreOutput {
        flows: CoreFlows {
            thermal_output_w: Some(250.0),
            ..Default::default()
        },
        ..Default::default()
    };
    let pre = PortSlots {
        thermal: vec![
            ThermalAccumulator::new(ZoneId(1)),
            ThermalAccumulator::new(ZoneId(2)),
        ],
        ..Default::default()
    };
    let mut post = pre.clone();
    post.thermal[0].add(150.0, 0.0, 0.0, ThermalCategory::HvacHeating);
    post.thermal[1].add(100.0, 0.0, 0.0, ThermalCategory::HvacHeating);
    let indices = [0usize, 1];

    let result = assert_no_allocations("full-table thermal consistency", || {
        validate_port_core_thermal_consistency(&thermal_desc, &thermal_co, &pre, &post, Some(4))
    });
    result.expect("matching full-table thermal total validates");
    let result = assert_no_allocations("scoped thermal consistency", || {
        validate_port_core_thermal_consistency_for_indices(
            &thermal_desc,
            &thermal_co,
            &pre,
            &post,
            &indices,
            Some(4),
        )
    });
    result.expect("matching scoped thermal total validates");
}
