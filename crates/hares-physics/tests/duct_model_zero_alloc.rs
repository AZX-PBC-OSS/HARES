//! Zero-allocation proof for the dynamic duct forward and inverse hot paths.
//!
//! Forward evaluation, the balanced linear inverse, the general bracketed
//! inverse, and the affine emergency-resistance inverse all run per stage and
//! per timestep. This file is a separate test binary because
//! `#[global_allocator]` applies to the whole binary.

use hares_physics::duct_model::{
    DuctAirstreamModel, DuctConditions, DuctOperation, DuctSensibleResponse, DuctStage,
    DuctStepContext, LinearAirstreamModel, MechanicalVentilationDirection, PreparedDuctStage,
    linear_plf_sensible_critical_points, plf_sensible_critical_points,
};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

struct CyclingModel {
    q_on: f64,
    cd: f64,
}

impl DuctAirstreamModel for CyclingModel {
    fn on_cycle_sensible_w(&self) -> f64 {
        self.q_on
    }

    fn average_sensible_w(&self, plr: f64) -> f64 {
        plr * self.q_on
    }

    fn average_latent_w(&self, _plr: f64) -> f64 {
        0.0
    }

    fn runtime_fraction(&self, plr: f64) -> f64 {
        let plf = (1.0 - self.cd * (1.0 - plr)).clamp(0.7, 1.0);
        (plr / plf).clamp(0.0, 1.0)
    }

    fn sensible_critical_points(
        &self,
        response: &DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, hares_types::HaresError> {
        linear_plf_sensible_critical_points(response, self.q_on, self.cd, 0.7, 1.0, out)
    }
}

struct QuadraticCyclingModel {
    q_on: f64,
    defrost_w: f64,
}

impl DuctAirstreamModel for QuadraticCyclingModel {
    fn on_cycle_sensible_w(&self) -> f64 {
        self.q_on + self.defrost_w
    }

    fn average_sensible_w(&self, plr: f64) -> f64 {
        let plf = (0.74 + 0.4 * plr - 0.2 * plr * plr).clamp(0.78, 0.90);
        let runtime = (plr / plf).clamp(0.0, 1.0);
        plr * self.q_on + runtime * self.defrost_w
    }

    fn average_latent_w(&self, _plr: f64) -> f64 {
        0.0
    }

    fn runtime_fraction(&self, plr: f64) -> f64 {
        let plf = (0.74 + 0.4 * plr - 0.2 * plr * plr).clamp(0.78, 0.90);
        (plr / plf).clamp(0.0, 1.0)
    }

    fn sensible_critical_points(
        &self,
        response: &DuctSensibleResponse,
        out: &mut [f64],
    ) -> Result<usize, hares_types::HaresError> {
        let segment = |_mid: f64| (self.q_on, self.defrost_w);
        plf_sensible_critical_points(response, [0.74, 0.4, -0.2], 0.78, 0.90, &[], &segment, out)
    }
}

fn stage() -> DuctStage {
    DuctStage {
        mass_flow_kg_s: 0.25,
        supply_ua_w_k: 15.0,
        return_ua_w_k: 8.0,
        supply_leakage_frac: 0.05,
        return_leakage_frac: 0.03,
        interzone_mixing_kg_s: 0.01,
    }
}

fn conditions() -> DuctConditions {
    DuctConditions {
        zone_temp_c: 21.0,
        zone_humidity_ratio: 0.008,
        duct_zone_temp_c: 10.0,
        duct_zone_humidity_ratio: 0.006,
        outdoor_temp_c: -5.0,
        outdoor_humidity_ratio: 0.002,
        outdoor_air_density_kg_m3: 1.25,
    }
}

fn balanced_context() -> DuctStepContext {
    DuctStepContext {
        raw_infiltration_m3_s: 0.06,
        mechanical_supply_m3_s: 0.04,
        mechanical_exhaust_m3_s: 0.04,
        mechanical_direction: MechanicalVentilationDirection::Balanced,
    }
}

fn unbalanced_context() -> DuctStepContext {
    DuctStepContext {
        raw_infiltration_m3_s: 0.06,
        mechanical_supply_m3_s: 0.08,
        mechanical_exhaust_m3_s: 0.02,
        mechanical_direction: MechanicalVentilationDirection::Supply,
    }
}

fn operation() -> DuctOperation {
    DuctOperation {
        part_load_ratio: 0.4,
        runtime_fraction: 0.4,
        airstream_sensible_w: 2000.0,
        airstream_latent_w: 0.0,
        on_cycle_sensible_w: 5000.0,
    }
}

fn run_once(
    prepared: &PreparedDuctStage,
    linear: &LinearAirstreamModel,
    cycling: &CyclingModel,
    quadratic: &QuadraticCyclingModel,
) -> f64 {
    let conditions = conditions();
    let balanced = balanced_context();
    let unbalanced = unbalanced_context();
    let forward = prepared
        .forward(&conditions, Some(&balanced), &operation())
        .expect("forward");
    let request = forward.served_sensible_w;
    let linear_outcome = prepared
        .invert_ideal(&conditions, &balanced, linear, request, &[])
        .expect("linear inverse");
    let general_outcome = prepared
        .invert_ideal(&conditions, &unbalanced, cycling, request, &[0.2, 0.8])
        .expect("general inverse");
    let quadratic_outcome = prepared
        .invert_ideal(&conditions, &unbalanced, quadratic, request, &[0.2, 0.8])
        .expect("quadratic general inverse");
    let er = prepared
        .invert_affine_er(&conditions, &balanced, linear, request, 5_000.0)
        .expect("affine er");
    forward.served_sensible_w
        + linear_outcome.best_delivery_w
        + general_outcome.best_delivery_w
        + quadratic_outcome.best_delivery_w
        + er.forward.served_sensible_w
}

#[test]
fn duct_forward_and_inverse_paths_allocate_nothing() {
    let prepared = stage().prepare().expect("valid stage");
    let linear = LinearAirstreamModel {
        full_on_sensible_w: 5000.0,
        full_on_latent_w: 0.0,
    };
    let cycling = CyclingModel {
        q_on: 5000.0,
        cd: 0.25,
    };
    let quadratic = QuadraticCyclingModel {
        q_on: 5000.0,
        defrost_w: 400.0,
    };

    let warmup = run_once(&prepared, &linear, &cycling, &quadratic);
    std::hint::black_box(warmup);

    let before = thread_allocations().expect("counting allocator is installed");
    let mut sum = 0.0;
    for _ in 0..200 {
        sum += run_once(&prepared, &linear, &cycling, &quadratic);
    }
    let after = thread_allocations().expect("counting allocator is installed");
    std::hint::black_box(sum);

    assert_eq!(
        after - before,
        0,
        "duct forward/inverse paths allocated {} times over 200 calls",
        after - before
    );
}
