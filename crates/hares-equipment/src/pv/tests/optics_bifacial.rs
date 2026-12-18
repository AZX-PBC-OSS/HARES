//! Unit tests for PV optical incidence-angle modifiers, bifacial rear irradiance,
//! rear shading, conditional telemetry lifecycle, and init validation.

use std::time::Duration;

use hares_types::{PortSlots, telemetry_keys as tk};

use super::super::harvest::cell_temperature_noct_wind;
use super::super::soiling::SoilingConfig;
use super::super::{
    DEFAULT_NOCT_C, Equipment, EquipmentConfig, GroundViewFactorInputs, PV, PvArraySpec,
    PvBifacialConfig, PvConfig, PvIamConfig, PvShadingConfig, ResolvedBifacial, ResolvedIam,
    surface_id_for_orientation,
};
use super::fixtures::{
    declared_field_count, front_surface_id, initialized_pv, opposite_surface_config, rear_surface,
    sandia_model, step_once, sunny_front,
};
use super::{approx_eq, base_pv_typed_config, env_with_surfaces};

#[test]
fn active_iam_variants_attenuate_the_front_and_publish_the_factor() {
    let variants = [
        PvIamConfig::MartinRuiz { a_r: 0.16 },
        PvIamConfig::Physical {
            n: 1.526,
            k_per_m: 4.0,
            thickness_m: 0.002,
        },
        PvIamConfig::Tabulated {
            points: vec![(0.0, 1.0), (60.0, 0.9)],
        },
    ];

    let mut base_cfg = base_pv_typed_config();
    base_cfg.iam = None;
    let base_sid = front_surface_id(&base_cfg);
    let (mut base, env) = initialized_pv(base_cfg, vec![sunny_front(base_sid)]);
    step_once(&mut base, &env);
    let base_irradiance = base.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
    assert_eq!(
        base.telemetry().get(tk::IAM_FACTOR),
        None,
        "no IAM_FACTOR channel without an active modifier"
    );

    for iam in variants {
        let mut cfg = base_pv_typed_config();
        cfg.iam = Some(iam.clone());
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        step_once(&mut pv, &env);
        let factor = pv
            .telemetry()
            .get(tk::IAM_FACTOR)
            .unwrap_or_else(|| panic!("{iam:?} must register IAM_FACTOR"));
        assert!(
            factor > 0.0 && factor < 1.0,
            "{iam:?} must attenuate the front: factor {factor}"
        );
        let irradiance = pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
        assert!(
            irradiance < base_irradiance,
            "{iam:?} must lower the front POA: {irradiance} vs {base_irradiance}"
        );
    }
}

#[test]
fn iam_factor_is_the_capacity_weighted_iam_ratio() {
    let iam = PvIamConfig::MartinRuiz { a_r: 0.16 }.resolve().unwrap();
    let mut cfg = base_pv_typed_config();
    cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    let sid = front_surface_id(&cfg);
    let front = sunny_front(sid);
    let (mut pv, env) = initialized_pv(cfg, vec![front.clone()]);
    step_once(&mut pv, &env);

    let tilt = 30.0_f64.to_radians();
    let pre = front.direct_w_m2 + front.diffuse_w_m2 + front.reflected_w_m2;
    let post = front.direct_w_m2 * iam.beam(front.angle_of_incidence_rad)
        + front.diffuse_w_m2 * iam.diffuse(tilt)
        + front.reflected_w_m2 * iam.ground(tilt);
    approx_eq(pv.telemetry().get(tk::IAM_FACTOR).unwrap(), post / pre);
}

