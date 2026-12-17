//! Tests for the shared DC harvest engine: `PvHarvestSpec` agreement between
//! `PvConfig` and `DcPvConfig`, `DcPvConfig` parse-time rejection of AC-only
//! keys, and the `PvHarvestModel` DC output.

use std::time::Duration;

use hares_types::{EnvironmentState, PortSlots, SurfaceIrradiance, telemetry_keys as tk};

use super::super::harvest::compute_direct_power;
use super::super::{
    DcPvConfig, Equipment, EquipmentConfig, PV, PvArraySpec, PvBifacialConfig, PvConfig,
    PvHarvestModel, PvIamConfig, PvInverterModelConfig, PvShadingConfig,
    surface_id_for_orientation,
};
use super::fixtures::{front_surface_id, rear_surface, sunny_front};
use super::{
    base_pv_typed_config, env_with_surfaces, temp_lut_path, write_pv_lut_parquet_with_meta,
};

/// A `DcPvConfig` carrying the same DC fields as a `PvConfig`.
fn dc_config_from(pv: &PvConfig) -> DcPvConfig {
    DcPvConfig {
        capacity_w: pv.capacity_w,
        tilt_deg: pv.tilt_deg,
        azimuth_deg: pv.azimuth_deg,
        mount_location: pv.mount_location,
        attached_boundary_id: pv.attached_boundary_id,
        module_type: pv.module_type.clone(),
        noct_c: pv.noct_c,
        array_type: pv.array_type.clone(),
        system_losses_fraction: pv.system_losses_fraction,
        surface_resolution_deg: pv.surface_resolution_deg,
        sam_lut_path: pv.sam_lut_path.clone(),
        soiling: pv.soiling.clone(),
        shading: pv.shading.clone(),
        iam: pv.iam.clone(),
        bifacial: pv.bifacial.clone(),
        arrays: pv.arrays.clone(),
    }
}

fn opposite_surface() -> PvBifacialConfig {
    PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 1.0,
    }
}

fn array_spec(
    capacity_w: f64,
    tilt_deg: f64,
    azimuth_deg: f64,
    attached_boundary_id: Option<u32>,
) -> PvArraySpec {
    PvArraySpec {
        capacity_w,
        tilt_deg: Some(tilt_deg),
        azimuth_deg: Some(azimuth_deg),
        module_type: None,
        noct_c: None,
        array_type: None,
        sam_lut_path: None,
        attached_boundary_id,
        shading: None,
        iam: None,
        bifacial: None,
    }
}

// --- DcPvConfig parse-time contract ---

#[test]
fn a_dc_pv_config_accepts_the_full_dc_only_surface() {
    let json = serde_json::json!({
        "capacity_w": 8000.0,
        "surface_resolution_deg": 1.0,
        "system_losses_fraction": 0.12,
        "attached_boundary_id": 3,
        "shading": { "model": "fixed", "annual_fraction": 0.05 },
        "iam": { "model": "martin_ruiz", "a_r": 0.16 },
        "bifacial": { "model": "opposite_surface", "bifaciality_factor": 0.8 },
        "arrays": [
            {
                "capacity_w": 5000.0,
                "tilt_deg": 30.0,
                "azimuth_deg": 180.0,
                "attached_boundary_id": 1,
                "shading": { "model": "fixed", "annual_fraction": 0.1 },
                "iam": { "model": "none" }
            },
            {
                "capacity_w": 3000.0,
                "tilt_deg": 20.0,
                "azimuth_deg": 90.0,
                "bifacial": { "model": "none" },
                "iam": { "model": "tabulated", "points": [[0.0, 1.0], [60.0, 0.9]] }
            }
        ]
    });
    let config: DcPvConfig =
        serde_json::from_value(json).expect("a DC-only config must deserialize");
    assert_eq!(config.capacity_w, 8000.0);
    assert_eq!(config.arrays.as_ref().map(Vec::len), Some(2));
    assert_eq!(
        config.as_harvest_spec().roof_attachments(),
        vec![(1, 5000.0)]
    );
    config.validate().expect("the config is physically valid");
}

