//! Behavioural tests for the ISO 13370:2017 ground kernels and the
//! ASHRAE 90.1-2022 Table A6.3.1-1 F-factor API.
//!
//! External numerical anchors are taken verbatim from ISO/TR 52019-2:2017,
//! Annex F ("ISO 13370: Worked examples", carried from ISO 13370:2007, Annex K),
//! covering the clause 9.3.2 transmittance branches, buried basement floors,
//! Annex D vertical and horizontal edge-insulation corrections and selection
//! rule, and Annex C periodic conductance. Additional regression pins below
//! lock the exact double-precision values of the kernel on representative
//! residential geometries.
//!
//! The below-grade foundation wall suite pins the clause 7.3.3 steady-state
//! transmittance and the Annex H whole-basement group periodic coupling to
//! shallow, deep, and R-10 formula regression pins, and proves the
//! `min(d_t, d_w)` branch, group conservation, and fail-closed input handling.
//!
//! The ASHRAE 90.1 reference values are the tabulated `Btu/(h*ft*F)` factors
//! converted to SI, checked against every populated row.

use hares_physics::ground::{
    DEFAULT_SOIL_CONDUCTIVITY_W_M_K, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    FoundationWallGroundError, FoundationWallGroundSpec, FoundationWallGroupInput,
    SlabEdgeInsulation, SlabF2Error, SlabGroundError, SlabGroundInput, SlabHeating,
    SlabInsulationConfiguration, f2_ashrae_90_1, iso13370_foundation_wall_group_periodic,
    iso13370_foundation_wall_steady_state, iso13370_slab_ground,
};

/// One `Btu/(h*ft*F)` in W/(m*K).
const BTU_PER_H_FT_F_TO_W_PER_M_K: f64 = 1.730734666;
/// One `h*ft^2*F/Btu` in m^2*K/W.
const R_IP_TO_SI_M2_K_W: f64 = 0.17611018368;
/// One inch in metres.
const INCH_M: f64 = 0.0254;

#[track_caller]
fn assert_close(actual: f64, expected: f64, tol: f64) {
    assert!(
        (actual - expected).abs() <= tol,
        "actual={actual}, expected={expected}, tol={tol}, delta={}",
        (actual - expected).abs()
    );
}

/// Convert a tabulated IP R-value to SI.
fn r_si(r_ip: f64) -> f64 {
    r_ip * R_IP_TO_SI_M2_K_W
}

/// Convert a tabulated IP F-factor to SI.
fn f_si(f_ip: f64) -> f64 {
    f_ip * BTU_PER_H_FT_F_TO_W_PER_M_K
}

/// A single-field input mutation for table-driven validation cases.
type InputMutation = fn(&mut SlabGroundInput);

/// A validated baseline slab input; tests override the fields they exercise.
fn base_input() -> SlabGroundInput {
    SlabGroundInput {
        area_m2: 140.0,
        exposed_perimeter_m: 50.0,
        burial_depth_m: 0.0,
        soil_conductivity_w_m_k: DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        wall_thickness_m: 0.30,
        slab_thickness_m: 0.1016,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    }
}

// ---------------------------------------------------------------------------
// ISO/TR 52019-2:2017 Annex F (ISO 13370:2007 Annex K) published worked examples
// ---------------------------------------------------------------------------

/// External numerical anchors taken verbatim from ISO/TR 52019-2:2017, Annex F
/// ("ISO 13370: Worked examples", identical to ISO 13370:2007, Annex K).
///
/// Exercises both clause 9.3.2 transmittance branches (`x < B'` and `x >= B'`),
/// buried basement floors (`z > 0`), Annex D vertical and horizontal edge
/// insulation plus the greater-reduction selection rule, and Annex C external
/// periodic conductance `H_pe`.
#[test]
fn matches_iso_tr_52019_2_annex_f_worked_examples() {
    // Example 1 (F.1.2): uninsulated rectangular terrace floor on clay.
    // A = 7 m * 30 m = 210 m^2, P = 74 m (B' = 5.676 m), w = 0.3 m,
    // lambda = 1.5 W/(m*K), R_f = 0 (dense concrete neglected per standard).
    // Published: d_t = 0.615 m (< B'), U_g = 0.553 W/(m^2*K).
    let f1_2 = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 210.0,
        exposed_perimeter_m: 74.0,
        burial_depth_m: 0.0,
        soil_conductivity_w_m_k: 1.5,
        soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        wall_thickness_m: 0.3,
        slab_thickness_m: 0.0,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    })
    .expect("F.1.2 input is valid");
    assert_close(f1_2.u_eff_w_m2_k, 0.553, 5e-4);

    // Example 2 (F.2.1): L-shaped building on sand/gravel (category 2).
    // A = (10 * 6) + (3 * 4) = 72 m^2, P = 10 + 6 + 6 + 3 + 4 + 9 = 38 m
    // (B' = 72/19 = 3.789 m), w = 0.3 m, lambda = 2.0 W/(m*K), slab resistance
    // neglected.
    let f2_base = SlabGroundInput {
        area_m2: 72.0,
        exposed_perimeter_m: 38.0,
        burial_depth_m: 0.0,
        soil_conductivity_w_m_k: 2.0,
        soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        wall_thickness_m: 0.3,
        slab_thickness_m: 0.0,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    };

    // F.2.2: uninsulated floor (d_t = 0.72 m < B'). Published: U_g = 0.91 W/(m^2*K).
    let f2_2 = iso13370_slab_ground(&f2_base).expect("F.2.2 input is valid");
    assert_close(f2_2.u_eff_w_m2_k, 0.91, 5e-3);

    // F.2.4: 25 mm all-over insulation at lambda = 0.04 W/(m*K) -> R_f = 0.625 m^2*K/W
    // (d_t = 1.97 m < B'). Published: U_g = 0.56 W/(m^2*K).
    let f2_4 = iso13370_slab_ground(&SlabGroundInput {
        whole_slab_insulation_r_m2_k_w: 0.025 / 0.04,
        ..f2_base
    })
    .expect("F.2.4 input is valid");
    assert_close(f2_4.u_eff_w_m2_k, 0.56, 5e-3);

    // F.2.5: 100 mm all-over insulation at lambda = 0.04 W/(m*K) -> R_f = 2.5 m^2*K/W
    // (d_t = 5.72 m >= B', upper branch). Published: U_g = 0.27 W/(m^2*K).
    let f2_5_input = SlabGroundInput {
        whole_slab_insulation_r_m2_k_w: 0.1 / 0.04,
        ..f2_base
    };
    let f2_5 = iso13370_slab_ground(&f2_5_input).expect("F.2.5 input is valid");
    assert_close(f2_5.u_eff_w_m2_k, 0.27, 5e-3);

    // F.2.6 (Annex D edge insulation on F.2.5): vertical edge insulation
    // D = 0.5 m deep and horizontal ground insulation D = 0.6 m wide, both
    // 75 mm thick at lambda = 0.05 W/(m*K) (R_n = 1.5 m^2*K/W).
    // Published:
    //   vertical psi_g,e = -0.033 W/(m*K)
    //   horizontal psi_g,e = -0.021 W/(m*K)
    //   combined selects vertical (larger reduction) -> U_g = 0.25 W/(m^2*K).
    // Note: HARES approximates d_n from R_n using fixed 0.029 W/(m*K) foam
    // conductivity (0.0435 m vs 0.075 m), shifting d' by 0.0315 m on d_t = 5.72 m;
    // both psi values and the combined U_g still match all published digits.
    let f2_6_vert = iso13370_slab_ground(&SlabGroundInput {
        vertical_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.5,
            r_m2_k_w: 1.5,
        }),
        ..f2_5_input
    })
    .expect("F.2.6 vertical input is valid");
    let psi_vert = (f2_6_vert.h_ss_w_per_k - f2_5.h_ss_w_per_k) / f2_5_input.exposed_perimeter_m;
    assert_close(psi_vert, -0.033, 5e-4);

    let f2_6_horiz = iso13370_slab_ground(&SlabGroundInput {
        horizontal_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.6,
            r_m2_k_w: 1.5,
        }),
        ..f2_5_input
    })
    .expect("F.2.6 horizontal input is valid");
    let psi_horiz = (f2_6_horiz.h_ss_w_per_k - f2_5.h_ss_w_per_k) / f2_5_input.exposed_perimeter_m;
    assert_close(psi_horiz, -0.021, 5e-4);

    let f2_6_combined = iso13370_slab_ground(&SlabGroundInput {
        vertical_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.5,
            r_m2_k_w: 1.5,
        }),
        horizontal_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.6,
            r_m2_k_w: 1.5,
        }),
        ..f2_5_input
    })
    .expect("F.2.6 combined input is valid");
    assert_eq!(
        f2_6_combined, f2_6_vert,
        "F.2.6 must select vertical edge insulation over horizontal"
    );
    assert_close(f2_6_combined.u_eff_w_m2_k, 0.25, 5e-3);

    // Example 4 (F.4): heated basement floor, A = 75 m^2, P = 35 m
    // (B' = 4.286 m), z = 2.5 m, w = 0.3 m, lambda = 2.0 W/(m*K), R_f = 0.
    // Published: d_t = 0.72 m, U_bf = 0.533 W/(m^2*K).
    let f4 = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 75.0,
        exposed_perimeter_m: 35.0,
        burial_depth_m: 2.5,
        soil_conductivity_w_m_k: 2.0,
        soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        wall_thickness_m: 0.3,
        slab_thickness_m: 0.0,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        whole_slab_insulation_r_m2_k_w: 0.0,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    })
    .expect("F.4 input is valid");
    assert_close(f4.u_eff_w_m2_k, 0.533, 1e-3);

    // Example 5 (F.5): monthly periodic external heat transfer coefficient H_pe
    // for house 1 of Example 1 with all-over insulation R_f = 1.25 m^2*K/W on
    // clay soil (lambda = 1.5 W/(m*K), Table E.1 periodic penetration depth
    // delta = 2.2 m -> alpha = pi * delta^2 / 365 m^2/day).
    // A = 42 m^2, P = 19 m (B' = 4.421 m), w = 0.3 m, d_t = 2.49 m.
    // Published: U_0 = 0.345 W/(m^2*K), H_g = 14.49 W/K, H_pe = 6.68 W/K.
    let alpha_for_delta_2_2 = std::f64::consts::PI * 2.2 * 2.2 / 365.0;
    let f5 = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 42.0,
        exposed_perimeter_m: 19.0,
        burial_depth_m: 0.0,
        soil_conductivity_w_m_k: 1.5,
        soil_diffusivity_m2_per_day: alpha_for_delta_2_2,
        wall_thickness_m: 0.3,
        slab_thickness_m: 0.0,
        carpet_fraction: 0.0,
        carpet_r_m2_k_w: 0.0,
        whole_slab_insulation_r_m2_k_w: 1.25,
        vertical_edge_insulation: None,
        horizontal_edge_insulation: None,
    })
    .expect("F.5 input is valid");
    assert_close(f5.u_eff_w_m2_k, 0.345, 5e-4);
    assert_close(f5.h_ss_w_per_k, 14.49, 1e-2);
    assert_close(f5.h_pe_w_per_k, 6.68, 1e-2);
}