#[test]
fn a_per_array_none_opt_out_leaves_the_array_unattenuated() {
    fn multi(second_iam: Option<PvIamConfig>) -> PvConfig {
        let spec = |capacity_w, iam: Option<PvIamConfig>| PvArraySpec {
            capacity_w,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: None,
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading: None,
            iam,
            bifacial: None,
        };
        PvConfig {
            capacity_w: 4000.0,
            arrays: Some(vec![spec(3000.0, None), spec(1000.0, second_iam)]),
            iam: Some(PvIamConfig::MartinRuiz { a_r: 0.16 }),
            ..base_pv_typed_config()
        }
    }

    let active = multi(None);
    let sid = front_surface_id(&active);
    let (mut all_active, env) = initialized_pv(active, vec![sunny_front(sid)]);
    step_once(&mut all_active, &env);
    let all_factor = all_active.telemetry().get(tk::IAM_FACTOR).unwrap();

    let (mut mixed, env) =
        initialized_pv(multi(Some(PvIamConfig::None {})), vec![sunny_front(sid)]);
    step_once(&mut mixed, &env);
    let mixed_factor = mixed.telemetry().get(tk::IAM_FACTOR).unwrap();
    assert!(
        mixed_factor > all_factor && mixed_factor < 1.0,
        "the opted-out array stays at unity: {mixed_factor} vs {all_factor}"
    );
    approx_eq(mixed_factor, 0.75 * all_factor + 0.25);
}

#[test]
fn a_per_array_bifacial_opt_out_excludes_its_rear_harvest() {
    let spec = |bifacial| PvArraySpec {
        capacity_w: 2000.0,
        tilt_deg: Some(30.0),
        azimuth_deg: Some(180.0),
        module_type: None,
        noct_c: None,
        array_type: None,
        sam_lut_path: None,
        attached_boundary_id: None,
        shading: None,
        iam: None,
        bifacial,
    };
    let mut cfg = base_pv_typed_config();
    cfg.capacity_w = 4000.0;
    cfg.arrays = Some(vec![spec(None), spec(Some(PvBifacialConfig::None {}))]);
    cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let front_sid = front_surface_id(&cfg);
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(front_sid), rear_surface(rear_sid)]);

    step_once(&mut pv, &env);

    assert_eq!(pv.pv_orientations().len(), 3);
    approx_eq(pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(), 210.0);
    approx_eq(
        pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
        950.0 + 0.8 * 210.0,
    );
}

#[test]
fn opposite_surface_bifacial_splits_the_electrical_and_thermal_planes() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let front = sunny_front(front_sid);
    let rear = rear_surface(rear_sid);

    let mut mono_cfg = base_pv_typed_config();
    mono_cfg.bifacial = None;
    let (mut mono, env) = initialized_pv(mono_cfg, vec![front.clone(), rear.clone()]);
    step_once(&mut mono, &env);
    assert_eq!(mono.telemetry().get(tk::REAR_IRRADIANCE_W_M2), None);

    let (mut bifacial, env) = initialized_pv(opposite_surface_config(0.8), vec![front, rear]);
    step_once(&mut bifacial, &env);

    let rear_poa = bifacial.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
    assert!(rear_poa > 0.0, "the rear harvest produces a rear POA");
    let g_elec = bifacial.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
    let g_front = mono.telemetry().get(tk::IRRADIANCE_W_M2).unwrap();
    approx_eq(g_elec, g_front + 0.8 * rear_poa);
    let expected_cell_temp = cell_temperature_noct_wind(
        env.weather.outdoor_temp_c,
        g_front + rear_poa,
        DEFAULT_NOCT_C,
        env.weather.wind_speed_m_s,
    );
    approx_eq(
        bifacial.telemetry().get(tk::CELL_TEMP_C).unwrap(),
        expected_cell_temp,
    );
    assert!(
        bifacial.telemetry().get(tk::CELL_TEMP_C).unwrap()
            > mono.telemetry().get(tk::CELL_TEMP_C).unwrap(),
        "the thermal plane absorbs the unweighted rear"
    );
    assert!(
        bifacial.telemetry().get(tk::DC_POWER_KW).unwrap()
            > mono.telemetry().get(tk::DC_POWER_KW).unwrap()
    );
}