#[test]
fn a_dc_pv_config_rejects_every_ac_only_key_fail_closed() {
    for key in [
        "equipment_id",
        "zone_id",
        "inverter_capacity_w",
        "inverter_efficiency",
        "inverter_model",
        "export_limit_w",
        "power_factor",
        "der_1547",
    ] {
        let mut object = serde_json::Map::new();
        object.insert("capacity_w".to_string(), serde_json::json!(5000.0));
        object.insert(key.to_string(), serde_json::json!(1));
        let err = serde_json::from_value::<DcPvConfig>(serde_json::Value::Object(object))
            .expect_err("an AC-only key must be rejected at parse time");
        assert!(
            err.to_string().contains("unknown field"),
            "{key} must be rejected as an unknown field, got: {err}"
        );
    }
}

#[test]
fn a_dc_pv_config_round_trips_through_serde() {
    let config: DcPvConfig = serde_json::from_value(serde_json::json!({
        "capacity_w": 5000.0,
        "tilt_deg": 30.0,
        "azimuth_deg": 180.0,
        "iam": { "model": "tabulated", "points": [[0.0, 1.0], [60.0, 0.9]] },
        "bifacial": { "model": "opposite_surface", "bifaciality_factor": 0.75 }
    }))
    .unwrap();
    let value = serde_json::to_value(&config).unwrap();
    let recovered: DcPvConfig = serde_json::from_value(value).unwrap();
    assert_eq!(recovered, config);
}

#[test]
fn a_dc_pv_config_validate_rejects_the_same_dc_defects_as_a_pv_config() {
    let invalid = [
        serde_json::json!({ "capacity_w": 0.0 }),
        serde_json::json!({ "capacity_w": 5000.0, "tilt_deg": 120.0 }),
        serde_json::json!({ "capacity_w": 5000.0, "system_losses_fraction": 1.5 }),
        serde_json::json!({ "capacity_w": 5000.0, "arrays": [] }),
        serde_json::json!({
            "capacity_w": 5000.0,
            "arrays": [{ "capacity_w": 1000.0, "tilt_deg": 30.0, "azimuth_deg": 180.0 }]
        }),
    ];
    for json in invalid {
        let dc: DcPvConfig = serde_json::from_value(json.clone()).expect("parse succeeds");
        let pv: PvConfig = serde_json::from_value(json).expect("parse succeeds");
        assert!(
            dc.validate().is_err(),
            "an invalid DC-only config must fail DcPvConfig validation: {dc:?}"
        );
        assert!(
            pv.validate().is_err(),
            "the same DC defect must fail PvConfig validation: {pv:?}"
        );
    }
}

#[test]
fn multi_array_configs_reject_a_non_finite_total_capacity() {
    let mut pv = base_pv_typed_config();
    pv.capacity_w = f64::NAN;
    pv.arrays = Some(vec![
        array_spec(3000.0, 30.0, 180.0, None),
        array_spec(2000.0, 30.0, 180.0, None),
    ]);
    let dc = dc_config_from(&pv);

    assert!(
        pv.validate().is_err(),
        "a NaN total must not bypass the array-capacity comparison"
    );
    assert!(
        dc.validate().is_err(),
        "the nested DC config must enforce the same finite-total boundary"
    );
}

// --- Shared PvHarvestSpec derivation ---