// ---------------------------------------------------------------------------
// ISO 13370:2017 slab ground kernel
// ---------------------------------------------------------------------------

#[test]
fn slab_on_grade_matches_iso13370_reference() {
    // 140 m^2 slab, 50 m exposed perimeter, no burial, no insulation.
    let thermal = iso13370_slab_ground(&base_input()).expect("valid slab input");

    assert_close(thermal.u_eff_w_m2_k, 0.590_680_765_970_257_5, 1e-12);
    assert_close(thermal.h_ss_w_per_k, 82.695_307_235_836_05, 1e-9);
    assert_close(thermal.h_pe_w_per_k, 44.567_210_743_197_16, 1e-9);
    assert_close(thermal.r_fictitious_m2_k_w, 1.445_562_642_162_714, 1e-12);
    assert_close(thermal.r_total_m2_k_w, 1.692_961_846_078_382_2, 1e-12);
    assert_close(
        thermal.effective_ground_depth_m,
        1.489_911_682_182_629,
        1e-12,
    );
    assert_close(thermal.r_floor_m2_k_w, 0.077_399_203_915_668_39, 1e-12);
    assert_close(thermal.d_t_m, 0.797_411_765_197_650_2, 1e-12);
}

#[test]
fn deep_basement_slab_matches_iso13370_reference() {
    // 79 m^2 basement slab buried 2.13 m (7 ft).
    let input = SlabGroundInput {
        area_m2: 79.0,
        exposed_perimeter_m: 36.0,
        burial_depth_m: 2.13,
        ..base_input()
    };
    let thermal = iso13370_slab_ground(&input).expect("valid basement slab input");

    assert_close(thermal.u_eff_w_m2_k, 0.470_795_580_121_243_45, 1e-12);
    assert_close(thermal.h_ss_w_per_k, 37.192_850_829_578_234, 1e-9);
    assert_close(thermal.h_pe_w_per_k, 13.260_069_153_734_32, 1e-9);
    assert_close(thermal.r_fictitious_m2_k_w, 1.876_664_916_954_946_3, 1e-12);
    assert_close(
        thermal.effective_ground_depth_m,
        2.485_801_883_467_974,
        1e-12,
    );
}

#[test]
fn dirt_crawlspace_floor_has_no_concrete_resistance() {
    // A dirt crawlspace floor is modelled with slab_thickness_m = 0, so the
    // concrete term drops out and the floor build-up resistance is zero.
    let input = SlabGroundInput {
        area_m2: 79.0,
        exposed_perimeter_m: 36.0,
        burial_depth_m: 0.9,
        slab_thickness_m: 0.0,
        ..base_input()
    };
    let thermal = iso13370_slab_ground(&input).expect("valid dirt floor input");

    assert_eq!(thermal.r_floor_m2_k_w, 0.0);
    assert_close(thermal.u_eff_w_m2_k, 0.602_557_642_533_800_2, 1e-12);
    assert_close(
        thermal.effective_ground_depth_m,
        1.617_586_384_554_236_4,
        1e-12,
    );
}

#[test]
fn vertical_edge_insulation_matches_iso13370_annex_d_reference() {
    let input = SlabGroundInput {
        vertical_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.6096,
            r_m2_k_w: r_si(5.0),
        }),
        ..base_input()
    };
    let thermal = iso13370_slab_ground(&input).expect("valid vertical edge input");

    assert_close(thermal.u_eff_w_m2_k, 0.491_938_786_186_106_2, 1e-12);
    assert_close(thermal.h_pe_w_per_k, 35.997_440_802_789_87, 1e-9);
    assert_close(
        thermal.effective_ground_depth_m,
        1.563_734_602_715_545_9,
        1e-12,
    );
}