#[test]
fn opposite_surface_applies_the_rear_iam_and_shading() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let front = sunny_front(front_sid);
    let rear = rear_surface(rear_sid);

    let (mut unshaded, env) = initialized_pv(
        opposite_surface_config(0.8),
        vec![front.clone(), rear.clone()],
    );
    step_once(&mut unshaded, &env);
    let unshaded_rear = unshaded.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();

    let mut iam_cfg = opposite_surface_config(0.8);
    iam_cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    let (mut with_iam, env) = initialized_pv(iam_cfg, vec![front.clone(), rear.clone()]);
    step_once(&mut with_iam, &env);
    let iam_rear = with_iam.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
    assert!(
        iam_rear < unshaded_rear,
        "the rear IAM attenuates the rear: {iam_rear} vs {unshaded_rear}"
    );

    let mut shade_cfg = opposite_surface_config(0.8);
    shade_cfg.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.5,
    });
    let (mut shaded, env) = initialized_pv(shade_cfg, vec![front, rear]);
    step_once(&mut shaded, &env);
    let shaded_rear = shaded.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
    approx_eq(shaded_rear, 0.5 * unshaded_rear);
}

#[test]
fn opposite_surface_resolves_geometric_shading_at_the_rear_orientation() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let shading = PvShadingConfig::Obstruction {
        azimuth_deg: 180.0,
        elevation_deg: 30.0,
        width_deg: 60.0,
        sky_view_factor: None,
        ground_view_factor: Some(0.25),
    };
    let front_factors = shading
        .resolve(30.0, 180.0)
        .unwrap()
        .factors(10.0, 180.0, 6);
    let rear_factors = shading.resolve(150.0, 0.0).unwrap().factors(10.0, 180.0, 6);
    assert_ne!(front_factors.diffuse, rear_factors.diffuse);
    let mut cfg = opposite_surface_config(0.8);
    cfg.shading = Some(shading);
    let mut front = sunny_front(front_sid);
    front.direct_w_m2 = 0.0;
    let mut rear = rear_surface(rear_sid);
    rear.direct_w_m2 = 0.0;
    let (mut pv, mut env) = initialized_pv(cfg, vec![front, rear]);
    env.weather.solar_altitude_deg = 10.0;
    env.weather.solar_azimuth_deg = 180.0;

    step_once(&mut pv, &env);

    approx_eq(
        pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(),
        80.0 * rear_factors.diffuse + 40.0 * rear_factors.reflected,
    );
}

#[test]
fn ground_view_factor_bifacial_harvests_the_rear_without_a_rear_surface() {
    let mut cfg = base_pv_typed_config();
    cfg.bifacial = Some(PvBifacialConfig::GroundViewFactor {
        bifaciality_factor: 0.75,
        ground_clearance_m: 1.0,
        module_length_m: 1.7,
        ground_albedo: None,
        rear_obstruction_factor: 1.0,
    });
    let sid = front_surface_id(&cfg);
    let (mut pv, mut env) = initialized_pv(cfg, vec![sunny_front(sid)]);
    env.weather.ghi_w_m2 = 900.0;
    env.weather.dni_w_m2 = 800.0;
    env.weather.dhi_w_m2 = 100.0;
    env.weather.ground_albedo = 0.2;
    step_once(&mut pv, &env);

    let rear = pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap();
    assert!(
        rear > 0.0,
        "the ground-view rear harvest produces a rear POA"
    );
    assert_eq!(
        pv.pv_orientations().len(),
        1,
        "GroundViewFactor registers no extra Perez surface"
    );
    let g_front = sunny_front(sid).direct_w_m2
        + sunny_front(sid).diffuse_w_m2
        + sunny_front(sid).reflected_w_m2;
    approx_eq(
        pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
        g_front + 0.75 * rear,
    );
}