#[test]
fn pv_and_dc_pv_configs_derive_identical_orientations_and_attachments() {
    let mut pv = base_pv_typed_config();
    pv.capacity_w = 8000.0;
    pv.surface_resolution_deg = Some(1.0);
    pv.attached_boundary_id = Some(7);
    pv.bifacial = Some(opposite_surface());
    pv.arrays = Some(vec![
        array_spec(5000.0, 30.0, 180.0, Some(1)),
        PvArraySpec {
            bifacial: Some(PvBifacialConfig::None {}),
            ..array_spec(3000.0, 20.0, 90.0, None)
        },
    ]);
    let dc = dc_config_from(&pv);

    assert_eq!(
        pv.array_orientations("PV").unwrap(),
        dc.as_harvest_spec().array_orientations("PV").unwrap()
    );
    assert_eq!(
        pv.irradiance_orientations("PV").unwrap(),
        dc.as_harvest_spec().irradiance_orientations("PV").unwrap()
    );
    assert_eq!(
        pv.roof_attachments(),
        dc.as_harvest_spec().roof_attachments()
    );
    // Front, rear, then the opted-out front only.
    assert_eq!(pv.irradiance_orientations("PV").unwrap().len(), 3);
}

#[test]
fn pv_and_dc_pv_configs_reject_the_same_optical_combinations() {
    let cases = [
        // SAM LUT with an active IAM.
        serde_json::json!({
            "capacity_w": 5000.0,
            "tilt_deg": 30.0,
            "azimuth_deg": 180.0,
            "sam_lut_path": "lut.csv",
            "iam": { "model": "martin_ruiz", "a_r": 0.16 }
        }),
        // SAM LUT with an active bifacial model.
        serde_json::json!({
            "capacity_w": 5000.0,
            "tilt_deg": 30.0,
            "azimuth_deg": 180.0,
            "sam_lut_path": "lut.csv",
            "bifacial": { "model": "opposite_surface", "bifaciality_factor": 0.8 }
        }),
        // Bifacial rear irradiance on an InsulatedBack array.
        serde_json::json!({
            "capacity_w": 5000.0,
            "tilt_deg": 30.0,
            "azimuth_deg": 180.0,
            "array_type": "InsulatedBack",
            "bifacial": { "model": "opposite_surface", "bifaciality_factor": 0.8 }
        }),
    ];
    for json in cases {
        let pv: PvConfig = serde_json::from_value(json.clone()).unwrap();
        let dc: DcPvConfig = serde_json::from_value(json).unwrap();
        let pv_err = pv
            .validate()
            .expect_err("PvConfig must reject the combination");
        let dc_err = dc
            .validate()
            .expect_err("DcPvConfig must reject the combination");
        assert_eq!(
            pv_err.to_string(),
            dc_err.to_string(),
            "both configs must reject with the same diagnostic"
        );
    }
}

#[test]
fn a_valid_optical_configuration_is_accepted_by_both_configs() {
    let json = serde_json::json!({
        "capacity_w": 5000.0,
        "tilt_deg": 30.0,
        "azimuth_deg": 180.0,
        "shading": { "model": "fixed", "annual_fraction": 0.05 },
        "iam": { "model": "martin_ruiz", "a_r": 0.16 },
        "bifacial": { "model": "opposite_surface", "bifaciality_factor": 0.8 }
    });
    let pv: PvConfig = serde_json::from_value(json.clone()).unwrap();
    let dc: DcPvConfig = serde_json::from_value(json).unwrap();
    assert!(pv.validate().is_ok());
    assert!(dc.validate().is_ok());
}

// --- Harvest model output ---

#[test]
fn the_harvest_model_dc_matches_the_direct_pvwatts_formula_bitwise() {
    let mut cfg = base_pv_typed_config();
    cfg.system_losses_fraction = Some(0.0);
    cfg.inverter_efficiency = Some(1.0);
    let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let env = env_with_surfaces(vec![sunny_front(sid)], 25.0);

    let mut model =
        PvHarvestModel::new(cfg.as_harvest_spec(), &env, &mut Vec::new(), "PV", 1.0).unwrap();
    model.step(&env).unwrap();

    // `sunny_front` totals 950 W/m2 of plane-of-array irradiance.
    let (expected_dc, _) = compute_direct_power(
        &model.arrays()[0],
        950.0,
        env.weather.outdoor_temp_c,
        env.weather.wind_speed_m_s,
        0.0,
        1.0,
    );
    assert_eq!(model.per_array_dc_w()[0].to_bits(), expected_dc.to_bits());
    assert_eq!(
        model.output().total_dc_power_w.to_bits(),
        expected_dc.to_bits()
    );
}

