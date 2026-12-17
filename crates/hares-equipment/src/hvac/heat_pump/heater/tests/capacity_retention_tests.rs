//! Behavioral tests for unified heating capacity retention (`<HeatingCapacity17F>`
//! and `<HeatingCapacityRetention>`) re-anchoring and fail-closed validation on
//! `HeatPumpHeaterCore` initialization.

use super::*;

// Regression: both HPXML retention forms re-anchor the capacity
// biquadratic through the shared 47 F-preserving pivot, so the H3
// evaluation matches the manufacturer ratio and the rated 47 F point is
// preserved exactly.
#[test]
fn ashp_heating_capacity_ratio_at_17f_reanchors_curve_preserving_47f() {
    // Build a config with capacity_ratio_at_17f = 0.6 and a capacity
    // biquadratic that evaluates to 0.5 at any condition.
    let mut cfg = heater_config_with(|typed| typed.capacity_ratio_at_17f = Some(0.6));
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[0.5,0,0,0,0,0],[1.0,0,0,0,0,0]]".into(),
    );

    let mut eq = ASHPHeater::new(cfg.clone());
    let env = env(18.0, 0.0, 0.003);
    eq.init(&cfg, &env).unwrap();

    let coeffs = &eq.core.hvac.config.biquadratic_coeffs;
    assert_eq!(coeffs.len(), 2, "single-speed => 2 coefficient entries");

    // The pivot anchors at C_old(70 F, 47 F) = 0.5 and slopes toward 0.6 at
    // 17 F: slope = (0.5 - 0.6) / (8.3333 - (-8.3333)) = -0.006, so
    // c0 = 0.5 - slope * 8.3333 = 0.55 and c3 = slope = -0.006.
    assert!(
        (coeffs[0][0] - 0.55).abs() < 1e-9,
        "capacity c0 must be re-anchored to 0.55; got {}",
        coeffs[0][0]
    );
    assert!(
        (coeffs[0][3] + 0.006).abs() < 1e-9,
        "capacity outdoor slope c3 must be -0.006; got {}",
        coeffs[0][3]
    );
    for j in [1, 2, 4, 5] {
        assert!(
            coeffs[0][j].abs() < 1e-12,
            "capacity coeff[{j}] must be zero after the pivot; got {}",
            coeffs[0][j]
        );
    }

    // EIR curve: must be unchanged [1.0,0,0,0,0,0]
    assert!(
        (coeffs[1][0] - 1.0).abs() < 1e-12,
        "EIR c0 must remain 1.0; got {}",
        coeffs[1][0]
    );
    for (j, &val) in coeffs[1].iter().enumerate().skip(1) {
        assert!(
            val.abs() < 1e-12,
            "EIR coeff[{j}] must remain zero; got {}",
            val
        );
    }

    // The re-anchored curve hits the declared ratio at AHRI H3.
    let (raw_h3, _) = eq.core.hvac.evaluate_biquadratic_with_flow(
        0,     // capacity curve index
        21.11, // AHRI H3 indoor dry-bulb
        crate::hvac::heat_pump::H3_OUTDOOR_TEMP_C,
        1.0,
    );
    assert!(
        (raw_h3 - 0.6).abs() < 1e-9,
        "H3 evaluation must match capacity_ratio_at_17f=0.6; got {raw_h3}"
    );

    // The rated 47 F capacity is preserved exactly: the pivot must not
    // drift the curve at the rated outdoor dry-bulb.
    let (raw_47f, _) = eq.core.hvac.evaluate_biquadratic_with_flow(
        0,
        21.11,
        crate::hvac::heat_pump::RATED_OUTDOOR_TEMP_C,
        1.0,
    );
    assert!(
        (raw_47f - 0.5).abs() < 1e-9,
        "47 F rated capacity must stay 0.5; got {raw_47f}"
    );
}

// The general `<HeatingCapacityRetention>` pair re-anchors the capacity
// curve through the same pivot as the 17 F ratio: it hits the declared
// fraction at the declared temperature and preserves the rated 47 F point.
#[test]
fn ashp_heating_capacity_retention_pair_reanchors_curve() {
    let mut cfg = heater_config_with(|typed| {
        typed.heating_capacity_retention_fraction = Some(0.5);
        typed.heating_capacity_retention_temp_c = Some(-15.0);
    });
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[1.0,0,0,0.02,0,0],[1.0,0,0,0,0,0]]".into(),
    );
    let mut eq = ASHPHeater::new(cfg.clone());
    let env = env(18.0, 0.0, 0.003);
    eq.init(&cfg, &env).unwrap();

    let (at_retention, _) =
        eq.core
            .hvac
            .evaluate_biquadratic_with_flow(0, 21.111_111_111_111_11, -15.0, 1.0);
    assert!(
        (at_retention - 0.5).abs() < 1e-9,
        "retention pair must hit 0.5 at -15 C; got {at_retention}"
    );
    let (at_47f, _) = eq.core.hvac.evaluate_biquadratic_with_flow(
        0,
        21.111_111_111_111_11,
        crate::hvac::heat_pump::RATED_OUTDOOR_TEMP_C,
        1.0,
    );
    let original_at_47f = 1.0 + 0.02 * crate::hvac::heat_pump::RATED_OUTDOOR_TEMP_C;
    assert!(
        (at_47f - original_at_47f).abs() < 1e-9,
        "47 F rated capacity must stay {original_at_47f}; got {at_47f}"
    );
}