#[test]
fn ground_view_factor_applies_fixed_and_geometric_rear_shading() {
    let bifacial = PvBifacialConfig::GroundViewFactor {
        bifaciality_factor: 0.75,
        ground_clearance_m: 1.0,
        module_length_m: 1.7,
        ground_albedo: None,
        rear_obstruction_factor: 1.0,
    };
    let mut unshaded_cfg = base_pv_typed_config();
    unshaded_cfg.bifacial = Some(bifacial.clone());
    let sid = front_surface_id(&unshaded_cfg);
    let mut front = sunny_front(sid);
    // Sun behind the front plane so the rear also receives direct beam.
    front.angle_of_incidence_rad = 2.2;

    let run = |cfg: PvConfig| {
        let (mut pv, mut env) = initialized_pv(cfg, vec![front.clone()]);
        env.weather.ghi_w_m2 = 900.0;
        env.weather.dni_w_m2 = 700.0;
        env.weather.dhi_w_m2 = 120.0;
        env.weather.ground_albedo = 0.2;
        env.weather.solar_altitude_deg = 10.0;
        env.weather.solar_azimuth_deg = 180.0;
        step_once(&mut pv, &env);
        (
            pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(),
            pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
            pv.telemetry().get(tk::DC_POWER_KW).unwrap(),
            pv.telemetry().get(tk::CELL_TEMP_C).unwrap(),
            env,
        )
    };

    let (unshaded_rear, unshaded_elec, unshaded_dc, unshaded_temp, _) = run(unshaded_cfg.clone());
    assert!(unshaded_rear > 0.0);

    // Fixed 50% shading scales both front and rear uniformly.
    let mut fixed_cfg = unshaded_cfg.clone();
    fixed_cfg.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.5,
    });
    let (fixed_rear, fixed_elec, fixed_dc, fixed_temp, env) = run(fixed_cfg);
    approx_eq(fixed_rear, 0.5 * unshaded_rear);
    approx_eq(fixed_elec, 0.5 * unshaded_elec);
    assert!(fixed_dc < unshaded_dc, "DC power must fall under shading");
    assert!(
        fixed_temp < unshaded_temp,
        "thermal irradiance and cell temp must fall under shading"
    );
    let front_poa = front.direct_w_m2 + front.diffuse_w_m2 + front.reflected_w_m2;
    let expected_fixed_temp = cell_temperature_noct_wind(
        env.weather.outdoor_temp_c,
        0.5 * front_poa + fixed_rear,
        DEFAULT_NOCT_C,
        env.weather.wind_speed_m_s,
    );
    approx_eq(fixed_temp, expected_fixed_temp);

    // Geometric obstruction shading resolves rear sky/ground/beam at the rear
    // orientation (150 deg tilt, 0 deg azimuth), distinct from the front.
    let obstruction = PvShadingConfig::Obstruction {
        azimuth_deg: 180.0,
        elevation_deg: 30.0,
        width_deg: 60.0,
        sky_view_factor: None,
        ground_view_factor: Some(0.25),
    };
    let front_factors = obstruction
        .resolve(30.0, 180.0)
        .unwrap()
        .factors(10.0, 180.0, 6);
    let rear_factors = obstruction
        .resolve(150.0, 0.0)
        .unwrap()
        .factors(10.0, 180.0, 6);
    assert_ne!(front_factors.diffuse, rear_factors.diffuse);
    assert_eq!(rear_factors.beam, 0.0);

    let mut geom_cfg = unshaded_cfg;
    geom_cfg.shading = Some(obstruction);
    let (geom_rear, geom_elec, geom_dc, geom_temp, env) = run(geom_cfg);

    let ResolvedBifacial::GroundViewFactor(model) =
        bifacial.resolve(30.0_f64.to_radians()).unwrap()
    else {
        panic!("expected GroundViewFactor");
    };
    let expected_rear = model.rear_irradiance(
        &ResolvedIam::default(),
        GroundViewFactorInputs {
            front_aoi_rad: front.angle_of_incidence_rad,
            ghi_w_m2: 900.0,
            dni_w_m2: 700.0,
            dhi_w_m2: 120.0,
            albedo: 0.2,
            shading: rear_factors,
        },
    );
    let expected_front = front.direct_w_m2 * front_factors.beam
        + front.diffuse_w_m2 * front_factors.diffuse
        + front.reflected_w_m2 * front_factors.reflected;
    approx_eq(geom_rear, expected_rear);
    approx_eq(geom_elec, expected_front + 0.75 * expected_rear);
    assert!(geom_rear < unshaded_rear);
    assert!(geom_elec < unshaded_elec);
    assert!(geom_dc < unshaded_dc);
    assert!(geom_temp < unshaded_temp);
    let expected_geom_temp = cell_temperature_noct_wind(
        env.weather.outdoor_temp_c,
        expected_front + expected_rear,
        DEFAULT_NOCT_C,
        env.weather.wind_speed_m_s,
    );
    approx_eq(geom_temp, expected_geom_temp);
}