#[test]
fn the_scalar_ac_aggregate_is_the_ordered_per_array_direct_sum() {
    // Two arrays with distinct capacities, no part-load model and no export
    // cap, so PV takes the legacy scalar path: the AC aggregate is the ordered
    // sum of each array's `(dc * efficiency).max(0.0)`.
    let mut cfg = base_pv_typed_config();
    cfg.capacity_w = 5000.0;
    cfg.arrays = Some(vec![
        array_spec(3000.0, 30.0, 180.0, None),
        array_spec(2000.0, 30.0, 180.0, None),
    ]);
    cfg.system_losses_fraction = Some(0.0);
    let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let env = env_with_surfaces(vec![sunny_front(sid)], 25.0);
    let equipment = EquipmentConfig::from_typed("PV".to_string(), "PV".to_string(), cfg).unwrap();
    let mut pv = PV::new(equipment.clone());
    pv.init(&equipment, &env).unwrap();

    let mut ports = PortSlots::default();
    pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();

    // Independently derive each array's DC from the direct PVWatts formula,
    // then sum the scalar AC contributions in array order.
    let per_array_dc: Vec<f64> = pv
        .harvest
        .arrays()
        .iter()
        .map(|array| {
            compute_direct_power(
                array,
                950.0,
                env.weather.outdoor_temp_c,
                env.weather.wind_speed_m_s,
                pv.harvest.effective_system_losses_fraction,
                pv.inverter_efficiency,
            )
            .0
        })
        .collect();
    let expected_dc: f64 = per_array_dc.iter().sum();
    let expected_ac: f64 = per_array_dc
        .iter()
        .map(|dc| (dc * pv.inverter_efficiency).max(0.0))
        .sum();
    assert_eq!(
        pv.telemetry().get(tk::DC_POWER_KW).unwrap().to_bits(),
        expected_dc.to_bits()
    );
    assert_eq!(
        pv.telemetry().get(tk::AC_POWER_KW).unwrap().to_bits(),
        expected_ac.to_bits()
    );
}

fn initial_soiling() -> super::super::soiling::SoilingConfig {
    super::super::soiling::SoilingConfig {
        rain_accum_period_s: 900.0,
        cleaning_threshold_m: 1.0,
        soiling_loss_rate_per_s: 0.0,
        grace_period_s: 0.0,
        max_soiling: 0.5,
        initial_soiling: 0.125,
    }
}

fn assert_established_step(
    label: &str,
    cfg: PvConfig,
    env: EnvironmentState,
    expected: &[(&str, u64)],
    expected_port_generation: u64,
) {
    let config = EquipmentConfig::from_typed(label.to_string(), "PV".to_string(), cfg).unwrap();
    let mut pv = PV::new(config.clone());
    pv.init(&config, &env).unwrap();
    let mut ports = PortSlots::default();
    pv.step(&env, Duration::from_secs(60), &mut ports).unwrap();
    for (key, expected_bits) in expected {
        assert_eq!(
            pv.telemetry().get(key).map(f64::to_bits),
            Some(*expected_bits),
            "{label} {key} must preserve the established arithmetic"
        );
    }
    assert_eq!(
        ports.electrical.generation_power_w.to_bits(),
        expected_port_generation,
        "{label} port generation must preserve the established arithmetic"
    );
}