#[test]
fn horizontal_edge_insulation_matches_iso13370_annex_d_reference() {
    let input = SlabGroundInput {
        horizontal_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.3048,
            r_m2_k_w: r_si(5.0),
        }),
        ..base_input()
    };
    let thermal = iso13370_slab_ground(&input).expect("valid horizontal edge input");

    assert_close(thermal.u_eff_w_m2_k, 0.551_517_758_929_214_7, 1e-12);
    assert_close(thermal.h_pe_w_per_k, 42.002_960_677_876_32, 1e-9);
    assert_close(
        thermal.effective_ground_depth_m,
        1.467_392_096_211_913_8,
        1e-12,
    );
}

#[test]
fn combined_edge_insulation_takes_the_larger_reduction() {
    // 24 in. vertical insulation reduces the steady-state conductance more
    // than 12 in. horizontal, so the combined case matches the vertical case.
    let vertical = SlabGroundInput {
        vertical_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.6096,
            r_m2_k_w: r_si(5.0),
        }),
        ..base_input()
    };
    let combined = SlabGroundInput {
        horizontal_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 0.3048,
            r_m2_k_w: r_si(5.0),
        }),
        ..vertical
    };
    let vertical_thermal = iso13370_slab_ground(&vertical).unwrap();
    let combined_thermal = iso13370_slab_ground(&combined).unwrap();
    assert_eq!(combined_thermal, vertical_thermal);

    // A 48 in. horizontal R-10 layer reduces conductance more than the 24 in.
    // vertical R-5 layer, so the same selection rule must choose horizontal.
    let horizontal = SlabGroundInput {
        horizontal_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 48.0 * INCH_M,
            r_m2_k_w: r_si(10.0),
        }),
        ..base_input()
    };
    let combined = SlabGroundInput {
        vertical_edge_insulation: vertical.vertical_edge_insulation,
        ..horizontal
    };
    let horizontal_thermal = iso13370_slab_ground(&horizontal).unwrap();
    let combined_thermal = iso13370_slab_ground(&combined).unwrap();
    assert!(horizontal_thermal.h_ss_w_per_k < vertical_thermal.h_ss_w_per_k);
    assert_eq!(combined_thermal, horizontal_thermal);
}

#[test]
fn whole_slab_insulation_monotonically_reduces_conductance() {
    let uninsulated = iso13370_slab_ground(&base_input()).unwrap();
    let insulated = iso13370_slab_ground(&SlabGroundInput {
        whole_slab_insulation_r_m2_k_w: r_si(10.0),
        ..base_input()
    })
    .unwrap();

    assert!(
        insulated.u_eff_w_m2_k < uninsulated.u_eff_w_m2_k,
        "whole-slab insulation must reduce transmittance: {} vs {}",
        insulated.u_eff_w_m2_k,
        uninsulated.u_eff_w_m2_k
    );
    assert_close(insulated.u_eff_w_m2_k, 0.277_439_605_913_223_3, 1e-12);
    assert_close(
        insulated.effective_ground_depth_m,
        2.201_696_238_695_05,
        1e-12,
    );

    let mut previous = uninsulated;
    for r_ip in [2.5, 5.0, 10.0, 20.0] {
        let current = iso13370_slab_ground(&SlabGroundInput {
            whole_slab_insulation_r_m2_k_w: r_si(r_ip),
            ..base_input()
        })
        .unwrap();
        assert!(
            current.h_ss_w_per_k < previous.h_ss_w_per_k,
            "R-{r_ip} whole-slab insulation did not reduce steady-state conductance"
        );
        assert!(
            current.h_pe_w_per_k < previous.h_pe_w_per_k,
            "R-{r_ip} whole-slab insulation did not reduce periodic conductance"
        );
        previous = current;
    }
}

#[test]
fn carpet_reduces_conductance() {
    let bare = iso13370_slab_ground(&base_input()).unwrap();
    let carpeted = iso13370_slab_ground(&SlabGroundInput {
        carpet_fraction: 0.8,
        carpet_r_m2_k_w: 0.352_220_367_4,
        ..base_input()
    })
    .unwrap();

    assert!(
        carpeted.u_eff_w_m2_k < bare.u_eff_w_m2_k,
        "carpet must reduce transmittance"
    );
    assert_close(carpeted.u_eff_w_m2_k, 0.492_718_677_863_600_9, 1e-12);
}

#[test]
fn deep_narrow_slab_matches_iso13370_upper_branch() {
    // 20 m^2 slab, 20 m exposed perimeter, buried 3 m: x = 2.30 m exceeds
    // b_prime = 2.0 m, so the upper transmittance branch applies.
    let input = SlabGroundInput {
        area_m2: 20.0,
        exposed_perimeter_m: 20.0,
        burial_depth_m: 3.0,
        ..base_input()
    };
    let thermal = iso13370_slab_ground(&input).expect("valid deep narrow slab input");

    assert_close(thermal.u_eff_w_m2_k, 0.538_932_654_091_923_8, 1e-12);
    assert_close(thermal.h_ss_w_per_k, 10.778_653_081_838_476, 1e-9);
    assert_close(thermal.h_pe_w_per_k, 5.134_628_423_724_463, 1e-9);
    assert_close(
        thermal.effective_ground_depth_m,
        1.787_322_289_153_715,
        1e-12,
    );
}

#[test]
fn slab_transmittance_is_continuous_across_b_prime() {
    // 100 m^2 / 40 m gives b_prime = 5.0 m. The wall thicknesses below place
    // x just below and just above that threshold.
    let below = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 100.0,
        exposed_perimeter_m: 40.0,
        wall_thickness_m: 4.636_544_7,
        slab_thickness_m: 0.0,
        ..base_input()
    })
    .unwrap();
    let above = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 100.0,
        exposed_perimeter_m: 40.0,
        wall_thickness_m: 4.636_546_7,
        slab_thickness_m: 0.0,
        ..base_input()
    })
    .unwrap();

    let relative = (below.u_eff_w_m2_k - above.u_eff_w_m2_k).abs() / above.u_eff_w_m2_k;
    assert!(
        relative < 2.0e-4,
        "transmittance jumps {relative} across b_prime"
    );
}

#[test]
fn effective_ground_depth_increases_with_burial_depth() {
    let grade = iso13370_slab_ground(&base_input()).unwrap();
    let basement = iso13370_slab_ground(&SlabGroundInput {
        burial_depth_m: 2.13,
        ..base_input()
    })
    .unwrap();

    assert!(
        grade.effective_ground_depth_m > 0.0,
        "equivalent depth must be positive"
    );
    assert!(
        basement.effective_ground_depth_m > grade.effective_ground_depth_m,
        "a deeper slab must map to a deeper equivalent ground depth"
    );
}

#[test]
fn derived_resistances_are_self_consistent() {
    let thermal = iso13370_slab_ground(&base_input()).unwrap();
    assert_close(thermal.h_ss_w_per_k, 140.0 * thermal.u_eff_w_m2_k, 1e-9);
    assert_close(thermal.r_total_m2_k_w, 1.0 / thermal.u_eff_w_m2_k, 1e-12);
    assert_close(
        thermal.r_total_m2_k_w,
        thermal.r_fictitious_m2_k_w + thermal.r_floor_m2_k_w + 0.17,
        1e-9,
    );
}

