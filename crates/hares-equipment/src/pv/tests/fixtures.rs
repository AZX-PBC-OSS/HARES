//! Shared fixtures for the PV optical, bifacial and electrical pipeline unit tests.

use std::time::Duration;

use hares_types::{EnvironmentState, PortSlots, SurfaceIrradiance};

use super::super::{
    Equipment, EquipmentConfig, PV, PvBifacialConfig, PvConfig, PvInverterModelConfig,
};
use super::{base_pv_typed_config, env_with_surfaces};

pub(super) fn front_surface_id(cfg: &PvConfig) -> u32 {
    cfg.array_orientations("PV South")
        .expect("the front orientation resolves")[0]
        .surface_id
}

pub(super) fn sunny_front(surface_id: u32) -> SurfaceIrradiance {
    SurfaceIrradiance {
        surface_id,
        direct_w_m2: 800.0,
        diffuse_w_m2: 100.0,
        reflected_w_m2: 50.0,
        angle_of_incidence_rad: 0.5,
    }
}

pub(super) fn dim_front(surface_id: u32) -> SurfaceIrradiance {
    SurfaceIrradiance {
        surface_id,
        direct_w_m2: 10.0,
        diffuse_w_m2: 0.0,
        reflected_w_m2: 0.0,
        angle_of_incidence_rad: 0.0,
    }
}

pub(super) fn very_sunny_front(surface_id: u32) -> SurfaceIrradiance {
    SurfaceIrradiance {
        surface_id,
        direct_w_m2: 1600.0,
        diffuse_w_m2: 150.0,
        reflected_w_m2: 50.0,
        angle_of_incidence_rad: 0.5,
    }
}

pub(super) fn rear_surface(surface_id: u32) -> SurfaceIrradiance {
    SurfaceIrradiance {
        surface_id,
        direct_w_m2: 300.0,
        diffuse_w_m2: 80.0,
        reflected_w_m2: 40.0,
        angle_of_incidence_rad: 0.3,
    }
}

pub(super) fn initialized_pv(
    cfg: PvConfig,
    surfaces: Vec<SurfaceIrradiance>,
) -> (PV, EnvironmentState) {
    initialized_pv_on_service(cfg, surfaces, 60.0)
}

/// Initializes a PV on a declared service whose nominal frequency is
/// `nominal_frequency_hz`, so a 50 Hz grid-code profile can attach.
pub(super) fn initialized_pv_on_service(
    cfg: PvConfig,
    surfaces: Vec<SurfaceIrradiance>,
    nominal_frequency_hz: f64,
) -> (PV, EnvironmentState) {
    let config =
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
    let mut env = env_with_surfaces(surfaces, 25.0);
    env.grid.nominal_frequency_hz = nominal_frequency_hz;
    env.grid.frequency_hz = nominal_frequency_hz;
    let mut pv = PV::new(config.clone());
    pv.init(&config, &env).expect("PV initializes");
    (pv, env)
}

pub(super) fn step_once(pv: &mut PV, env: &EnvironmentState) -> PortSlots {
    let mut ports = PortSlots::default();
    pv.step(env, Duration::from_secs(900), &mut ports)
        .expect("the step succeeds");
    ports
}

pub(super) fn declared_field_count(pv: &PV, key: &str) -> usize {
    pv.descriptor()
        .telemetry_fields
        .iter()
        .filter(|field| field.name.as_ref() == key)
        .count()
}

pub(super) fn sandia_model() -> PvInverterModelConfig {
    PvInverterModelConfig::Sandia {
        p_dc0_w: 5200.0,
        p_s0_w: 100.0,
        c0_per_w: -2e-6,
    }
}

pub(super) fn tabulated_model() -> PvInverterModelConfig {
    PvInverterModelConfig::Tabulated {
        points: vec![(0.2, 0.94), (1.0, 0.96)],
        p_s0_w: Some(100.0),
        p_dc_rated_w: None,
    }
}

pub(super) fn pvwatts_model() -> PvInverterModelConfig {
    PvInverterModelConfig::PvWatts {
        nominal_efficiency: 0.96,
        dc_ac_ratio: 1.10,
    }
}

pub(super) fn part_load_config(
    model: PvInverterModelConfig,
    export_limit_w: Option<f64>,
) -> PvConfig {
    let mut cfg = base_pv_typed_config();
    cfg.inverter_efficiency = None;
    cfg.inverter_capacity_w = Some(5000.0);
    cfg.inverter_model = Some(model);
    cfg.export_limit_w = export_limit_w;
    cfg
}

pub(super) fn opposite_surface_config(bifaciality_factor: f64) -> PvConfig {
    let mut cfg = base_pv_typed_config();
    cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor,
        rear_obstruction_factor: 1.0,
    });
    cfg
}