/// Golden bits from the established standalone implementation pin the
/// extraction's zero-drift contract across scalar multi-array summation, LUT
/// recovery, optical aggregation, soiling and part-load conversion.
#[test]
fn standalone_pv_preserves_established_arithmetic_bitwise() {
    let mut direct = base_pv_typed_config();
    direct.capacity_w = 5000.0;
    direct.system_losses_fraction = Some(0.13);
    direct.inverter_efficiency = Some(0.97);
    direct.arrays = Some(vec![
        array_spec(3000.0, 30.0, 180.0, None),
        array_spec(2000.0, 20.0, 90.0, None),
    ]);
    let sid0 = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let sid1 = surface_id_for_orientation(20.0, 90.0, 5.0).unwrap();
    let env = env_with_surfaces(
        vec![
            SurfaceIrradiance {
                surface_id: sid0,
                direct_w_m2: 700.0,
                diffuse_w_m2: 100.0,
                reflected_w_m2: 20.0,
                angle_of_incidence_rad: 0.4,
            },
            SurfaceIrradiance {
                surface_id: sid1,
                direct_w_m2: 200.0,
                diffuse_w_m2: 50.0,
                reflected_w_m2: 10.0,
                angle_of_incidence_rad: 0.7,
            },
        ],
        20.0,
    );
    assert_established_step(
        "direct_multi",
        direct,
        env,
        &[
            (tk::DC_POWER_KW, 4657621572564508048),
            (tk::AC_POWER_KW, 4657459477839784478),
            (tk::IRRADIANCE_W_M2, 4648453687260217344),
            (tk::CELL_TEMP_C, 4629883878305618798),
            (tk::SHADING_FACTOR, 4607182418800017408),
            (tk::SOILING_RATIO, 4607182418800017408),
            (tk::INVERTER_EFFICIENCY, 4606912202822375178),
            (tk::INVERTER_CLIPPING_KW, 0),
            (tk::CURTAILMENT_KW, 0),
        ],
        13880831514694560286,
    );

    let (_dir, path) = temp_lut_path("pv_lut_bit_parity", "parquet");
    write_pv_lut_parquet_with_meta(&path, 3.8, 0.96, 0.14);
    let mut lut = base_pv_typed_config();
    lut.sam_lut_path = Some(path.to_string_lossy().into_owned());
    lut.system_losses_fraction = Some(0.11);
    lut.inverter_efficiency = Some(0.93);
    lut.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.1,
    });
    lut.soiling = Some(initial_soiling());
    let sid = front_surface_id(&lut);
    let mut env = env_with_surfaces(vec![sunny_front(sid)], 25.0);
    env.weather.solar_altitude_deg = 60.0;
    env.weather.solar_azimuth_deg = 180.0;
    assert_established_step(
        "lut",
        lut,
        env,
        &[
            (tk::DC_POWER_KW, 4659471715890023019),
            (tk::AC_POWER_KW, 4658963984832881974),
            (tk::IRRADIANCE_W_M2, 4649791792911220736),
            (tk::CELL_TEMP_C, 4631065460622753792),
            (tk::SHADING_FACTOR, 4606281698874543309),
            (tk::SOILING_RATIO, 4606056518893174784),
            (tk::INVERTER_EFFICIENCY, 4606551914852185539),
            (tk::INVERTER_CLIPPING_KW, 0),
            (tk::CURTAILMENT_KW, 0),
        ],
        13882336021687657782,
    );

    let mut optical = base_pv_typed_config();
    optical.capacity_w = 5000.0;
    optical.arrays = Some(vec![
        array_spec(3000.0, 30.0, 180.0, None),
        PvArraySpec {
            bifacial: Some(PvBifacialConfig::None {}),
            ..array_spec(2000.0, 30.0, 180.0, None)
        },
    ]);
    optical.iam = Some(PvIamConfig::MartinRuiz { a_r: 0.16 });
    optical.bifacial = Some(PvBifacialConfig::OppositeSurface {
        bifaciality_factor: 0.8,
        rear_obstruction_factor: 0.9,
    });
    optical.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.1,
    });
    optical.soiling = Some(initial_soiling());
    optical.inverter_efficiency = None;
    optical.inverter_capacity_w = Some(5000.0);
    optical.inverter_model = Some(PvInverterModelConfig::Sandia {
        p_dc0_w: 5200.0,
        p_s0_w: 100.0,
        c0_per_w: -2e-6,
    });
    optical.export_limit_w = Some(2500.0);
    let front_sid = front_surface_id(&optical);
    let rear_sid = surface_id_for_orientation(150.0, 0.0, 5.0).unwrap();
    let env = env_with_surfaces(vec![sunny_front(front_sid), rear_surface(rear_sid)], 25.0);
    assert_established_step(
        "optical_part_load",
        optical,
        env,
        &[
            (tk::DC_POWER_KW, 4659979375456112830),
            (tk::AC_POWER_KW, 4657715973212602368),
            (tk::IRRADIANCE_W_M2, 4651050432774406827),
            (tk::CELL_TEMP_C, 4631637593885082519),
            (tk::SHADING_FACTOR, 4606281698874543309),
            (tk::IAM_FACTOR, 4607025431853340151),
            (tk::REAR_IRRADIANCE_W_M2, 4641070681990927294),
            (tk::SOILING_RATIO, 4606056518893174784),
            (tk::INVERTER_EFFICIENCY, 4604555564133011992),
            (tk::INVERTER_CLIPPING_KW, 0),
            (tk::CURTAILMENT_KW, 4650894552159869736),
        ],
        13881088010067378176,
    );

    let mut ground = base_pv_typed_config();
    ground.iam = Some(PvIamConfig::Tabulated {
        points: vec![(0.0, 1.0), (60.0, 0.9)],
    });
    ground.bifacial = Some(PvBifacialConfig::GroundViewFactor {
        bifaciality_factor: 0.75,
        ground_clearance_m: 1.0,
        module_length_m: 1.7,
        ground_albedo: None,
        rear_obstruction_factor: 0.9,
    });
    ground.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.05,
    });
    let sid = front_surface_id(&ground);
    let mut env = env_with_surfaces(vec![sunny_front(sid)], 25.0);
    env.weather.ghi_w_m2 = 900.0;
    env.weather.dni_w_m2 = 800.0;
    env.weather.dhi_w_m2 = 100.0;
    env.weather.ground_albedo = 0.2;
    assert_established_step(
        "ground_tabulated",
        ground,
        env,
        &[
            (tk::DC_POWER_KW, 4659853897622709299),
            (tk::AC_POWER_KW, 4659548478320749821),
            (tk::IRRADIANCE_W_M2, 4651067133774541372),
            (tk::CELL_TEMP_C, 4631585987020678003),
            (tk::SHADING_FACTOR, 4606732058837280358),
            (tk::IAM_FACTOR, 4606468789910073689),
            (tk::REAR_IRRADIANCE_W_M2, 4635528674564618821),
            (tk::SOILING_RATIO, 4607182418800017408),
            (tk::INVERTER_EFFICIENCY, 4606822130829827768),
            (tk::INVERTER_CLIPPING_KW, 0),
            (tk::CURTAILMENT_KW, 0),
        ],
        13882920515175525629,
    );
}

