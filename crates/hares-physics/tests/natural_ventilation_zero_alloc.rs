//! Zero-allocation proof for the natural ventilation hot loop.
//!
//! `solve_step`, `solve_step_with_open_fractions` and `solve_detailed` run once
//! per zone per timestep, so a per-step heap allocation would surface as churn
//! in the steady-state allocation census. The bracket scan, the safeguarded
//! Newton iterations and the final flow accumulation must all reuse the
//! construction-time apertures without allocating.
//!
//! This file must be a separate test binary because `#[global_allocator]`
//! applies to the whole binary.

use hares_physics::infiltration::TerrainClass;
use hares_physics::natural_ventilation::{
    AirflowConditions, DEFAULT_DISCHARGE_COEFFICIENT, NaturalVentilationModel, OpeningFlow,
    OpeningFlowRegime, OpeningSpec,
};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn conditions() -> AirflowConditions {
    AirflowConditions {
        t_zone_c: 22.0,
        t_out_c: 10.0,
        w_zone: 0.008,
        w_out: 0.008,
        p_zone_pa: 101_325.0,
        p_out_pa: 101_325.0,
        wind_speed_m_s: 3.0,
        wind_direction_deg: 315.0,
    }
}

fn opening(azimuth_deg: f64) -> OpeningSpec {
    OpeningSpec {
        azimuth_deg,
        openable_area_m2: 0.6,
        height_m: 1.2,
        z_bot_m: 1.0,
        side_ratio: 1.0,
        discharge_coefficient: DEFAULT_DISCHARGE_COEFFICIENT,
    }
}

fn model() -> NaturalVentilationModel {
    NaturalVentilationModel::new(
        vec![opening(0.0), opening(90.0), opening(180.0), opening(270.0)],
        TerrainClass::Suburban,
    )
    .expect("test model builds from valid openings")
}

fn zero_flow() -> OpeningFlow {
    OpeningFlow {
        inflow_kg_s: 0.0,
        outflow_kg_s: 0.0,
        neutral_height_m: 0.0,
        regime: OpeningFlowRegime::Inflow,
    }
}

#[test]
fn natural_ventilation_solve_allocates_nothing_in_steady_state() {
    let model = model();
    let conditions = conditions();
    let fractions = [0.2, 0.4, 0.6, 0.8];
    let mut detail = [zero_flow(); 4];

    // Warm up anything lazy before the measured region.
    let _ = model.solve_step(&conditions, 0.5).unwrap();
    let _ = model
        .solve_step_with_open_fractions(&conditions, &fractions)
        .unwrap();
    let _ = model
        .solve_detailed(&conditions, &fractions, &mut detail)
        .unwrap();

    let before = thread_allocations().expect("counting allocator is installed");
    for _ in 0..1_000 {
        let summary = std::hint::black_box(model.solve_step(&conditions, 0.5).unwrap());
        std::hint::black_box(summary);
        let summary = std::hint::black_box(
            model
                .solve_step_with_open_fractions(&conditions, &fractions)
                .unwrap(),
        );
        std::hint::black_box(summary);
        let summary = std::hint::black_box(
            model
                .solve_detailed(&conditions, &fractions, &mut detail)
                .unwrap(),
        );
        std::hint::black_box(summary);
    }
    let after = thread_allocations().expect("counting allocator is installed");

    assert_eq!(
        after - before,
        0,
        "natural ventilation solve allocated {} times over 1000 steady-state steps",
        after - before
    );
}