#[test]
fn every_non_finite_input_is_rejected_with_its_field_name() {
    let cases: [(&str, InputMutation); 14] = [
        ("area_m2", |input| input.area_m2 = f64::NAN),
        ("exposed_perimeter_m", |input| {
            input.exposed_perimeter_m = f64::NAN
        }),
        ("burial_depth_m", |input| input.burial_depth_m = f64::NAN),
        ("soil_conductivity_w_m_k", |input| {
            input.soil_conductivity_w_m_k = f64::INFINITY
        }),
        ("soil_diffusivity_m2_per_day", |input| {
            input.soil_diffusivity_m2_per_day = f64::NAN
        }),
        ("wall_thickness_m", |input| {
            input.wall_thickness_m = f64::NAN
        }),
        ("slab_thickness_m", |input| {
            input.slab_thickness_m = f64::NAN
        }),
        ("carpet_fraction", |input| input.carpet_fraction = f64::NAN),
        ("carpet_r_m2_k_w", |input| input.carpet_r_m2_k_w = f64::NAN),
        ("whole_slab_insulation_r_m2_k_w", |input| {
            input.whole_slab_insulation_r_m2_k_w = f64::NAN
        }),
        ("vertical_edge_insulation.extent_m", |input| {
            input.vertical_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: f64::NAN,
                r_m2_k_w: r_si(5.0),
            })
        }),
        ("vertical_edge_insulation.r_m2_k_w", |input| {
            input.vertical_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.6096,
                r_m2_k_w: f64::NAN,
            })
        }),
        ("horizontal_edge_insulation.extent_m", |input| {
            input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: f64::NAN,
                r_m2_k_w: r_si(5.0),
            })
        }),
        ("horizontal_edge_insulation.r_m2_k_w", |input| {
            input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.3048,
                r_m2_k_w: f64::NAN,
            })
        }),
    ];
    for (field, invalidate) in cases {
        let mut input = base_input();
        invalidate(&mut input);
        match iso13370_slab_ground(&input) {
            Err(SlabGroundError::NonFinite { field: got, .. }) => assert_eq!(got, field),
            other => panic!("{field}: expected NonFinite, got {other:?}"),
        }
    }
}

#[test]
fn every_non_positive_and_negative_input_is_rejected_with_its_field_name() {
    let cases: [(&str, InputMutation); 14] = [
        ("area_m2", |input| input.area_m2 = 0.0),
        ("area_m2", |input| input.area_m2 = -0.01),
        ("exposed_perimeter_m", |input| {
            input.exposed_perimeter_m = 0.0
        }),
        ("burial_depth_m", |input| input.burial_depth_m = -0.01),
        ("soil_conductivity_w_m_k", |input| {
            input.soil_conductivity_w_m_k = 0.0
        }),
        ("soil_diffusivity_m2_per_day", |input| {
            input.soil_diffusivity_m2_per_day = 0.0
        }),
        ("wall_thickness_m", |input| input.wall_thickness_m = 0.0),
        ("slab_thickness_m", |input| input.slab_thickness_m = -0.01),
        ("carpet_r_m2_k_w", |input| input.carpet_r_m2_k_w = -0.01),
        ("whole_slab_insulation_r_m2_k_w", |input| {
            input.whole_slab_insulation_r_m2_k_w = -0.01
        }),
        ("vertical_edge_insulation.extent_m", |input| {
            input.vertical_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.0,
                r_m2_k_w: r_si(5.0),
            })
        }),
        ("vertical_edge_insulation.r_m2_k_w", |input| {
            input.vertical_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.6096,
                r_m2_k_w: -0.01,
            })
        }),
        ("horizontal_edge_insulation.extent_m", |input| {
            input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.0,
                r_m2_k_w: r_si(5.0),
            })
        }),
        ("horizontal_edge_insulation.r_m2_k_w", |input| {
            input.horizontal_edge_insulation = Some(SlabEdgeInsulation {
                extent_m: 0.3048,
                r_m2_k_w: -0.01,
            })
        }),
    ];
    for (field, invalidate) in cases {
        let mut input = base_input();
        invalidate(&mut input);
        let err = iso13370_slab_ground(&input).expect_err(field);
        let named = match err {
            SlabGroundError::NotPositive { field: got, .. }
            | SlabGroundError::Negative { field: got, .. } => got,
            other => panic!("{field}: unexpected error {other:?}"),
        };
        assert_eq!(named, field);
    }
}

#[test]
fn out_of_range_carpet_fraction_is_rejected() {
    for carpet_fraction in [-0.01, 1.01] {
        let input = SlabGroundInput {
            carpet_fraction,
            ..base_input()
        };
        match iso13370_slab_ground(&input) {
            Err(SlabGroundError::OutOfRange {
                field, min, max, ..
            }) => {
                assert_eq!(field, "carpet_fraction");
                assert_eq!((min, max), (0.0, 1.0));
            }
            other => panic!("expected OutOfRange, got {other:?}"),
        }
    }
}

#[test]
fn small_slab_periodic_conductance_exceeding_steady_state_is_rejected() {
    // A 1 m^2 slab has enough perimeter relative to area that the reduced
    // annual-harmonic conductance exceeds the steady-state conductance.
    let input = SlabGroundInput {
        area_m2: 1.0,
        exposed_perimeter_m: 4.0,
        slab_thickness_m: 0.0,
        ..base_input()
    };
    match iso13370_slab_ground(&input) {
        Err(SlabGroundError::PeriodicExceedsSteadyState { .. }) => {}
        other => panic!("expected PeriodicExceedsSteadyState, got {other:?}"),
    }
}

#[test]
fn excessive_edge_insulation_yielding_non_positive_steady_state_is_rejected() {
    let input = SlabGroundInput {
        area_m2: 1.0,
        exposed_perimeter_m: 4.0,
        slab_thickness_m: 0.0,
        vertical_edge_insulation: Some(SlabEdgeInsulation {
            extent_m: 1.0,
            r_m2_k_w: 5.0,
        }),
        ..base_input()
    };
    match iso13370_slab_ground(&input) {
        Err(SlabGroundError::NonPositiveSteadyStateConductance { .. }) => {}
        other => panic!("expected NonPositiveSteadyStateConductance, got {other:?}"),
    }
}