#[test]
fn dc_and_standalone_specs_produce_identical_harvest_output() {
    let mut pv = base_pv_typed_config();
    pv.capacity_w = 5000.0;
    pv.system_losses_fraction = Some(0.13);
    pv.arrays = Some(vec![
        array_spec(3000.0, 30.0, 180.0, None),
        array_spec(2000.0, 20.0, 90.0, None),
    ]);
    pv.shading = Some(PvShadingConfig::Fixed {
        annual_fraction: 0.1,
    });
    pv.iam = Some(PvIamConfig::Tabulated {
        points: vec![(0.0, 1.0), (60.0, 0.9)],
    });
    pv.bifacial = Some(PvBifacialConfig::GroundViewFactor {
        bifaciality_factor: 0.75,
        ground_clearance_m: 1.0,
        module_length_m: 1.7,
        ground_albedo: None,
        rear_obstruction_factor: 0.9,
    });
    pv.soiling = Some(initial_soiling());
    let dc = dc_config_from(&pv);
    let sid0 = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let sid1 = surface_id_for_orientation(20.0, 90.0, 5.0).unwrap();
    let mut env = env_with_surfaces(vec![sunny_front(sid0), sunny_front(sid1)], 25.0);
    env.weather.ghi_w_m2 = 900.0;
    env.weather.dni_w_m2 = 800.0;
    env.weather.dhi_w_m2 = 100.0;
    env.weather.ground_albedo = 0.2;

    let mut standalone =
        PvHarvestModel::new(pv.as_harvest_spec(), &env, &mut Vec::new(), "PV", 0.96).unwrap();
    let mut dc_only =
        PvHarvestModel::new(dc.as_harvest_spec(), &env, &mut Vec::new(), "PV", 0.96).unwrap();
    standalone.step(&env).unwrap();
    dc_only.step(&env).unwrap();

    assert_eq!(
        dc_only
            .per_array_dc_w()
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        standalone
            .per_array_dc_w()
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>()
    );
    let actual = dc_only.output();
    let expected = standalone.output();
    for (actual, expected) in [
        (actual.total_dc_power_w, expected.total_dc_power_w),
        (actual.mean_irradiance_w_m2, expected.mean_irradiance_w_m2),
        (actual.mean_cell_temp_c, expected.mean_cell_temp_c),
        (actual.mean_shading_factor, expected.mean_shading_factor),
        (actual.iam_factor, expected.iam_factor),
        (
            actual.mean_rear_irradiance_w_m2,
            expected.mean_rear_irradiance_w_m2,
        ),
        (actual.soiling_ratio, expected.soiling_ratio),
    ] {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
    assert_eq!(actual.lut_nn_fallback, expected.lut_nn_fallback);
}

#[test]
fn soiling_checkpoint_restore_preserves_the_next_harvest_bitwise() {
    let mut cfg = base_pv_typed_config();
    cfg.soiling = Some(super::super::soiling::SoilingConfig {
        soiling_loss_rate_per_s: 1e-6,
        ..initial_soiling()
    });
    let config =
        EquipmentConfig::from_typed("PV Soiling".to_string(), "PV".to_string(), cfg).unwrap();
    let sid = surface_id_for_orientation(30.0, 180.0, 5.0).unwrap();
    let env = env_with_surfaces(vec![sunny_front(sid)], 25.0);
    let mut original = PV::new(config.clone());
    original.init(&config, &env).unwrap();
    let mut original_ports = PortSlots::default();
    original
        .step(&env, Duration::from_secs(60), &mut original_ports)
        .unwrap();
    let checkpoint = original.save_state().unwrap();

    let mut restored = PV::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&checkpoint).unwrap();
    let mut restored_ports = PortSlots::default();
    original_ports.zero();
    original
        .step(&env, Duration::from_secs(60), &mut original_ports)
        .unwrap();
    restored
        .step(&env, Duration::from_secs(60), &mut restored_ports)
        .unwrap();

    for key in [tk::DC_POWER_KW, tk::AC_POWER_KW, tk::SOILING_RATIO] {
        assert_eq!(
            restored.telemetry().get(key).map(f64::to_bits),
            original.telemetry().get(key).map(f64::to_bits),
            "{key} must continue from the restored soiling state"
        );
    }
    assert_eq!(
        restored_ports.electrical.generation_power_w.to_bits(),
        original_ports.electrical.generation_power_w.to_bits()
    );
    assert_eq!(
        restored.save_state().unwrap(),
        original.save_state().unwrap()
    );
}