#[test]
fn bifacial_soiling_attenuates_only_the_front_in_both_modes() {
    let models = [
        PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 1.0,
        },
        PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.8,
            ground_clearance_m: 1.0,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 1.0,
        },
    ];
    for bifacial in models {
        let mut clean_cfg = base_pv_typed_config();
        clean_cfg.system_losses_fraction = Some(0.0);
        clean_cfg.bifacial = Some(bifacial);
        let mut soiled_cfg = clean_cfg.clone();
        soiled_cfg.soiling = Some(SoilingConfig {
            rain_accum_period_s: 900.0,
            cleaning_threshold_m: 1.0,
            soiling_loss_rate_per_s: 0.0,
            grace_period_s: 0.0,
            max_soiling: 0.5,
            initial_soiling: 0.5,
        });
        let front_sid = front_surface_id(&clean_cfg);
        let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
        let surfaces = vec![sunny_front(front_sid), rear_surface(rear_sid)];
        let run = |cfg| {
            let (mut pv, mut env) = initialized_pv(cfg, surfaces.clone());
            env.weather.ghi_w_m2 = 900.0;
            env.weather.dni_w_m2 = 800.0;
            env.weather.dhi_w_m2 = 100.0;
            env.weather.ground_albedo = 0.2;
            step_once(&mut pv, &env);
            (
                pv.telemetry().get(tk::IRRADIANCE_W_M2).unwrap(),
                pv.telemetry().get(tk::REAR_IRRADIANCE_W_M2).unwrap(),
            )
        };

        let (clean_elec, clean_rear) = run(clean_cfg);
        let (soiled_elec, soiled_rear) = run(soiled_cfg);

        assert!(clean_rear > 0.0);
        approx_eq(clean_elec, 950.0 + 0.8 * clean_rear);
        approx_eq(soiled_rear, clean_rear);
        approx_eq(soiled_elec, 0.5 * 950.0 + 0.8 * clean_rear);
    }
}

#[test]
fn reinitializing_toggles_the_conditional_channels_cleanly() {
    assert_eq!(
        PV::checkpoint_version(),
        8,
        "reinitialization does not change the checkpoint version"
    );

    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let surfaces = vec![sunny_front(front_sid), rear_surface(rear_sid)];

    let mut active = base_pv_typed_config();
    active.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    active.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let active_ec =
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), active).unwrap();
    let inactive_ec = EquipmentConfig::from_typed(
        "PV South".to_string(),
        "PV".to_string(),
        base_pv_typed_config(),
    )
    .unwrap();
    let env = env_with_surfaces(surfaces, 25.0);

    let mut pv = PV::new(active_ec.clone());
    pv.init(&active_ec, &env).unwrap();
    assert!(pv.telemetry().contains_key(tk::IAM_FACTOR));
    assert!(pv.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2));
    assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 1);
    assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 1);

    pv.init(&inactive_ec, &env).unwrap();
    assert!(!pv.telemetry().contains_key(tk::IAM_FACTOR));
    assert!(!pv.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2));
    assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 0);
    assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 0);
    let inactive_json = serde_json::to_string(pv.telemetry()).unwrap();
    assert!(
        !inactive_json.contains(tk::IAM_FACTOR),
        "an unregistered channel leaves no JSON tombstone: {inactive_json}"
    );

    pv.init(&active_ec, &env).unwrap();
    assert!(pv.telemetry().contains_key(tk::IAM_FACTOR));
    assert_eq!(declared_field_count(&pv, tk::IAM_FACTOR), 1);
    assert_eq!(declared_field_count(&pv, tk::REAR_IRRADIANCE_W_M2), 1);
    let active_json = serde_json::to_string(pv.telemetry()).unwrap();
    let decoded: hares_types::Telemetry = serde_json::from_str(&active_json).unwrap();
    assert!(decoded.contains_key(tk::IAM_FACTOR));
    assert!(decoded.contains_key(tk::REAR_IRRADIANCE_W_M2));
}