#[test]
fn very_deep_slab_periodic_conductance_underflow_is_rejected() {
    let input = SlabGroundInput {
        burial_depth_m: 1.0e5,
        ..base_input()
    };
    match iso13370_slab_ground(&input) {
        Err(SlabGroundError::NonPositivePeriodicConductance { .. }) => {}
        other => panic!("expected NonPositivePeriodicConductance, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// ISO 13370:2017 clause 7.3.3 below-grade foundation wall ground kernel
// ---------------------------------------------------------------------------

/// Oracle soil conductivity [W/(m*K)]: one `Btu/(h*ft*F)`.
const WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K: f64 = 1.730_734_666;
/// Oracle soil diffusivity [m^2/day].
const WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY: f64 = 0.05;

/// A valid below-grade wall spec; tests override the fields they exercise.
fn base_wall_spec() -> FoundationWallGroundSpec {
    wall_spec(30.0, 0.6, None)
}

fn wall_spec(
    area_m2: f64,
    r_wall_m2_k_w: f64,
    connected_slab_d_t_m: Option<f64>,
) -> FoundationWallGroundSpec {
    FoundationWallGroundSpec {
        area_m2,
        r_wall_m2_k_w,
        connected_slab_d_t_m,
    }
}

/// The Annex H periodic penetration depth for the oracle soil.
fn oracle_delta_m() -> f64 {
    (WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY * 365.0 / std::f64::consts::PI).sqrt()
}

#[test]
fn foundation_wall_steady_state_matches_shallow_and_deep_oracles() {
    // lambda_g = 1 Btu/(h*ft*F), R_w = 0.234179345 m^2*K/W (8 in. concrete plus
    // gypsum), so d_w = 0.699527204 m and d_eff = d_w without a connected slab.
    let spec = wall_spec(1.0, 0.234_179_345, None);
    for (burial_depth_m, expected_u_bw) in [
        (0.30, 1.769_374_235_317_350_3),
        (2.1336, 0.811_498_461_545_833_6),
    ] {
        let steady = iso13370_foundation_wall_steady_state(
            &spec,
            burial_depth_m,
            WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        )
        .expect("the shallow and deep oracle inputs are valid");
        assert_close(steady.u_bw_w_m2_k, expected_u_bw, 1e-12);
        assert_close(steady.d_w_m, 0.699_527_203_672_673_8, 1e-12);
        assert_close(steady.d_eff_m, steady.d_w_m, 1e-12);
        assert!(
            steady.r_fictitious_m2_k_w > 0.0,
            "shallow and deep fictitious soil resistance must be positive, got {}",
            steady.r_fictitious_m2_k_w
        );
    }
}

#[test]
fn foundation_wall_steady_state_matches_r10_connected_slab_oracle() {
    // 64.8 m^2 wall at z = 1.8 m with R_w = 1.995011 m^2*K/W and a connected
    // slab d_t = 1.188291 m, so d_eff = d_t and d_w = 3.747059590 m.
    let spec = wall_spec(64.8, 1.995_011, Some(1.188_291));
    let steady =
        iso13370_foundation_wall_steady_state(&spec, 1.8, WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K)
            .expect("the R-10 oracle input is valid");

    assert_close(steady.u_bw_w_m2_k, 0.287_877_833_283_994_86, 1e-12);
    assert_close(steady.d_w_m, 3.747_059_589_971_326_6, 1e-12);
    assert_close(steady.d_eff_m, 1.188_291, 1e-12);
    assert_close(steady.h_ss_w_per_k, 18.654_483_596_802_866, 1e-9);
    assert_close(steady.r_fictitious_m2_k_w, 1.348_684_729_165_393_2, 1e-9);
}

#[test]
fn foundation_wall_d_eff_takes_the_smaller_of_d_t_and_d_w() {
    // d_w = 1.730734666 * (0.13 + 0.5 + 0.04) = 1.159592226 m. A smaller connected
    // slab d_t must win (ISO replaces d_t with d_w only when d_w < d_t); using
    // the larger value instead would overstate U_bw as 0.869118, not 0.783049.
    let d_w = WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K * (0.13 + 0.5 + 0.04);
    let below = iso13370_foundation_wall_steady_state(
        &wall_spec(20.0, 0.5, Some(0.4)),
        1.0,
        WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
    )
    .expect("the d_t < d_w input is valid");
    assert_close(below.d_eff_m, 0.4, 1e-12);
    assert_close(below.u_bw_w_m2_k, 0.783_048_935_284_856_8, 1e-12);

    let above = iso13370_foundation_wall_steady_state(
        &wall_spec(20.0, 0.5, Some(2.0 * d_w)),
        1.0,
        WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
    )
    .expect("the d_t > d_w input is valid");
    assert_close(above.d_eff_m, d_w, 1e-12);
    assert_close(above.u_bw_w_m2_k, 0.869_118_118_388_424_3, 1e-12);

    assert!(
        below.u_bw_w_m2_k < above.u_bw_w_m2_k,
        "the smaller effective thickness must lower transmittance"
    );
}

#[test]
fn foundation_wall_group_periodic_matches_shallow_and_deep_oracles() {
    // The oracle evaluates a single wall with the singleton perimeter fallback
    // P = A_bg / z, so H_pe/H_ss is independent of area.
    for (burial_depth_m, expected_ratio, expected_depth_m, expected_lag_days) in [
        (
            0.30,
            0.421_284_330_776_633_9,
            2.083_507_277_994_987_5,
            50.217_087_394_097_824,
        ),
        (
            2.1336,
            0.648_214_505_243_949_1,
            1.044_910_927_432_643_6,
            25.184_641_261_454_29,
        ),
    ] {
        let members = [wall_spec(1.0, 0.234_179_345, None)];
        let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
            members: &members,
            member_burial_depths_m: &[burial_depth_m],
            exposed_perimeter_m: None,
            burial_depth_m,
            soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
        })
        .expect("the shallow and deep oracle groups are valid");

        assert_close(
            group.h_pe_group_w_per_k / group.h_ss_group_w_per_k,
            expected_ratio,
            1e-12,
        );
        assert_close(group.effective_ground_depth_m, expected_depth_m, 1e-12);
        assert!(
            group.h_pe_group_w_per_k <= group.h_ss_group_w_per_k,
            "periodic conductance must not exceed steady state"
        );
        let lag_days = group.effective_ground_depth_m * 365.0
            / (2.0 * std::f64::consts::PI * oracle_delta_m());
        assert_close(lag_days, expected_lag_days, 1e-9);
    }
}

#[test]
fn foundation_wall_shallow_equivalent_depth_exceeds_wall_depth() {
    // A finite z_eq deeper than the 0.30 m wall is physically valid on a
    // shallow wall and must not be rejected.
    let members = [wall_spec(1.0, 0.234_179_345, None)];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[0.30],
        exposed_perimeter_m: None,
        burial_depth_m: 0.30,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("a shallow wall group is valid");

    assert!(group.effective_ground_depth_m > 0.30);
    assert!(group.effective_ground_depth_m.is_finite());
}

#[test]
fn foundation_wall_group_periodic_matches_r10_oracle() {
    let members = [wall_spec(64.8, 1.995_011, Some(1.188_291))];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.8],
        exposed_perimeter_m: Some(36.0),
        burial_depth_m: 1.8,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the R-10 oracle group is valid");

    assert_close(group.h_ss_group_w_per_k, 18.654_483_596_802_866, 1e-9);
    assert_close(group.h_pe_group_w_per_k, 12.048_116_367_946_411, 1e-9);
    assert_close(group.effective_ground_depth_m, 1.053_695_172_955_824, 1e-9);
    assert_close(
        group.members[0].h_pe_w_per_k,
        group.h_pe_group_w_per_k,
        1e-12,
    );
}