#[test]
fn ashp_init_rejects_retention_outside_the_curve_evaluation_domain() {
    let cfg = heater_config_with(|typed| {
        typed.capacity_ratio_at_17f = Some(0.6);
        typed.common.biquadratic_x2_max = Some(0.0);
    });
    let mut eq = ASHPHeater::new(cfg.clone());
    let err = eq
        .init(&cfg, &env(18.0, 0.0, 0.003))
        .expect_err("a 47 F anchor outside the curve bounds must fail closed");
    assert!(
        err.to_string().contains("biquadratic_x2"),
        "the error must name the incompatible bounds, got: {err}"
    );
}

#[test]
fn ashp_init_rejects_retention_without_a_positive_rated_curve() {
    let mut cfg = heater_config_with(|typed| typed.capacity_ratio_at_17f = Some(0.6));
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        "[[0.0,0,0,0,0,0],[1.0,0,0,0,0,0]]".into(),
    );
    let mut eq = ASHPHeater::new(cfg.clone());
    let err = eq
        .init(&cfg, &env(18.0, 0.0, 0.003))
        .expect_err("retention cannot be applied to a zero rated curve");
    assert!(
        err.to_string().contains("rated curve ratio"),
        "the error must identify the missing rated anchor, got: {err}"
    );
}

/// A config declaring both retention forms, a lone fraction or
/// temperature, or an out-of-domain value fails closed at the typed-config
/// boundary rather than silently choosing an anchor.
#[test]
fn heat_pump_init_rejects_invalid_retention_configs() {
    type Mutator = fn(&mut HeatPumpHeaterConfig);
    let invalid: [(&str, Mutator); 6] = [
        ("conflict with 17 F", |typed| {
            typed.capacity_ratio_at_17f = Some(0.6);
            typed.heating_capacity_retention_fraction = Some(0.5);
            typed.heating_capacity_retention_temp_c = Some(-15.0);
        }),
        ("lone fraction", |typed| {
            typed.heating_capacity_retention_fraction = Some(0.5);
        }),
        ("lone temperature", |typed| {
            typed.heating_capacity_retention_temp_c = Some(-15.0);
        }),
        ("fraction below domain", |typed| {
            typed.heating_capacity_retention_fraction = Some(0.0);
            typed.heating_capacity_retention_temp_c = Some(-15.0);
        }),
        ("fraction above domain", |typed| {
            typed.heating_capacity_retention_fraction = Some(1.6);
            typed.heating_capacity_retention_temp_c = Some(-15.0);
        }),
        ("temperature above the pivot", |typed| {
            typed.heating_capacity_retention_fraction = Some(0.5);
            typed.heating_capacity_retention_temp_c = Some(8.0);
        }),
    ];
    for (label, mutate) in invalid {
        let cfg = heater_config_with(mutate);
        let mut eq = ASHPHeater::new(cfg.clone());
        let env = env(18.0, 0.0, 0.003);
        let err = eq
            .init(&cfg, &env)
            .expect_err(&format!("{label} must fail closed"));
        let msg = err.to_string();
        assert!(
            msg.contains("retention") || msg.contains("retention_fraction"),
            "{label}: error must name the retention field, got: {msg}"
        );
    }
}

/// A ground- or water-source heat pump's capacity follows its source loop,
/// not outdoor air, so BOTH `<HeatingCapacityRetention>` and legacy
/// `capacity_ratio_at_17f` fail closed at init.
#[test]
fn gshp_rejects_outdoor_air_retention() {
    for (label, cfg) in outdoor_retention_source_configs("GSHP Heater") {
        let mut eq = GshpHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0, 0.0, 0.003))
            .expect_err(&format!("{label} must be refused on a GSHP"));
        assert!(
            err.to_string().contains("not applicable"),
            "unexpected GSHP error for {label}: {err}"
        );
    }
}

#[test]
fn wshp_rejects_outdoor_air_retention() {
    for (label, cfg) in outdoor_retention_source_configs("WSHP Heater") {
        let mut eq = WshpHeater::new(cfg.clone());
        let err = eq
            .init(&cfg, &env(18.0, 0.0, 0.003))
            .expect_err(&format!("{label} must be refused on a WSHP"));
        assert!(
            err.to_string().contains("not applicable"),
            "unexpected WSHP error for {label}: {err}"
        );
    }
}