/// A re-initialization that toggles the conditional `IAM_FACTOR` and
/// `REAR_IRRADIANCE_W_M2` channels registers and unregisters keys, bumping the
/// schema generation. The next step must refresh every warm slot cache and
/// publish exactly a freshly initialized instance's channels, bit for bit.
#[test]
fn reinitialization_then_step_refreshes_stale_slot_caches() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let surfaces = vec![sunny_front(front_sid), rear_surface(rear_sid)];
    let env = env_with_surfaces(surfaces.clone(), 25.0);

    let mut active_cfg = base_pv_typed_config();
    active_cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    active_cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    });
    let active_ec =
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), active_cfg.clone())
            .unwrap();
    let inactive_ec = EquipmentConfig::from_typed(
        "PV South".to_string(),
        "PV".to_string(),
        base_pv_typed_config(),
    )
    .unwrap();

    fn telemetry_bits(pv: &PV) -> std::collections::BTreeMap<&str, u64> {
        pv.telemetry()
            .iter()
            .map(|(key, value)| (key, value.to_bits()))
            .collect()
    }

    // A reused unit whose caches were warmed against the active schema.
    let mut reused = PV::new(active_ec.clone());
    reused.init(&active_ec, &env).unwrap();
    step_once(&mut reused, &env);
    assert!(
        reused.telemetry().contains_key(tk::IAM_FACTOR)
            && reused.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2),
        "fixture: the active config must register both conditional channels"
    );

    // Toggle the conditional channels off: unregister bumps the generation.
    reused.init(&inactive_ec, &env).unwrap();
    let reused_off_ports = step_once(&mut reused, &env);
    let (mut fresh_off, _) = initialized_pv(base_pv_typed_config(), surfaces.clone());
    let fresh_off_ports = step_once(&mut fresh_off, &env);

    assert!(
        !fresh_off.telemetry().contains_key(tk::IAM_FACTOR)
            && !fresh_off.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2),
        "fixture: the inactive config leaves the conditional channels unregistered"
    );
    assert!(
        fresh_off
            .telemetry()
            .get(tk::AC_POWER_KW)
            .is_some_and(|p| p > 0.0),
        "fixture: the inactive step must publish a positive AC power so the parity \
         comparison is not vacuous"
    );
    assert_eq!(
        reused_off_ports.electrical.net_active_w(),
        fresh_off_ports.electrical.net_active_w(),
        "the reused unit's inactive step must match a fresh unit's port output"
    );
    assert_eq!(
        telemetry_bits(&reused),
        telemetry_bits(&fresh_off),
        "a re-init to inactive must refresh every warm cache so the step publishes \
         exactly a fresh inactive unit's channels"
    );

    // Toggle back on: insert re-registers both conditional channels.
    reused.init(&active_ec, &env).unwrap();
    step_once(&mut reused, &env);
    let (mut fresh_on, _) = initialized_pv(active_cfg, surfaces);
    step_once(&mut fresh_on, &env);

    assert!(
        fresh_on.telemetry().contains_key(tk::IAM_FACTOR)
            && fresh_on.telemetry().contains_key(tk::REAR_IRRADIANCE_W_M2),
        "fixture: the active config registers both conditional channels"
    );
    assert!(
        fresh_on
            .telemetry()
            .get(tk::IAM_FACTOR)
            .is_some_and(|f| f > 0.0)
            && fresh_on
                .telemetry()
                .get(tk::REAR_IRRADIANCE_W_M2)
                .is_some_and(|r| r > 0.0),
        "fixture: the active step must publish both conditional channels"
    );
    assert_eq!(
        telemetry_bits(&reused),
        telemetry_bits(&fresh_on),
        "a re-init back to active must refresh the caches and match a fresh unit \
         bit for bit"
    );
}