#[test]
fn foundation_wall_group_uses_one_perimeter_term_for_multiple_walls() {
    // Two unequal walls share one exposed perimeter. The group periodic term
    // must use P once and the area-harmonic wall resistance, not P per wall.
    let members = [wall_spec(30.0, 0.5, None), wall_spec(50.0, 1.0, None)];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.5, 1.5],
        exposed_perimeter_m: Some(40.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the two-wall group is valid");

    let h_ss_sum: f64 = group
        .members
        .iter()
        .map(|member| member.steady_state.h_ss_w_per_k)
        .sum();
    assert_close(group.h_ss_group_w_per_k, h_ss_sum, 1e-9);
    let h_pe_sum: f64 = group.members.iter().map(|member| member.h_pe_w_per_k).sum();
    assert_close(h_pe_sum, group.h_pe_group_w_per_k, 1e-9);
    for member in &group.members {
        assert_close(
            member.h_pe_w_per_k,
            group.h_pe_group_w_per_k * member.steady_state.h_ss_w_per_k / group.h_ss_group_w_per_k,
            1e-12,
        );
    }

    // A single wall carrying the area-harmonic resistance reproduces the same
    // whole-basement periodic term, proving P is applied once.
    let area_harmonic_r = (30.0 + 50.0) / (30.0 / 0.5 + 50.0 / 1.0);
    assert_close(
        group.d_w_group_m,
        WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K * (0.13 + area_harmonic_r + 0.04),
        1e-12,
    );
    let combined = [wall_spec(80.0, area_harmonic_r, None)];
    let single = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &combined,
        member_burial_depths_m: &[1.5],
        exposed_perimeter_m: Some(40.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the combined wall group is valid");
    assert_close(group.h_pe_group_w_per_k, single.h_pe_group_w_per_k, 1e-12);
}

#[test]
fn foundation_wall_group_uses_member_depths_for_steady_state() {
    let members = [wall_spec(30.0, 0.5, None), wall_spec(50.0, 1.0, None)];
    let member_burial_depths_m = [0.6, 2.4];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &member_burial_depths_m,
        exposed_perimeter_m: Some(40.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("mixed member depths are valid");

    for ((spec, &depth), member) in members
        .iter()
        .zip(&member_burial_depths_m)
        .zip(&group.members)
    {
        let expected =
            iso13370_foundation_wall_steady_state(spec, depth, WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K)
                .expect("each member's own depth is valid");
        assert_eq!(member.steady_state, expected);
    }
    let delta = oracle_delta_m();
    let area_harmonic_r = (30.0 + 50.0) / (30.0 / 0.5 + 50.0 / 1.0);
    let d_w_group = WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K * (0.13 + area_harmonic_r + 0.04);
    let expected_h_pe = 0.37
        * 40.0
        * WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K
        * 2.0
        * (1.0 - libm::exp(-1.5 / delta))
        * libm::log(delta / d_w_group + 1.0);
    assert_close(group.h_pe_group_w_per_k, expected_h_pe, 1e-9);

    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.5],
        exposed_perimeter_m: Some(40.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect_err("parallel member and depth slices must have equal lengths");
    assert_eq!(
        err,
        FoundationWallGroundError::MemberDepthCountMismatch {
            members: 2,
            depths: 1,
        }
    );
}

#[test]
fn foundation_wall_singleton_fallback_uses_area_over_depth_perimeter() {
    let members = [wall_spec(24.0, 0.6, None)];
    let fallback = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.2],
        exposed_perimeter_m: None,
        burial_depth_m: 1.2,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the singleton fallback group is valid");
    let explicit = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.2],
        exposed_perimeter_m: Some(24.0 / 1.2),
        burial_depth_m: 1.2,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the explicit-perimeter group is valid");

    assert_eq!(fallback, explicit);
}

#[test]
fn foundation_wall_group_periodic_is_additive_with_slab_ground() {
    // One basement: a 79 m^2 slab buried 2.13 m and two below-grade walls. The
    // wall group owns only the second Annex H term, so the floor-plus-wall
    // totals add with zero double counting.
    let slab = iso13370_slab_ground(&SlabGroundInput {
        area_m2: 79.0,
        exposed_perimeter_m: 36.0,
        burial_depth_m: 2.13,
        ..base_input()
    })
    .expect("the basement slab input is valid");
    let members = [
        wall_spec(36.0, 0.6, Some(slab.d_t_m)),
        wall_spec(36.0, 0.6, Some(slab.d_t_m)),
    ];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[2.13, 2.13],
        exposed_perimeter_m: Some(36.0),
        burial_depth_m: 2.13,
        soil_conductivity_w_m_k: DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("the basement wall group is valid");

    let mut wall_h_ss = 0.0;
    for (spec, member) in members.iter().zip(&group.members) {
        // The group's member steady state is exactly the standalone kernel, so
        // the group adds only the wall periodic term and no floor term.
        let independent =
            iso13370_foundation_wall_steady_state(spec, 2.13, DEFAULT_SOIL_CONDUCTIVITY_W_M_K)
                .expect("the member wall input is valid");
        assert_eq!(member.steady_state, independent);
        wall_h_ss += independent.h_ss_w_per_k;
    }
    let h_g_total = slab.h_ss_w_per_k + group.h_ss_group_w_per_k;
    let h_pe_total = slab.h_pe_w_per_k + group.h_pe_group_w_per_k;
    assert_close(group.h_ss_group_w_per_k, wall_h_ss, 1e-9);

    // Evaluate the second Annex H term independently with the shared perimeter
    // applied once. Merely checking the total ratio would not catch a repeated
    // perimeter term or an accidental copy of the slab periodic conductance.
    let delta = (DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY * 365.0 / std::f64::consts::PI).sqrt();
    let d_w_group = DEFAULT_SOIL_CONDUCTIVITY_W_M_K * (0.13 + 0.6 + 0.04);
    let expected_wall_h_pe = 0.37
        * 36.0
        * DEFAULT_SOIL_CONDUCTIVITY_W_M_K
        * 2.0
        * (1.0 - libm::exp(-2.13 / delta))
        * libm::log(delta / d_w_group + 1.0);
    assert_close(group.h_pe_group_w_per_k, expected_wall_h_pe, 1e-9);
    assert_close(h_g_total, slab.h_ss_w_per_k + wall_h_ss, 1e-9);
    assert_close(h_pe_total, slab.h_pe_w_per_k + expected_wall_h_pe, 1e-9);
    assert!(h_pe_total <= h_g_total);
}