fn outdoor_retention_source_configs(class: &str) -> [(&'static str, EquipmentConfig); 2] {
    let mut pair = heater_typed_config();
    pair.heating_capacity_retention_fraction = Some(0.5);
    pair.heating_capacity_retention_temp_c = Some(-15.0);

    let mut legacy_17f = heater_typed_config();
    legacy_17f.capacity_ratio_at_17f = Some(0.6);

    [
        (
            "retention pair",
            EquipmentConfig::from_typed("hp".to_string(), class.to_string(), pair).unwrap(),
        ),
        (
            "capacity_ratio_at_17f",
            EquipmentConfig::from_typed("hp".to_string(), class.to_string(), legacy_17f).unwrap(),
        ),
    ]
}

/// The mini-split init path runs the same re-anchor: a four-stage fallback
/// ladder re-anchored to a retention point keeps its strictly ascending
/// curve-corrected capacities at every outdoor temperature.
#[test]
fn minisplit_init_reanchors_the_four_stage_ladder_in_order() {
    let mut typed = mshp_typed_config(10_000.0);
    typed.heating_capacity_retention_fraction = Some(0.425);
    typed.heating_capacity_retention_temp_c = Some(-15.0);
    let cfg = EquipmentConfig::from_typed("mshp".to_string(), "MSHP Heater".to_string(), typed)
        .expect("typed config");
    let mut eq = MinisplitHeater::new(cfg.clone());
    let env = env(18.0, 0.0, 0.003);
    eq.init(&cfg, &env)
        .expect("a mini-split with a retention anchor inits");

    assert_eq!(
        eq.core.hvac.config.heating_capacities_w.len(),
        4,
        "a mini-split with no stage table expands to the four-stage fallback ladder"
    );
    for t_outdoor_c in [-50.0, -30.0, -15.0, -8.33, 0.0, 7.0] {
        let (corrected, n) = eq
            .core
            .hvac
            .curve_corrected_ladder(true, 21.111, t_outdoor_c, 1.0);
        let max = corrected[n - 1];
        if max <= 0.0 {
            continue;
        }
        let fractions: Vec<f64> = corrected[..n].iter().map(|c| c / max).collect();
        assert!(
            fractions.windows(2).all(|w| w[1] > w[0]),
            "t_outdoor={t_outdoor_c}: the re-anchored MSHP ladder must stay \
             strictly ascending, got {fractions:?}"
        );
    }
}

/// The shipped 4-stage ASHP variable-speed curves differ per stage, so
/// the production init path must re-anchor the ladder as a whole: a low
/// H3 ratio at off-rated entering air must not let a higher stage fall
/// past a lower one. The config supplies no curves, so the four distinct
/// curves come from the production default substitution.
#[test]
fn ashp_init_reanchors_the_four_stage_ladder_in_order() {
    let mut typed = heater_typed_config();
    typed.capacity_ratio_at_17f = Some(0.2628);
    typed.common.number_of_speeds = 4;
    typed.common.stage_heating_capacities_w = Some(vec![3_300.0, 5_600.0, 10_000.0, 11_700.0]);
    typed.common.stage_heating_eirs = Some(vec![0.33; 4]);
    let cfg =
        EquipmentConfig::from_typed("HP Heater".to_string(), "ASHP Heater".to_string(), typed)
            .expect("typed config");
    let mut eq = ASHPHeater::new(cfg.clone());
    let env = env(18.0, 0.0, 0.003);
    eq.init(&cfg, &env).expect("a four-stage ASHP inits");

    assert_eq!(eq.core.hvac.config.heating_capacities_w.len(), 4);
    let capacity_curves: Vec<[f64; 6]> = eq
        .core
        .hvac
        .config
        .biquadratic_coeffs
        .iter()
        .step_by(2)
        .copied()
        .collect();
    assert!(
        capacity_curves.windows(2).any(|pair| pair[0] != pair[1]),
        "the four-stage ASHP default must carry distinct per-stage capacity curves, \
         otherwise the ordering assertion is vacuous"
    );
    for t_indoor_c in [15.0, 21.111, 24.0] {
        for t_outdoor_c in [-50.0, -30.0, -15.0, -8.33, 0.0, 7.0] {
            let (corrected, n) =
                eq.core
                    .hvac
                    .curve_corrected_ladder(true, t_indoor_c, t_outdoor_c, 1.0);
            let max = corrected[n - 1];
            if max <= 0.0 {
                continue;
            }
            let fractions: Vec<f64> = corrected[..n].iter().map(|c| c / max).collect();
            assert!(
                fractions.windows(2).all(|w| w[1] > w[0]),
                "t_i={t_indoor_c} t_o={t_outdoor_c}: the re-anchored ASHP ladder must \
                 stay strictly ascending, got {fractions:?}"
            );
        }
    }
}