#[test]
fn opposite_surface_init_requires_the_rear_irradiance_surface() {
    let cfg = opposite_surface_config(0.8);
    let front_sid = front_surface_id(&cfg);
    let config =
        EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
    let env = env_with_surfaces(vec![sunny_front(front_sid)], 25.0);
    let mut pv = PV::new(config.clone());

    let err = pv
        .init(&config, &env)
        .expect_err("an opposite-surface array needs its rear irradiance");
    assert!(
        err.to_string().contains("rear SurfaceIrradiance"),
        "the error names the missing rear surface: {err}"
    );
}

#[test]
fn init_fails_closed_for_optics_paired_with_a_sam_lut_or_insulated_back() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let env = env_with_surfaces(vec![sunny_front(front_sid)], 25.0);

    let cases: Vec<(&str, PvConfig)> = vec![
        ("iam", {
            let mut cfg = base_pv_typed_config();
            cfg.sam_lut_path = Some("lut.csv".to_string());
            cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
            cfg
        }),
        ("bifacial", {
            let mut cfg = base_pv_typed_config();
            cfg.sam_lut_path = Some("lut.csv".to_string());
            cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.8,
                rear_obstruction_factor: 1.0,
            });
            cfg
        }),
        ("inverter_model", {
            let mut cfg = base_pv_typed_config();
            cfg.sam_lut_path = Some("lut.csv".to_string());
            cfg.inverter_efficiency = None;
            cfg.inverter_capacity_w = Some(5000.0);
            cfg.inverter_model = Some(sandia_model());
            cfg
        }),
        ("InsulatedBack", {
            let mut cfg = base_pv_typed_config();
            cfg.array_type = Some("InsulatedBack".to_string());
            cfg.bifacial = Some(PvBifacialConfig::OppositeSurface {
                bifaciality_factor: 0.8,
                rear_obstruction_factor: 1.0,
            });
            cfg
        }),
    ];

    for (needle, cfg) in cases {
        let config =
            EquipmentConfig::from_typed("PV South".to_string(), "PV".to_string(), cfg).unwrap();
        let mut pv = PV::new(config.clone());
        let err = pv
            .init(&config, &env)
            .expect_err("the conflicting configuration must fail closed at init");
        assert!(
            err.to_string().contains(needle),
            "the error must name {needle}: {err}"
        );
    }
}

#[test]
fn stepping_with_active_optics_and_inverter_allocates_nothing() {
    let front_sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    for bifacial in [
        PvBifacialConfig::OppositeSurface {
            bifaciality_factor: 0.8,
            rear_obstruction_factor: 0.9,
        },
        PvBifacialConfig::GroundViewFactor {
            bifaciality_factor: 0.75,
            ground_clearance_m: 1.0,
            module_length_m: 1.7,
            ground_albedo: None,
            rear_obstruction_factor: 0.9,
        },
    ] {
        let mut cfg = base_pv_typed_config();
        cfg.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
        cfg.shading = Some(PvShadingConfig::Obstruction {
            azimuth_deg: 180.0,
            elevation_deg: 30.0,
            width_deg: 60.0,
            sky_view_factor: None,
            ground_view_factor: Some(0.5),
        });
        cfg.bifacial = Some(bifacial);
        cfg.inverter_efficiency = None;
        cfg.inverter_capacity_w = Some(5000.0);
        cfg.inverter_model = Some(sandia_model());
        cfg.export_limit_w = Some(3000.0);
        let (mut pv, mut env) =
            initialized_pv(cfg, vec![sunny_front(front_sid), rear_surface(rear_sid)]);
        env.weather.ghi_w_m2 = 900.0;
        env.weather.dni_w_m2 = 800.0;
        env.weather.dhi_w_m2 = 100.0;
        env.weather.ground_albedo = 0.2;
        let mut ports = PortSlots::default();
        // Warm-in: the first step fills any lazily sized structure.
        pv.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        for _ in 0..4 {
            ports.zero();
            pv.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test build installs the counting allocator");
        assert_eq!(after, before, "the active PV step must not allocate");
    }
}