#[test]
fn foundation_wall_group_harmonic_resistance_admits_zero_resistance_members() {
    // Zero real build-up resistance is valid at this API boundary. One such
    // member makes the area-harmonic group resistance zero as well; the
    // periodic term must remain finite rather than propagating a division by
    // zero through the group calculation.
    let members = [wall_spec(30.0, 0.0, None), wall_spec(50.0, 1.0, None)];
    let group = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[1.5, 1.5],
        exposed_perimeter_m: Some(40.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect("zero-resistance members are valid");

    let delta = oracle_delta_m();
    let d_w_group = WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K * (0.13 + 0.04);
    let expected_h_pe = 0.37
        * 40.0
        * WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K
        * 2.0
        * (1.0 - libm::exp(-1.5 / delta))
        * libm::log(delta / d_w_group + 1.0);
    assert_close(group.h_pe_group_w_per_k, expected_h_pe, 1e-9);
    assert!(group.effective_ground_depth_m.is_finite());
    assert!(
        group
            .members
            .iter()
            .all(|member| member.h_pe_w_per_k.is_finite() && member.h_pe_w_per_k > 0.0)
    );
}

#[test]
fn foundation_wall_steady_state_fails_closed_on_invalid_inputs() {
    type Mutation = fn(&mut FoundationWallGroundSpec, &mut f64, &mut f64);
    let cases: [(&str, Mutation); 11] = [
        ("area_m2", |spec, _, _| spec.area_m2 = f64::NAN),
        ("area_m2", |spec, _, _| spec.area_m2 = 0.0),
        ("r_wall_m2_k_w", |spec, _, _| {
            spec.r_wall_m2_k_w = f64::INFINITY
        }),
        ("r_wall_m2_k_w", |spec, _, _| spec.r_wall_m2_k_w = -0.1),
        ("connected_slab_d_t_m", |spec, _, _| {
            spec.connected_slab_d_t_m = Some(f64::NAN)
        }),
        ("connected_slab_d_t_m", |spec, _, _| {
            spec.connected_slab_d_t_m = Some(0.0)
        }),
        ("burial_depth_m", |_, depth, _| *depth = f64::NAN),
        ("burial_depth_m", |_, depth, _| *depth = 0.0),
        ("burial_depth_m", |_, depth, _| *depth = -1.0),
        ("soil_conductivity_w_m_k", |_, _, lambda| {
            *lambda = f64::INFINITY
        }),
        ("soil_conductivity_w_m_k", |_, _, lambda| *lambda = 0.0),
    ];
    for (field, mutate) in cases {
        let mut spec = base_wall_spec();
        let mut burial_depth_m = 1.5;
        let mut soil_conductivity_w_m_k = WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K;
        mutate(&mut spec, &mut burial_depth_m, &mut soil_conductivity_w_m_k);
        let err =
            iso13370_foundation_wall_steady_state(&spec, burial_depth_m, soil_conductivity_w_m_k)
                .expect_err(field);
        let named = match err {
            FoundationWallGroundError::NonFinite { field, .. }
            | FoundationWallGroundError::NotPositive { field, .. }
            | FoundationWallGroundError::Negative { field, .. } => field,
            other => panic!("{field}: unexpected error {other:?}"),
        };
        assert_eq!(named, field);
    }
}

#[test]
fn foundation_wall_group_fails_closed_on_invalid_group_inputs() {
    let empty: [FoundationWallGroundSpec; 0] = [];
    let valid_member = base_wall_spec();

    // An empty group has no walls to couple.
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &empty,
        member_burial_depths_m: &[],
        exposed_perimeter_m: Some(36.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect_err("an empty group is rejected");
    assert_eq!(err, FoundationWallGroundError::EmptyGroup);

    // The singleton perimeter fallback cannot resolve a multi-wall group.
    let two = [valid_member, valid_member];
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &two,
        member_burial_depths_m: &[1.5, 1.5],
        exposed_perimeter_m: None,
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect_err("a multi-wall singleton fallback is rejected");
    assert_eq!(
        err,
        FoundationWallGroundError::SingletonFallbackRequiresSingleWall { count: 2 }
    );

    // A short, wide wall group cannot exceed its own steady-state conductance.
    let one = [wall_spec(1.0, 0.6, None)];
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &one,
        member_burial_depths_m: &[0.30],
        exposed_perimeter_m: Some(1000.0),
        burial_depth_m: 0.30,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect_err("an out-of-range periodic ratio is rejected");
    assert!(matches!(
        err,
        FoundationWallGroundError::PeriodicExceedsSteadyState { .. }
    ));

    // A soil diffusivity so large the penetration depth overflows removes the
    // periodic path entirely.
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &one,
        member_burial_depths_m: &[1.5],
        exposed_perimeter_m: Some(36.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: 1.0e307,
    })
    .expect_err("an overflowing penetration depth is rejected");
    assert!(matches!(
        err,
        FoundationWallGroundError::NonPositivePeriodicConductance { .. }
    ));

    // A non-positive group soil parameter is named in the error.
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &one,
        member_burial_depths_m: &[1.5],
        exposed_perimeter_m: Some(36.0),
        burial_depth_m: 1.5,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: 0.0,
    })
    .expect_err("a non-positive diffusivity is rejected");
    assert_eq!(
        err,
        FoundationWallGroundError::NotPositive {
            field: "soil_diffusivity_m2_per_day",
            value: 0.0,
        }
    );

    for perimeter in [f64::NAN, 0.0, -1.0] {
        let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
            members: &one,
            member_burial_depths_m: &[1.5],
            exposed_perimeter_m: Some(perimeter),
            burial_depth_m: 1.5,
            soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
        })
        .expect_err("an invalid exposed perimeter is rejected");
        let field = match err {
            FoundationWallGroundError::NonFinite { field, .. }
            | FoundationWallGroundError::NotPositive { field, .. } => field,
            other => panic!("unexpected perimeter error {other:?}"),
        };
        assert_eq!(field, "exposed_perimeter_m");
    }
}

#[test]
fn foundation_wall_group_rejects_non_finite_equivalent_depth() {
    // Two enormous areas overflow the group steady-state conductance while the
    // area sum stays finite, so the equivalent depth cannot be resolved and the
    // kernel fails closed.
    let members = [wall_spec(8.9e307, 0.6, None), wall_spec(8.9e307, 0.6, None)];
    let err = iso13370_foundation_wall_group_periodic(&FoundationWallGroupInput {
        members: &members,
        member_burial_depths_m: &[0.30, 0.30],
        exposed_perimeter_m: Some(1.0),
        burial_depth_m: 0.30,
        soil_conductivity_w_m_k: WALL_ORACLE_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: WALL_ORACLE_SOIL_DIFFUSIVITY_M2_PER_DAY,
    })
    .expect_err("an overflowing group conductance is rejected");
    assert!(matches!(
        err,
        FoundationWallGroundError::NonFiniteEffectiveGroundDepth { .. }
    ));
}

// ---------------------------------------------------------------------------
// ASHRAE 90.1-2022 Table A6.3.1-1 F-factor API
// ---------------------------------------------------------------------------

#[test]
fn ashrae_90_1_uninsulated_anchors() {
    assert_close(
        f2_ashrae_90_1(
            SlabInsulationConfiguration::Uninsulated,
            SlabHeating::Unheated,
        )
        .unwrap(),
        f_si(0.73),
        1e-12,
    );
    assert_close(
        f2_ashrae_90_1(
            SlabInsulationConfiguration::Uninsulated,
            SlabHeating::Heated,
        )
        .unwrap(),
        f_si(1.35),
        1e-12,
    );
}

#[test]
fn ashrae_90_1_vertical_24_in_r0_r5_r10_anchors() {
    for (r_ip, expected_ip) in [(0.0, 0.73), (5.0, 0.58), (10.0, 0.54)] {
        let config = SlabInsulationConfiguration::Vertical {
            depth_m: 24.0 * INCH_M,
            r_m2_k_w: r_si(r_ip),
        };
        assert_close(
            f2_ashrae_90_1(config, SlabHeating::Unheated).unwrap(),
            f_si(expected_ip),
            1e-12,
        );
    }
}

#[test]
fn ashrae_90_1_heated_vertical_anchors() {
    // 36 in. vertical R-20 and 48 in. vertical R-7.5 heated slabs.
    assert_close(
        f2_ashrae_90_1(
            SlabInsulationConfiguration::Vertical {
                depth_m: 36.0 * INCH_M,
                r_m2_k_w: r_si(20.0),
            },
            SlabHeating::Heated,
        )
        .unwrap(),
        f_si(0.762),
        1e-12,
    );
    assert_close(
        f2_ashrae_90_1(
            SlabInsulationConfiguration::Vertical {
                depth_m: 48.0 * INCH_M,
                r_m2_k_w: r_si(7.5),
            },
            SlabHeating::Heated,
        )
        .unwrap(),
        f_si(0.85),
        1e-12,
    );
}

/// Check every populated cell of one tabulated row.
fn assert_row_matches(
    row: &[(f64, f64, f64)],
    config_for: impl Fn(f64) -> SlabInsulationConfiguration,
) {
    for &(r_ip, unheated_ip, heated_ip) in row {
        let config = config_for(r_ip);
        assert_close(
            f2_ashrae_90_1(config, SlabHeating::Unheated).unwrap(),
            f_si(unheated_ip),
            1e-12,
        );
        assert_close(
            f2_ashrae_90_1(config, SlabHeating::Heated).unwrap(),
            f_si(heated_ip),
            1e-12,
        );
    }
}

#[test]
fn ashrae_90_1_reproduces_every_populated_row() {
    // (R_ip, unheated F_ip, heated F_ip) for each insulation configuration.
    let horizontal_12 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.72, 1.31),
        (7.5, 0.71, 1.31),
        (10.0, 0.71, 1.30),
        (15.0, 0.71, 1.30),
    ];
    let horizontal_24 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.70, 1.28),
        (7.5, 0.70, 1.27),
        (10.0, 0.70, 1.26),
        (15.0, 0.69, 1.25),
    ];
    let horizontal_36 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.68, 1.24),
        (7.5, 0.67, 1.21),
        (10.0, 0.66, 1.20),
        (15.0, 0.66, 1.18),
    ];
    let horizontal_48 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.67, 1.20),
        (7.5, 0.65, 1.17),
        (10.0, 0.64, 1.13),
        (15.0, 0.63, 1.11),
    ];
    let vertical_12 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.61, 1.06),
        (7.5, 0.60, 1.02),
        (10.0, 0.58, 1.00),
        (15.0, 0.57, 0.98),
        (20.0, 0.567, 0.968),
        (25.0, 0.565, 0.964),
        (30.0, 0.564, 0.961),
    ];
    let vertical_24 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.58, 0.99),
        (7.5, 0.56, 0.95),
        (10.0, 0.54, 0.90),
        (15.0, 0.52, 0.86),
        (20.0, 0.510, 0.843),
        (25.0, 0.505, 0.832),
        (30.0, 0.502, 0.827),
    ];
    let vertical_36 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.56, 0.95),
        (7.5, 0.53, 0.89),
        (10.0, 0.51, 0.84),
        (15.0, 0.48, 0.79),
        (20.0, 0.472, 0.762),
        (25.0, 0.464, 0.747),
        (30.0, 0.460, 0.740),
    ];
    let vertical_48 = [
        (0.0, 0.73, 1.35),
        (5.0, 0.54, 0.91),
        (7.5, 0.51, 0.85),
        (10.0, 0.48, 0.78),
        (15.0, 0.45, 0.72),
        (20.0, 0.434, 0.688),
        (25.0, 0.424, 0.671),
        (30.0, 0.419, 0.659),
    ];
    let fully_insulated = [
        (0.0, 0.73, 1.35),
        (5.0, 0.46, 0.74),
        (7.5, 0.41, 0.64),
        (10.0, 0.36, 0.55),
        (15.0, 0.30, 0.44),
        (20.0, 0.261, 0.373),
        (25.0, 0.233, 0.326),
        (30.0, 0.213, 0.296),
        (35.0, 0.198, 0.273),
        (40.0, 0.186, 0.255),
        (45.0, 0.176, 0.239),
        (50.0, 0.168, 0.227),
        (55.0, 0.161, 0.217),
    ];

    for (width_in, row) in [
        (12.0, horizontal_12),
        (24.0, horizontal_24),
        (36.0, horizontal_36),
        (48.0, horizontal_48),
    ] {
        assert_row_matches(&row, |r| SlabInsulationConfiguration::Horizontal {
            width_m: width_in * INCH_M,
            r_m2_k_w: r_si(r),
        });
    }
    for (depth_in, row) in [
        (12.0, vertical_12),
        (24.0, vertical_24),
        (36.0, vertical_36),
        (48.0, vertical_48),
    ] {
        assert_row_matches(&row, |r| SlabInsulationConfiguration::Vertical {
            depth_m: depth_in * INCH_M,
            r_m2_k_w: r_si(r),
        });
    }
    assert_row_matches(&fully_insulated, |r| {
        SlabInsulationConfiguration::FullyInsulated { r_m2_k_w: r_si(r) }
    });
}

#[test]
fn ashrae_90_1_interpolates_between_tabulated_r_values() {
    // 24 in. vertical, R-6.25 IP is the midpoint of R-5 (0.58) and R-7.5 (0.56).
    let config = SlabInsulationConfiguration::Vertical {
        depth_m: 24.0 * INCH_M,
        r_m2_k_w: r_si(6.25),
    };
    assert_close(
        f2_ashrae_90_1(config, SlabHeating::Unheated).unwrap(),
        f_si(0.57),
        1e-12,
    );
    assert_close(
        f2_ashrae_90_1(config, SlabHeating::Heated).unwrap(),
        f_si(0.97),
        1e-12,
    );
}

#[test]
fn ashrae_90_1_f_factor_decreases_with_more_insulation() {
    let mut previous = f64::INFINITY;
    for r_ip in [0.0, 5.0, 10.0, 15.0, 20.0, 30.0] {
        let config = SlabInsulationConfiguration::Vertical {
            depth_m: 24.0 * INCH_M,
            r_m2_k_w: r_si(r_ip),
        };
        let f = f2_ashrae_90_1(config, SlabHeating::Unheated).unwrap();
        assert!(f < previous, "R-{r_ip} did not reduce F below {previous}");
        previous = f;
    }
}

#[test]
fn ashrae_90_1_rejects_out_of_range_r_values() {
    let cases = [
        SlabInsulationConfiguration::Vertical {
            depth_m: 24.0 * INCH_M,
            r_m2_k_w: r_si(35.0),
        },
        SlabInsulationConfiguration::Horizontal {
            width_m: 12.0 * INCH_M,
            r_m2_k_w: r_si(20.0),
        },
        SlabInsulationConfiguration::FullyInsulated {
            r_m2_k_w: r_si(60.0),
        },
    ];
    for config in cases {
        match f2_ashrae_90_1(config, SlabHeating::Unheated) {
            Err(SlabF2Error::RValueOutOfRange { .. }) => {}
            other => panic!("{config:?}: expected RValueOutOfRange, got {other:?}"),
        }
    }
}

#[test]
fn ashrae_90_1_rejects_negative_and_non_finite_r_values() {
    let negative = SlabInsulationConfiguration::Vertical {
        depth_m: 24.0 * INCH_M,
        r_m2_k_w: -1.0,
    };
    assert!(matches!(
        f2_ashrae_90_1(negative, SlabHeating::Unheated),
        Err(SlabF2Error::NegativeRValue { .. })
    ));

    for r_m2_k_w in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let non_finite = SlabInsulationConfiguration::FullyInsulated { r_m2_k_w };
        assert!(matches!(
            f2_ashrae_90_1(non_finite, SlabHeating::Heated),
            Err(SlabF2Error::NonFiniteRValue { .. })
        ));
    }
}

#[test]
fn ashrae_90_1_rejects_unsupported_widths_and_depths() {
    for width_m in [0.5, -0.3048, f64::NAN, f64::INFINITY] {
        let width = SlabInsulationConfiguration::Horizontal {
            width_m,
            r_m2_k_w: r_si(5.0),
        };
        assert!(matches!(
            f2_ashrae_90_1(width, SlabHeating::Unheated),
            Err(SlabF2Error::UnsupportedWidth { .. })
        ));
    }

    for depth_m in [0.5, -0.6096, f64::NAN, f64::INFINITY] {
        let depth = SlabInsulationConfiguration::Vertical {
            depth_m,
            r_m2_k_w: r_si(5.0),
        };
        assert!(matches!(
            f2_ashrae_90_1(depth, SlabHeating::Unheated),
            Err(SlabF2Error::UnsupportedDepth { .. })
        ));
    }
}

#[test]
fn ashrae_90_1_under_slab_only_is_unpopulated() {
    let config = SlabInsulationConfiguration::UnderSlabOnly {
        r_m2_k_w: r_si(10.0),
    };
    assert_eq!(
        f2_ashrae_90_1(config, SlabHeating::Unheated),
        Err(SlabF2Error::UnpopulatedConfiguration)
    );
}
